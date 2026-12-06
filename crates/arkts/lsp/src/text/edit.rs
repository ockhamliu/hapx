//! Applying LSP text edits (full and range-based) to a document.

use crate::base_db::{MAX_INPUT_FILE_BYTES, within_input_limit};
use crate::text::line_index::PositionResolution;
use crate::text::{FileText, LineIndex, TextRange, document::Document};
use std::sync::Arc;
use text_size::TextSize;

/// One position a batch had to **clamp**: the client named a `character`
/// greater than the length of a line the server's text has, and LSP 3.17
/// defines that value as defaulting back to the line length.
///
/// The batch applies — the specification defines this shape — and the clamp is
/// reported through [`EditOutcome`] so the caller can tell the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClampedPosition {
    /// The position the client named, exactly as it sent it.
    pub named: lsp_types::Position,
    /// The length of the line it named, in UTF-16 code units: the value LSP
    /// 3.17's clamping rule defaults the character back to, and the reason the
    /// clamp is knowable rather than guessed.
    pub line_length: u32,
}

/// One applied **ranged** change, in internal coordinates: the byte range it
/// replaced and the text it put there, after [`crate::text::LineIndex`] resolved
/// the LSP positions against the text the change was applied to.
///
/// The range is expressed in the text as it stood *immediately before this
/// change*, so for a batch the ranges are relative to different texts and do
/// not compose. A consumer that wants one edit therefore requires `len() == 1`
/// and falls back otherwise — the syntax layer's single-edit incremental
/// reparse ([`crate::syntax::incremental`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ByteEdit {
    /// The half-open byte range this change replaced, in the text as it stood
    /// before the change was applied.
    pub range: TextRange,
    /// The text that replaced it.
    pub inserted: String,
}

impl ByteEdit {
    /// One applied change, from its resolved range and inserted text.
    pub fn new(range: TextRange, inserted: String) -> ByteEdit {
        ByteEdit { range, inserted }
    }

    /// How much longer (positive) or shorter (negative) the text this change
    /// replaced is than the text it replaced.
    pub fn delta(&self) -> isize {
        let removed = usize::from(self.range.len());
        isize::try_from(self.inserted.len()).expect("a document is bounded by the input limit")
            - isize::try_from(removed).expect("a replaced range is bounded by the text")
    }
}

/// What an applied batch did beyond applying the changes: the positions it
/// clamped and the byte ranges it replaced.
///
/// `edits` holds one [`ByteEdit`] per **ranged** change; a full replacement
/// contributes none, because it is a new text rather than an edit over the
/// previous one. A **refused** batch returns `Err`, not an outcome with
/// clamps: nothing was applied, so there is nothing to report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditOutcome {
    /// The clamped positions, in the order the batch's changes named them, once
    /// per position: the two ends of a range can be the same position, and that
    /// is one clamp.
    pub clamped: Vec<ClampedPosition>,
    /// The resolved byte ranges the batch's ranged changes replaced, in
    /// application order. See [`ByteEdit`] for what each range is relative to.
    pub edits: Vec<ByteEdit>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditError {
    /// A range position does not name a byte of the text the server holds: the
    /// line does not exist, the `character` points inside a UTF-16 surrogate
    /// pair, or the two ends name an inverted range — compared as the **named**
    /// positions, before either is resolved, so a clamp cannot mask an inversion
    /// by collapsing both ends onto one byte.
    ///
    /// A `character` past the end of a line the text has is deliberately not
    /// here: LSP 3.17 defines it as defaulting to the line length, so it is
    /// clamped and reported ([`EditOutcome::clamped`]). The shapes that remain
    /// mean the client computed its change from a **different** text, so no
    /// answer is defined and the edit is not applied at a guessed position; the
    /// session desynchronises the URI rather than dropping the notification.
    InvalidUtf16Position { line: u32, character: u32 },
    /// The new version is not strictly greater than the document version.
    VersionTooOld { current: i32, new: i32 },
    /// The edit names a document that is not open, so there is no text to
    /// apply it to. Distinct from [`EditError::VersionTooOld`] because the two
    /// say different things to a client: a version that is not newer is a
    /// notification that arrived too late and changes nothing (the open text is
    /// ahead of it), while a missing document means the client and the server
    /// do not agree on which documents are open at all.
    ///
    /// Expected version, for the caller's diagnosis: the failing edit's own.
    NotOpen { expected: i32 },
    /// A transient ownership admission refused the edit before it changed any
    /// document or input state. The overlay remains synchronised.
    TransientRefused { reason: String },
    /// A text a change **touches** is past [`MAX_INPUT_FILE_BYTES`], the
    /// per-file limit every input is held to: the text the change is mapped
    /// into, the change's own `text` alone, or the text the change
    /// leaves behind.
    ///
    /// The cap is the input model's, not a resource preference: an overlay past
    /// it is a text the seam would refuse from any provider, and one every `u32`
    /// offset in the crate is inexact for. Checking the mapped-into text bounds
    /// a batch's *running* text, so no later change can be applied to an
    /// oversized text either.
    ///
    /// `bytes` is the observed size of the refused text, so a client can see
    /// what it sent.
    TooLarge { bytes: u64 },
    /// The owner refused publication under its active input payload budget.
    AdmissionRefused { reason: String },
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EditError::AdmissionRefused { reason } => f.write_str(reason),
            EditError::TransientRefused { reason } => f.write_str(reason),
            EditError::InvalidUtf16Position { line, character } => write!(
                f,
                "invalid UTF-16 position (line {line}, character {character})"
            ),
            EditError::VersionTooOld { current, new } => {
                write!(f, "document version {new} is not newer than {current}")
            }
            EditError::NotOpen { expected } => {
                write!(f, "no open document at version {expected}")
            }
            EditError::TooLarge { bytes } => write!(
                f,
                "the text is {bytes} bytes, past the {MAX_INPUT_FILE_BYTES}-byte per-file input \
                 limit"
            ),
        }
    }
}

