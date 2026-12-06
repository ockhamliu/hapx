//! Byte-offset / LSP-position conversion for tests.
//!
//! # Contract
//!
//! Every conversion in this module is backed by [`arkts_lsp::text::LineIndex`],
//! the production index, so tests and the language server cannot drift apart on
//! UTF-16 semantics. The two conversion directions are:
//!
//! - [`position_at`] — byte offset to `(line, utf16 character)`.
//! - [`offset_at`] — `(line, utf16 character)` to byte offset.
//!
//! Both clamp like `LineIndex` does: an out-of-range line clamps to the last
//! line, an offset past the end clamps to `text.len()`, an offset inside a
//! surrogate pair clamps back to the start of its code point, and a `character`
//! pointing into a surrogate pair clamps to the start of that code point.
//!
//! [`offset_of`] and [`position_of`] are the *search* helpers on top: they
//! locate a needle in an inline source string and answer with a byte offset or
//! a position. They do not convert coordinates on their own; they funnel
//! through the two conversion functions above.
//!
//! Search semantics: [`offset_of`] matches *whole words* (a needle hit counts
//! only when the byte before it and the byte after it are not identifier
//! bytes), because a test that searches for `run` must not silently land on
//! `runaway`. Call sites that need a plain substring hit use
//! [`offset_of_any`], which is the same search without the word-boundary test.
//! Both panic with the needle and occurrence index when the hit is missing —
//! a missing needle is a broken test, not a value to handle.

use arkts_lsp::text::LineIndex;
use text_size::TextSize;

/// UTF-16 LSP position of a byte offset in `text`.
///
/// Backed by [`LineIndex`]; see the module docs for the clamping contract.
pub fn position_at(text: &str, offset: usize) -> lsp_types::Position {
    let offset = u32::try_from(offset).expect("offset fits in u32");
    LineIndex::new(text).position(text, TextSize::new(offset))
}

/// Byte offset of an LSP position in `text`.
///
/// This is the inverse of [`position_at`] and the only sanctioned way for a
/// test to turn a `(line, character)` pair into an offset.
pub fn offset_at(text: &str, position: lsp_types::Position) -> usize {
    u32::from(LineIndex::new(text).offset(text, position)) as usize
}

/// Byte offset of the `occurrence`-th (0-based) *whole-word* `needle` in
/// `source`. Panics when the occurrence is absent.
pub fn offset_of(source: &str, needle: &str, occurrence: usize) -> usize {
    let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$';
    let bytes = source.as_bytes();
    let mut search = 0usize;
    let mut found = None;
    for _ in 0..=occurrence {
        let at = loop {
            let Some(at) = source[search..].find(needle) else {
                panic!("whole-word needle {needle:?} #{occurrence} not present in {source:?}");
            };
            let start = search + at;
            let end = start + needle.len();
            let left_ok = start == 0 || !is_word(bytes[start - 1]);
            let right_ok = end == bytes.len() || !is_word(bytes[end]);
            if left_ok && right_ok {
                break start;
            }
            search = start + 1;
        };
        found = Some(at);
        search = at + needle.len();
    }
    found.expect("occurrence tracked")
}

/// Byte offset of the `occurrence`-th (0-based) `needle` in `source`, without
/// the whole-word test of [`offset_of`]. Panics when the occurrence is absent.
pub fn offset_of_any(source: &str, needle: &str, occurrence: usize) -> usize {
    let mut search = 0usize;
    let mut found = None;
    for _ in 0..=occurrence {
        let Some(at) = source[search..].find(needle) else {
            panic!("needle {needle:?} #{occurrence} not present in {source:?}");
        };
        found = Some(search + at);
        search += at + needle.len();
    }
    found.expect("occurrence tracked")
}

/// UTF-16 position of the `occurrence`-th (0-based) whole-word `needle` in
/// `source`.
pub fn position_of(source: &str, needle: &str, occurrence: usize) -> lsp_types::Position {
    position_at(source, offset_of(source, needle, occurrence))
}