impl std::error::Error for EditError {}

/// Apply one LSP content change to `doc` without touching the version.
///
/// `change.range == None` is a full replacement; `Some(range)` replaces the
/// byte range named by the UTF-16 range. A position the text does not contain
/// is refused ([`EditError::InvalidUtf16Position`]), except the one shape LSP
/// 3.17 defines as a clamp — a `character` past the end of a line the text has,
/// applied at the line's end and reported in [`EditOutcome`] (see
/// [`apply_change_to`] for the shape-by-shape argument).
///
/// `range_length` is deprecated and ignored, per LSP 3.17.
///
/// A refused change leaves the document's text, index and version untouched,
/// exactly like [`Document::apply_changes`](crate::text::document::Document::apply_changes);
/// only the batch entry point bumps the version.
pub fn apply_change(
    doc: &mut Document,
    change: &lsp_types::TextDocumentContentChangeEvent,
) -> Result<EditOutcome, EditError> {
    let mut text = doc.text().to_string();
    let mut line_index = LineIndex::new(&text);
    let outcome = apply_change_to(&mut text, &mut line_index, change)?;
    doc.replace_text(FileText::with_line_index(
        Arc::from(text.as_str()),
        line_index,
    ));
    Ok(outcome)
}

/// [`apply_change`] on a text and its line index: the shared body of the
/// single-change entry point and of
/// [`Document::apply_changes`](crate::text::document::Document::apply_changes),
/// which applies a whole batch to a copy so a rejected batch leaves the
/// document untouched.
///
/// The pair `(text, line_index)` is the unit of work because a range is mapped
/// through the index of the text it is applied to.
///
/// Three checks bound what a change may touch, all against
/// [`MAX_INPUT_FILE_BYTES`]:
///
/// 1. the text the change is **mapped into** — the running-text bound for a
///    batch, refused before any position is resolved through it;
/// 2. the change's **own text**, before it is copied into the document, since
///    the result can only be at least that large;
/// 3. the text the change **leaves**, measured from the lengths before the new
///    text exists, so a refusal never leaves a mutated text behind.
///
/// A range's positions are resolved with `LineIndex::offset_exact`, and the
/// answer decides what an edit may do:
///
/// * the text contains the position — applied at the byte the client named;
/// * `character > line_length` on a line the text has — LSP 3.17's one clamp:
///   applied at the line's text end (before the terminator) and returned in
///   [`EditOutcome::clamped`];
/// * anything else — a line the text does not have, a `character` inside a
///   surrogate pair, an offset the model cannot name — is refused
///   ([`EditError::InvalidUtf16Position`]) rather than clamped. A query keeps
///   the clamp (see [`crate::text::LineIndex::offset`]), because nothing is
///   written at its answer.
///
/// The resolved offsets are character boundaries at or before the text's end by
/// that accessor's contract, so the slicing below cannot panic.
pub(super) fn apply_change_to(
    text: &mut String,
    line_index: &mut crate::text::LineIndex,
    change: &lsp_types::TextDocumentContentChangeEvent,
) -> Result<EditOutcome, EditError> {
    if !within_input_limit(text.len() as u64) {
        return Err(EditError::TooLarge {
            bytes: text.len() as u64,
        });
    }
    if !within_input_limit(change.text.len() as u64) {
        return Err(EditError::TooLarge {
            bytes: change.text.len() as u64,
        });
    }
    match change.range {
        None => {
            *text = change.text.clone();
            *line_index = crate::text::LineIndex::new(text);
            Ok(EditOutcome::default())
        }
        Some(range) => {
            // A named range is a client statement about two **positions**, and
            // an inverted one names its ends backwards. Resolution clamps a
            // `character` past its line's end, so two inverted ends that both
            // overshoot one line collapse to a byte and would apply as an
            // insertion at a position neither end named; comparing the named
            // positions first closes that shape.
            if range.start > range.end {
                return Err(EditError::InvalidUtf16Position {
                    line: range.start.line,
                    character: range.start.character,
                });
            }
            let Some(start) = line_index.offset_exact(text, range.start) else {
                return Err(EditError::InvalidUtf16Position {
                    line: range.start.line,
                    character: range.start.character,
                });
            };
            let Some(end) = line_index.offset_exact(text, range.end) else {
                return Err(EditError::InvalidUtf16Position {
                    line: range.end.line,
                    character: range.end.character,
                });
            };
            // Both ends resolved (exactly or by the spec's clamp): this is the
            // clamp report the caller gets if the change applies. A refusal
            // below drops it, because nothing was applied.
            let mut outcome = EditOutcome::default();
            for (named, resolution) in [(range.start, start), (range.end, end)] {
                if let PositionResolution::Clamped { line_length, .. } = resolution {
                    let clamped = ClampedPosition { named, line_length };
                    // Both ends can be the same position (an insertion at a
                    // clamped line end): that is one clamp, reported once.
                    if outcome.clamped.last() != Some(&clamped) {
                        outcome.clamped.push(clamped);
                    }
                }
            }
            let (start, end) = (
                u32::from(start.offset()) as usize,
                u32::from(end.offset()) as usize,
            );
            // The resolved-order safety net: the named check rejects an inversion
            // the client spelled, and this keeps `start <= end` before the slice
            // whatever the two resolutions did.
            if start > end {
                return Err(EditError::InvalidUtf16Position {
                    line: range.start.line,
                    character: range.start.character,
                });
            }
            // The text this change leaves, from the lengths alone: checked
            // before the new text exists, so a refusal has nothing to undo.
            let new_len = text.len() - (end - start) + change.text.len();
            if !within_input_limit(new_len as u64) {
                return Err(EditError::TooLarge {
                    bytes: new_len as u64,
                });
            }
            let mut new_text = String::with_capacity(new_len);
            new_text.push_str(&text[..start]);
            new_text.push_str(&change.text);
            new_text.push_str(&text[end..]);
            // The resolved range, recorded against the text this change was
            // applied to: a fact a byte-addressed consumer cannot recover from
            // the new text alone.
            outcome.edits.push(ByteEdit::new(
                TextRange::new(
                    TextSize::from(u32::try_from(start).expect("a resolved offset is a u32")),
                    TextSize::from(u32::try_from(end).expect("a resolved offset is a u32")),
                ),
                change.text.clone(),
            ));
            *text = new_text;
            *line_index = crate::text::LineIndex::new(text);
            Ok(outcome)
        }
    }
}

/// Pure byte-range replacement helper (also used by unit tests).
pub fn apply_byte_edit(text: &str, range: TextRange, replacement: &str) -> String {
    let mut out = String::with_capacity(text.len() + replacement.len());
    out.push_str(&text[..u32::from(range.start()) as usize]);
    out.push_str(replacement);
    out.push_str(&text[u32::from(range.end()) as usize..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::{TextPosition, TextRange};

    fn range(start: (u32, u32), end: (u32, u32)) -> lsp_types::Range {
        lsp_types::Range {
            start: lsp_types::Position {
                line: start.0,
                character: start.1,
            },
            end: lsp_types::Position {
                line: end.0,
                character: end.1,
            },
        }
    }

    fn change(
        range: Option<lsp_types::Range>,
        text: &str,
    ) -> lsp_types::TextDocumentContentChangeEvent {
        lsp_types::TextDocumentContentChangeEvent {
            range,
            range_length: None,
            text: text.to_string(),
        }
    }

    #[test]
    fn full_replace() {
        let mut doc = Document::new("file:///a.ets", 0, "old");
        doc.apply_changes(1, &[change(None, "new text")]).unwrap();
        assert_eq!(doc.text(), "new text");
        assert_eq!(doc.version(), 1);
    }

    #[test]
    fn incremental_edit_in_line() {
        let mut doc = Document::new("file:///a.ets", 0, "hello, world");
        doc.apply_changes(1, &[change(Some(range((0, 5), (0, 5))), " there")])
            .unwrap();
        assert_eq!(doc.text(), "hello there, world");
    }

    #[test]
    fn multiline_edit_updates_line_index() {
        let mut doc = Document::new("file:///a.ets", 0, "ab\ncd");
        doc.apply_changes(1, &[change(Some(range((0, 1), (1, 1))), "X\nY")])
            .unwrap();
        assert_eq!(doc.text(), "aX\nYd");
        assert_eq!(doc.line_index().line_count(), 2);
    }

    #[test]
    fn sequential_changes_apply_in_order() {
        let mut doc = Document::new("file:///a.ets", 0, "abc");
        doc.apply_changes(
            1,
            &[
                change(Some(range((0, 0), (0, 1))), "X"),
                change(Some(range((0, 2), (0, 3))), "Y"),
            ],
        )
        .unwrap();
        assert_eq!(doc.text(), "XbY");
    }

    #[test]
    fn version_must_increase() {
        let mut doc = Document::new("file:///a.ets", 5, "abc");
        let err = doc.apply_changes(5, &[change(None, "x")]).unwrap_err();
        assert_eq!(err, EditError::VersionTooOld { current: 5, new: 5 });
    }

    /// A batch is one statement about one document: a change that cannot be
    /// applied rejects the *whole* batch, leaving text, index and version as
    /// they were.
    ///
    /// The first change below applies cleanly on its own and only the second is
    /// inverted; applying them one by one would leave `"xet a = 1;…"` behind at
    /// the old version.
    #[test]
    fn a_rejected_batch_leaves_the_document_untouched() {
        let original = "let a = 1;\nlet b = 2;\n";
        let mut doc = Document::new("file:///a.ets", 1, original);
        let error = doc
            .apply_changes(
                2,
                &[
                    change(Some(range((0, 4), (0, 5))), "x"),
                    change(Some(range((1, 9), (1, 0))), "y"),
                ],
            )
            .expect_err("the batch carries an inverted range and applies nothing");
        assert_eq!(
            error,
            EditError::InvalidUtf16Position {
                line: 1,
                character: 9
            }
        );
        assert_eq!(
            doc.text(),
            original,
            "the applied prefix of a rejected batch is not a document"
        );
        assert_eq!(
            doc.version(),
            1,
            "a rejected batch does not move the version"
        );
        assert_eq!(
            doc.line_index().line_count(),
            3,
            "the line index still describes the text the document kept"
        );
    }

    /// A range the client spelled **inverted** is refused even when the
    /// specification's clamp would collapse both ends onto one byte.
    ///
    /// `("ab\ncd", (0,4)-(0,2))`: line 0 is 2 UTF-16 units, so the clamp resolves
    /// both ends to the same byte and a check on the resolved offsets would apply
    /// the change as an insertion at the line end. The named positions are
    /// compared first, so nothing is written.
    #[test]
    fn a_named_inverted_range_is_refused_before_the_clamp_can_mask_it() {
        let mut doc = Document::new("file:///a.ets", 1, "ab\ncd");
        let error = doc
            .apply_changes(2, &[change(Some(range((0, 4), (0, 2))), "Z")])
            .expect_err("the named positions are inverted");
        assert_eq!(
            error,
            EditError::InvalidUtf16Position {
                line: 0,
                character: 4
            }
        );
        assert_eq!(doc.text(), "ab\ncd", "nothing was applied");
        assert_eq!(
            doc.version(),
            1,
            "a rejected batch does not move the version"
        );

        // The same shape, one unit higher.
        let error = doc
            .apply_changes(2, &[change(Some(range((0, 5), (0, 3))), "Z")])
            .expect_err("still inverted");
        assert_eq!(
            error,
            EditError::InvalidUtf16Position {
                line: 0,
                character: 5
            }
        );

        // A named-ordered range whose ends clamp to the same byte is not an
        // inversion: it is an empty insertion at the line end, and still applies.
        let outcome = doc
            .apply_changes(2, &[change(Some(range((0, 2), (0, 4))), "Z")])
            .expect("an ordered range that clamps is the spec's shape");
        assert_eq!(doc.text(), "abZ\ncd");
        assert_eq!(
            outcome.clamped.len(),
            1,
            "the clamp is reported once: {outcome:?}"
        );
    }

    #[test]
    fn byte_edit_helper() {
        let text = "abcdef";
        let out = apply_byte_edit(text, TextRange::new(1u32.into(), 4u32.into()), "XY");
        assert_eq!(out, "aXYef");
        assert_eq!(u32::from(TextPosition::new(3)), 3);
    }

    /// A batch whose **result** would be past the per-file input limit is
    /// refused whole, while the same batch one byte smaller applies — so the
    /// predicate is `>` and not `>=`, measured at the real boundary.
    ///
    /// The document starts one byte short of the limit with a single *small*
    /// change, the case a per-change bound would miss.
    ///
    /// What it does **not** cover: the >4 GiB texts the same bound protects the
    /// `u32` model from (pinned in `line_index`), and the session-level refusal
    /// (`tests/protocol/notification_policy.rs`).
    #[test]
    fn a_batch_that_would_leave_the_text_past_the_limit_is_refused_whole() {
        let limit = MAX_INPUT_FILE_BYTES as usize;
        let mut doc = Document::new("file:///a.ets", 1, "x".repeat(limit - 1));

        let error = doc
            .apply_changes(2, &[change(Some(range((0, 1), (0, 1))), "yz")])
            .expect_err("the result is one byte past the limit");
        assert_eq!(
            error,
            EditError::TooLarge {
                bytes: limit as u64 + 1
            }
        );
        assert!(
            error
                .to_string()
                .contains(&MAX_INPUT_FILE_BYTES.to_string()),
            "the refusal names the limit: {error}"
        );
        assert_eq!(
            doc.len(),
            limit - 1,
            "the refused batch left the text exactly as it was"
        );
        assert_eq!(doc.version(), 1, "and did not move the version");

        // One byte less fits exactly: the boundary is inclusive.
        doc.apply_changes(2, &[change(Some(range((0, 1), (0, 1))), "y")])
            .expect("a result of exactly the limit is held");
        assert_eq!(doc.len(), limit);
    }

    /// A single change whose own text is past the limit is refused **before it
    /// is copied into the document**: the result can only be at least the
    /// insertion, so nothing is gained by materialising it first.
    ///
    /// The refusal reports the **insertion's** size, while the result check
    /// reports the result's size (`original.len()` bytes more) — so this pins
    /// the early check, not just the refusal.
    ///
    /// What it does **not** cover: the allocation itself, which no hermetic
    /// assertion can weigh.
    #[test]
    fn a_single_change_past_the_limit_is_refused_before_it_is_copied() {
        let original = "let a = 1;\n";
        let mut doc = Document::new("file:///a.ets", 1, original);
        let oversized = "x".repeat(MAX_INPUT_FILE_BYTES as usize + 1);

        let error = doc
            .apply_changes(2, &[change(Some(range((0, 0), (0, 0))), &oversized)])
            .expect_err("the change's own text is past the limit");
        assert_eq!(
            error,
            EditError::TooLarge {
                bytes: MAX_INPUT_FILE_BYTES + 1
            },
            "the refusal reports the change's own text, i.e. the early check fired"
        );
        assert_eq!(doc.text(), original);
        assert_eq!(doc.len(), original.len());
    }

    /// The one position LSP 3.17 defines as a clamp is **applied** at the byte
    /// the specification defines — the line's text end, before the terminator —
    /// and the clamp is reported rather than silent.
    ///
    /// A same-text client may spell `(0, 13)` for a 12-unit line; the insertion
    /// must land at byte 12, not after the newline (byte 13).
    #[test]
    fn a_character_past_the_line_end_is_clamped_at_the_line_end_and_reported() {
        let text = "const x = 1;\nconst x = 2;\n";
        let mut doc = Document::new("file:///a.ets", 1, text);
        let outcome = doc
            .apply_changes(2, &[change(Some(range((0, 13), (0, 13))), "X")])
            .expect("character 13 on a 12-unit line is the spec's clamp, not a refusal");
        assert_eq!(
            doc.text(),
            "const x = 1;X\nconst x = 2;\n",
            "the edit landed at the line's text end, not after its newline"
        );
        assert_eq!(doc.version(), 2, "the batch applied, so the version moved");
        assert_eq!(
            outcome.clamped,
            vec![ClampedPosition {
                named: lsp_types::Position {
                    line: 0,
                    character: 13
                },
                line_length: 12
            }],
            "the clamp names the position the client sent and the line's length"
        );

        // The equal spelling is exact, and reports no clamp.
        let outcome = doc
            .apply_changes(3, &[change(Some(range((0, 12), (0, 12))), "Y")])
            .expect("character == line_length is a position the text contains");
        assert_eq!(
            doc.text(),
            "const x = 1;YX\nconst x = 2;\n",
            "byte 12 is before the X the clamped change inserted there"
        );
        assert!(
            outcome.clamped.is_empty(),
            "an exact position is not a clamp: {:?}",
            outcome.clamped
        );

        // The range's **end** can be the clamped one, and it is the end that is
        // reported; the start is exact.
        let mut doc = Document::new("file:///a.ets", 1, text);
        let outcome = doc
            .apply_changes(2, &[change(Some(range((0, 0), (0, 13))), "Z")])
            .expect("the end clamps, so the whole line is replaced");
        assert_eq!(doc.text(), "Z\nconst x = 2;\n");
        assert_eq!(
            outcome.clamped,
            vec![ClampedPosition {
                named: lsp_types::Position {
                    line: 0,
                    character: 13
                },
                line_length: 12
            }],
            "only the position that was clamped is reported"
        );

        // An empty document's only line is empty (length 0), so character 1
        // defaults back to 0: the insertion lands at the document's start.
        let mut doc = Document::new("file:///a.ets", 1, "");
        let outcome = doc
            .apply_changes(2, &[change(Some(range((0, 1), (0, 1))), "X")])
            .expect("character 1 on a 0-unit line is the spec's clamp");
        assert_eq!(doc.text(), "X");
        assert_eq!(
            outcome.clamped,
            vec![ClampedPosition {
                named: lsp_types::Position {
                    line: 0,
                    character: 1
                },
                line_length: 0
            }]
        );

        // A refused batch reports **no** clamp: nothing was applied, so nothing
        // was clamped, even though the first position resolved by clamping.
        let mut doc = Document::new("file:///a.ets", 1, text);
        let error = doc
            .apply_changes(
                2,
                &[
                    change(Some(range((0, 13), (0, 13))), "X"),
                    change(Some(range((9, 0), (9, 1))), "y"),
                ],
            )
            .expect_err("the second change names a line the text does not have");
        assert_eq!(
            error,
            EditError::InvalidUtf16Position {
                line: 9,
                character: 0
            }
        );
        assert_eq!(
            doc.text(),
            text,
            "the clamped change of a rejected batch was not applied either"
        );
    }

    /// Every shape of position the text does not contain is refused instead of
    /// clamped, and the refusal leaves the document exactly as it was.
    ///
    /// A clamped position is the **query** answer; an edit applied at it writes
    /// the replacement where the client named no byte. The shapes below are the
    /// ones the specification defines no answer for; the one it does define (a
    /// `character` past its line's length) is clamped and reported
    /// ([`a_character_past_the_line_end_is_clamped_at_the_line_end_and_reported`]).
    #[test]
    fn an_out_of_range_position_is_refused_instead_of_clamped() {
        let cases: [(&str, (u32, u32), &str); 4] = [
            ("ab\ncd", (2, 0), "past the last line"),
            (
                "ab\ncd",
                (u32::MAX, u32::MAX),
                "a line and a character that cannot exist",
            ),
            ("a😀b", (0, 2), "inside the surrogate pair"),
            ("", (1, 0), "a second line where the empty text has one"),
        ];
        for (text, (line, character), why) in cases {
            let position = range((line, character), (line, character));
            let mut doc = Document::new("file:///a.ets", 1, text);
            let error = doc
                .apply_changes(2, &[change(Some(position), "x")])
                .expect_err(why);
            assert_eq!(
                error,
                EditError::InvalidUtf16Position { line, character },
                "{why}: the refusal names the position the text does not contain"
            );
            assert_eq!(doc.text(), text, "{why}: the text is untouched");
            assert_eq!(doc.version(), 1, "{why}: the version does not move");
        }

        // The **end** of a range can be the position that fails, and it is the
        // end that is named — not the start, which the text does contain.
        let mut doc = Document::new("file:///a.ets", 1, "ab\ncd");
        let error = doc
            .apply_changes(2, &[change(Some(range((0, 0), (5, 0))), "x")])
            .expect_err("the range's end names no byte");
        assert_eq!(
            error,
            EditError::InvalidUtf16Position {
                line: 5,
                character: 0
            }
        );
        assert_eq!(doc.text(), "ab\ncd");
    }

    /// The refusal is exact, not merely cautious: every position the text does
    /// contain still applies — a line end, the document end, a trailing
    /// newline's empty last line, a whole astral character, and the empty
    /// document's only position.
    #[test]
    fn a_position_the_text_contains_still_applies() {
        let mut doc = Document::new("file:///a.ets", 1, "ab\ncd");
        doc.apply_changes(2, &[change(Some(range((0, 2), (0, 2))), "X")])
            .unwrap();
        assert_eq!(doc.text(), "abX\ncd", "the end of line 0 is a position");

        let mut doc = Document::new("file:///a.ets", 1, "a😀b");
        doc.apply_changes(2, &[change(Some(range((0, 1), (0, 3))), "X")])
            .unwrap();
        assert_eq!(doc.text(), "aXb", "the pair's two units are its extent");

        let mut doc = Document::new("file:///a.ets", 1, "a😀b");
        doc.apply_changes(2, &[change(Some(range((0, 4), (0, 4))), "X")])
            .unwrap();
        assert_eq!(doc.text(), "a😀bX", "the end of the document is a position");

        let mut doc = Document::new("file:///a.ets", 1, "ab\n");
        doc.apply_changes(2, &[change(Some(range((1, 0), (1, 0))), "X")])
            .unwrap();
        assert_eq!(
            doc.text(),
            "ab\nX",
            "a trailing newline opens an empty line"
        );

        let mut doc = Document::new("file:///a.ets", 1, "");
        doc.apply_changes(2, &[change(Some(range((0, 0), (0, 0))), "X")])
            .unwrap();
        assert_eq!(doc.text(), "X", "the empty document has one position");
    }

    /// The refusal is the batch's, not the change's: a batch whose first change
    /// applies and whose second names a missing position leaves the document
    /// untouched, like the inverted-range case above.
    #[test]
    fn an_out_of_range_position_refuses_the_whole_batch() {
        let original = "let a = 1;\nlet b = 2;\n";
        let mut doc = Document::new("file:///a.ets", 1, original);
        let error = doc
            .apply_changes(
                2,
                &[
                    change(Some(range((0, 4), (0, 5))), "x"),
                    change(Some(range((9, 0), (9, 1))), "y"),
                ],
            )
            .expect_err("the second change names a line the text does not have");
        assert_eq!(
            error,
            EditError::InvalidUtf16Position {
                line: 9,
                character: 0
            }
        );
        assert_eq!(
            doc.text(),
            original,
            "the applied prefix of a rejected batch is not a document"
        );
        assert_eq!(
            doc.version(),
            1,
            "a rejected batch does not move the version"
        );
    }

    /// The batch's **running** text is bounded, not only its result: a batch
    /// whose middle crosses the limit and comes back under it is refused whole,
    /// at the text that crossed.
    ///
    /// All three changes are legal on their own; only the text passed through
    /// (`limit + 1` bytes after the second) is past the limit. The refusal
    /// reports that running text's size, so an implementation measuring only the
    /// result — exactly the limit — has no error to report and fails here.
    ///
    /// Two checks refuse this batch, so each has its own single-site guard
    /// ([`a_change_into_a_text_past_the_limit_is_refused_before_it_is_mapped`],
    /// [`a_single_change_that_would_leave_the_text_past_the_limit_is_refused`]).
    ///
    /// What it does **not** cover: the >`u32::MAX` text (`line_index` pins the
    /// boundary arithmetic) and the session-level refusal
    /// (`tests/protocol/notification_policy.rs`).
    #[test]
    fn a_batch_whose_running_text_crosses_the_limit_is_refused_whole() {
        let limit = MAX_INPUT_FILE_BYTES as usize;
        let mut doc = Document::new("file:///a.ets", 1, "x");
        let at_the_limit = "y".repeat(limit);
        let error = doc
            .apply_changes(
                2,
                &[
                    // The text after it is exactly the limit: within it.
                    change(None, &at_the_limit),
                    // The text after it is one byte past the limit.
                    change(Some(range((0, 0), (0, 0))), "z"),
                    // The batch's result is exactly the limit again.
                    change(Some(range((0, 0), (0, 1))), ""),
                ],
            )
            .expect_err("the text the batch passes through is past the limit");
        assert_eq!(
            error,
            EditError::TooLarge {
                bytes: limit as u64 + 1
            },
            "the refusal reports the running text, not the batch's result"
        );
        assert_eq!(doc.text(), "x", "the refused batch left the text as it was");
        assert_eq!(doc.version(), 1, "and did not move the version");
    }

    /// A change is refused **before** its positions are mapped when the text it
    /// would be mapped into is already past the limit: no position is resolved
    /// through, and no slice is taken of, a text the cap does not cover.
    ///
    /// The refusal reports `limit + 1` (the text it refused to map into), not
    /// the `limit + 2` an implementation without the entry check would report at
    /// the result.
    ///
    /// What it does **not** cover: how such a document is built — only an
    /// in-process caller of the public constructors can, because the protocol
    /// routes refuse the text at `didOpen`/`didChange`.
    #[test]
    fn a_change_into_a_text_past_the_limit_is_refused_before_it_is_mapped() {
        let limit = MAX_INPUT_FILE_BYTES as usize;
        let mut doc = Document::new("file:///a.ets", 1, "x".repeat(limit + 1));
        let error = doc
            .apply_changes(2, &[change(Some(range((0, 0), (0, 0))), "y")])
            .expect_err("the text the change is mapped into is past the limit");
        assert_eq!(
            error,
            EditError::TooLarge {
                bytes: limit as u64 + 1
            },
            "the refusal reports the text it refused to map into"
        );
        assert_eq!(
            doc.len(),
            limit + 1,
            "the refused batch left the text as it was"
        );
        assert_eq!(doc.version(), 1, "and did not move the version");

        // The batch's **result** is measured as well, so an empty batch that
        // already holds an oversized text is still refused: the entry check
        // cannot see that case.
        let error = doc
            .apply_changes(2, &[])
            .expect_err("the batch's result is the text the document already has");
        assert_eq!(
            error,
            EditError::TooLarge {
                bytes: limit as u64 + 1
            },
            "the result check measures the text the batch would leave"
        );
        assert_eq!(doc.len(), limit + 1);
        assert_eq!(doc.version(), 1, "an empty refused batch moves nothing");
    }

    /// [`apply_change`] refuses to leave a text past the limit as well, and this
    /// test distinguishes that check from the other two: the text it is mapped
    /// into is *within* the limit and there is no batch result behind it.
    #[test]
    fn a_single_change_that_would_leave_the_text_past_the_limit_is_refused() {
        let limit = MAX_INPUT_FILE_BYTES as usize;
        let mut doc = Document::new("file:///a.ets", 1, "x".repeat(limit - 1));
        let error = apply_change(&mut doc, &change(Some(range((0, 0), (0, 0))), "yz"))
            .expect_err("the text the change leaves is one byte past the limit");
        assert_eq!(
            error,
            EditError::TooLarge {
                bytes: limit as u64 + 1
            },
            "the refusal reports the text the change would have left"
        );
        assert_eq!(doc.len(), limit - 1, "the refusal left the text as it was");
        assert_eq!(doc.version(), 1, "and the version alone");
    }

    #[test]
    fn crlf_and_emoji_edits() {
        let mut doc = Document::new("file:///a.ets", 0, "a😀b");
        // Replace '😀' (UTF-16 units 1..3) with 'x'.
        doc.apply_changes(1, &[change(Some(range((0, 1), (0, 3))), "x")])
            .unwrap();
        assert_eq!(doc.text(), "axb");
    }
}