/// UTF-16 position of the `occurrence`-th (0-based) plain `needle` in `source`.
pub fn position_of_any(source: &str, needle: &str, occurrence: usize) -> lsp_types::Position {
    position_at(source, offset_of_any(source, needle, occurrence))
}

/// Range covering the `occurrence`-th (0-based) whole-word `needle`.
pub fn range_of(source: &str, needle: &str, occurrence: usize) -> lsp_types::Range {
    let start = offset_of(source, needle, occurrence);
    let end = start + needle.len();
    lsp_types::Range {
        start: position_at(source, start),
        end: position_at(source, end),
    }
}

/// Range covering the `occurrence`-th (0-based) plain `needle`.
pub fn range_of_any(source: &str, needle: &str, occurrence: usize) -> lsp_types::Range {
    let start = offset_of_any(source, needle, occurrence);
    let end = start + needle.len();
    lsp_types::Range {
        start: position_at(source, start),
        end: position_at(source, end),
    }
}

/// Location inside `uri` covering the `occurrence`-th (0-based) plain `needle`.
pub fn location_in(
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("valid URI"),
        range: range_of_any(source, needle, occurrence),
    }
}

/// Zero-width position immediately after the `occurrence`-th plain `needle`.
pub fn position_after(source: &str, needle: &str, occurrence: usize) -> lsp_types::Position {
    position_at(
        source,
        offset_of_any(source, needle, occurrence) + needle.len(),
    )
}

/// Position of the very end of `source`.
pub fn position_at_end(source: &str) -> lsp_types::Position {
    position_at(source, source.len())
}

/// Range of `[start, end)` character columns on a single `line` (ASCII columns).
pub fn line_range(line: u32, start: u32, end: u32) -> lsp_types::Range {
    lsp_types::Range {
        start: lsp_types::Position {
            line,
            character: start,
        },
        end: lsp_types::Position {
            line,
            character: end,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hand-rolled formula the tests used to copy 26 times: count the
    /// newlines before the offset, then count UTF-16 units from the line start.
    /// [`position_at`] must agree with it on every char-boundary offset of a
    /// corpus that exercises astral characters, tabs and CRLF.
    fn hand_rolled(source: &str, offset: usize) -> lsp_types::Position {
        let line = source[..offset].matches('\n').count();
        let line_start = source[..offset].rfind('\n').map_or(0, |at| at + 1);
        let character: u32 = source[line_start..offset]
            .chars()
            .map(|c| c.len_utf16() as u32)
            .sum();
        lsp_types::Position {
            line: line as u32,
            character,
        }
    }

    #[test]
    fn position_at_agrees_with_the_hand_rolled_formula() {
        let corpus = [
            "",
            "abc",
            "ab\ncd\n\n",
            "ab\r\ncd\n",
            "a\u{1f600}b\nxy",
            "import { A } from './a';\nclass X {}\n",
            "😀😀\n😀b",
            "tab\there\n",
        ];
        for source in corpus {
            for offset in 0..=source.len() {
                if !source.is_char_boundary(offset) {
                    continue;
                }
                assert_eq!(
                    position_at(source, offset),
                    hand_rolled(source, offset),
                    "offset {offset} of {source:?}"
                );
            }
        }
    }

    #[test]
    fn offset_at_inverts_position_at() {
        let source = "a😀b\nimport { x } from './y';\n";
        for offset in 0..=source.len() {
            if !source.is_char_boundary(offset) {
                continue;
            }
            let position = position_at(source, offset);
            assert_eq!(offset_at(source, position), offset, "{source:?} @ {offset}");
        }
    }

    #[test]
    fn offset_of_skips_substring_hits_inside_longer_words() {
        let source = "run runaway run";
        assert_eq!(offset_of(source, "run", 0), 0);
        assert_eq!(offset_of(source, "run", 1), 12);
        assert_eq!(offset_of_any(source, "run", 1), 4);
    }

    #[test]
    fn range_of_covers_the_needle() {
        let source = "let value = 1;";
        let range = range_of(source, "value", 0);
        assert_eq!(offset_at(source, range.start), 4);
        assert_eq!(offset_at(source, range.end), 9);
    }
}
