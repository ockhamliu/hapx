//! Protocol projection for the shared inlay-hint facts.
//!
//! The facts themselves — which hints exist, where they anchor, what they say
//! and what a resolve may add — are [`crate::analysis::hints`]' and stay free
//! of protocol types. This module is the only place they become `lsp_types`
//! values: the byte anchor is projected through the document's line index, the
//! two families map to [`InlayHintKind`], and the request's `range` is converted
//! through the caret entry (the feature layer's one position → offset rule).
//!
//! # Range and buffer state
//!
//! A hint is answered only when its insertion point lies in the client's range;
//! the analysis scan additionally visits only bodies that intersect the range,
//! so the inference work is bounded by the viewport. The document is the open
//! overlay when the client has the file open and the published input otherwise
//! ([`document_for`]), so a closed project file behind a viewport answers the
//! same hints it would while open — never a hint computed over other text.
//!
//! # The bounded answer, and why truncation is visible
//!
//! `InlayHint[]` has no `isIncomplete`, so a capped array would look complete
//! to the client. The analysis answer therefore keeps the truncation fact
//! ([`crate::analysis::hints::Hints::truncated`]) and this module returns it
//! beside the hints ([`InlayHintAnswer`]); the session turns it into one
//! bounded `window/logMessage` (see the dispatcher's compute), so a user who
//! hits the product bound is told the answer is a prefix. The contract is also
//! stated in the protocol coverage matrix's entry reason.
//!
//! # Resolve
//!
//! The initial answer is complete (label, kind, padding) and carries
//! [`HintData`] as `data`: the schema version, the document URI, the snapshot
//! revision the answer was computed over and the hint's kind. `inlayHint/resolve`
//! is a **validation**, not a second source of truth: it answers the hint
//! unchanged unless the revision still matches, the current text still produces
//! the same hint of the same family at the same anchor, and the analysis fact
//! carries a late-bound detail. Only then is the tooltip attached. Stale or
//! unrelated `data` therefore returns the hint exactly as the client sent it,
//! the protocol's documented fallback.
//!
//! The client owns `data`, so the envelope is consumed without a copy
//! (`InlayHint::data.take()`), its URI is bounded before it is used, and a
//! payload with more than the schema's fields is rejected outright — a resolve
//! can never amplify what a client sent. The tooltip itself is bounded too; see
//! [`MAX_TOOLTIP_CHARS`].

use lsp_types::{
    InlayHint, InlayHintKind, InlayHintLabel, InlayHintParams, InlayHintTooltip, Position,
};
use serde::{Deserialize, Serialize};

use crate::analysis::hints::{self, HintKind};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::features::caret;
use crate::features::lsp_projection::to_lsp_range;
use crate::text::{Document, TextRange};

/// The `data` schema version this module serializes and accepts.
///
/// A future change to the payload's meaning bumps it; `data` of another version
/// is answered unchanged rather than reinterpreted.
const HINT_DATA_VERSION: u32 = 1;

/// The most characters of tooltip **content** this module publishes.
///
/// A tooltip is a declaration's own header text, which can be a long parameter
/// list; the editor renders it in a hover, and a multi-kilobyte string there is
/// noise. Longer headers are cut with the `…` marker, which adds one character:
/// a truncated tooltip is [`MAX_TOOLTIP_CHARS`] + 1 characters long.
const MAX_TOOLTIP_CHARS: usize = 200;

/// The longest document URI a `data` envelope may name, in bytes.
///
/// The envelope is client-controlled input; this bound is what keeps a forged
/// payload from making the server hold or echo an unbounded string. A real
/// `file:` URI of a source file is far below it.
const MAX_HINT_URI_BYTES: usize = 4096;

/// The exact field count of [`HintData`]: `v`, `uri`, `revision`, `kind`.
const HINT_DATA_FIELDS: usize = 4;

/// The versioned `data` an unresolved hint carries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HintData {
    /// The schema version ([`HINT_DATA_VERSION`]).
    v: u32,
    /// The document the hint was computed for.
    uri: String,
    /// The snapshot revision the answer was computed over. A resolve against a
    /// different revision must not attach content it did not prove.
    revision: u64,
    /// The hint's family, so a resolve cannot attach one family's detail to
    /// another's hint.
    kind: WireKind,
}

/// The serialized spelling of [`HintKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum WireKind {
    Type,
    Parameter,
}

impl WireKind {
    fn of(kind: HintKind) -> WireKind {
        match kind {
            HintKind::Type => WireKind::Type,
            HintKind::Parameter => WireKind::Parameter,
        }
    }

    fn hint_kind(self) -> HintKind {
        match self {
            WireKind::Type => HintKind::Type,
            WireKind::Parameter => HintKind::Parameter,
        }
    }
}

/// One `textDocument/inlayHint` answer: the hints, and whether the scan hit its
/// own bound and returned a source-order prefix.
#[derive(Debug, Clone, Default)]
pub struct InlayHintAnswer {
    pub hints: Vec<InlayHint>,
    /// The analysis scan stopped at its count bound; the session reports the
    /// truncation to the client as one bounded `window/logMessage`.
    pub truncated: bool,
}

/// The protocol answer is the hint array itself: the truncation fact is the
/// session's to report (once, through its log channel), not a wire field —
/// `InlayHint[]` has no such field.
impl Serialize for InlayHintAnswer {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.hints.serialize(serializer)
    }
}

/// The protocol answer to one `textDocument/inlayHint` request.
pub(crate) fn document_inlay_hints(
    snapshot: &AnalysisSnapshot,
    params: &InlayHintParams,
) -> InlayHintAnswer {
    let uri = params.text_document.uri.as_str();
    let Some(document) = document_for(snapshot, uri) else {
        return InlayHintAnswer::default();
    };
    let Some(file) = snapshot.file_id(uri) else {
        return InlayHintAnswer::default();
    };
    let start = caret::offset(&document, params.range.start);
    let end = caret::offset(&document, params.range.end);
    // An empty or inverted range names no insertion point; the point query is
    // `inlayHint/resolve`'s and never a request's.
    if end <= start {
        return InlayHintAnswer::default();
    }
    let answer = hints::hints_in_range(snapshot, file, TextRange::new(start, end));
    InlayHintAnswer {
        hints: answer
            .hints
            .into_iter()
            .map(|hint| project(&document, uri, snapshot.revision, hint))
            .collect(),
        truncated: answer.truncated,
    }
}

/// The protocol answer to one `inlayHint/resolve` request.
///
/// See the module docs: this attaches the analysis detail only for a hint the
/// current snapshot still proves, and returns anything else unchanged.
pub(crate) fn resolve_inlay_hint(snapshot: &AnalysisSnapshot, mut hint: InlayHint) -> InlayHint {
    // Consume the client's payload instead of copying it: `data` is whatever
    // the client sent. The value is put back whichever way the validation ends
    // — the protocol's fallback is the hint the client sent, not a stripped
    // one — so the one copy the envelope needs is the one it arrived in.
    let Some(value) = hint.data.take() else {
        return hint;
    };
    let tooltip = resolved_tooltip(snapshot, &value, &hint);
    hint.data = Some(value);
    if let Some(tooltip) = tooltip {
        hint.tooltip = Some(InlayHintTooltip::String(tooltip));
    }
    hint
}

/// The tooltip a resolve may attach, or `None` for every answer that must stay
/// exactly as the client sent it.
fn resolved_tooltip(
    snapshot: &AnalysisSnapshot,
    value: &serde_json::Value,
    hint: &InlayHint,
) -> Option<String> {
    let data = decode_data(value)?;
    if data.v != HINT_DATA_VERSION || data.revision != snapshot.revision {
        return None;
    }
    let document = document_for(snapshot, &data.uri)?;
    let file = snapshot.file_id(&data.uri)?;
    let anchor = caret::offset(&document, hint.position);
    // Identity: the same family, the same rendered label, at the same anchor.
    // A hint the text no longer produces must not gain content.
    let found = hints::hint_at(snapshot, file, anchor, data.kind.hint_kind())?;
    if label_text(&hint.label)? != found.label {
        return None;
    }
    found.detail.map(|detail| bounded_tooltip(&detail))
}

/// Project one analysis hint into the protocol's shape.
fn project(
    document: &Document,
    uri: &str,
    revision: u64,
    hint: crate::analysis::hints::Hint,
) -> InlayHint {
    let position: Position = to_lsp_range(document, TextRange::empty(hint.anchor)).start;
    let kind = match hint.kind {
        HintKind::Type => InlayHintKind::TYPE,
        HintKind::Parameter => InlayHintKind::PARAMETER,
    };
    InlayHint {
        position,
        label: InlayHintLabel::String(hint.label),
        kind: Some(kind),
        text_edits: None,
        tooltip: None,
        padding_left: None,
        // A parameter hint renders `name:` immediately before the argument; the
        // padding is the space between the label and the argument, not part of
        // the label itself.
        padding_right: match hint.kind {
            HintKind::Type => None,
            HintKind::Parameter => Some(true),
        },
        data: serde_json::to_value(HintData {
            v: HINT_DATA_VERSION,
            uri: uri.to_string(),
            revision,
            kind: WireKind::of(hint.kind),
        })
        .ok(),
    }
}

/// The document a hint query reads: the open overlay first, the published
/// input otherwise.
fn document_for(snapshot: &AnalysisSnapshot, uri: &str) -> Option<Document> {
    snapshot
        .document(uri)
        .map(|document| (**document).clone())
        .or_else(|| snapshot.input_document(uri))
}

/// The `data` payload, or `None` when the client's value is not this schema.
///
/// The value is consumed, never cloned, and inspected only through its shape:
/// a non-object, an object with more fields than the schema has, or a URI past
/// [`MAX_HINT_URI_BYTES`] is refused before deserialization.
fn decode_data(value: &serde_json::Value) -> Option<HintData> {
    let object = value.as_object()?;
    if object.len() != HINT_DATA_FIELDS {
        return None;
    }
    let uri_bytes = object.get("uri")?.as_str()?.len();
    if uri_bytes > MAX_HINT_URI_BYTES {
        return None;
    }
    HintData::deserialize(value).ok()
}

/// `detail` cut to [`MAX_TOOLTIP_CHARS`] with an explicit marker.
fn bounded_tooltip(detail: &str) -> String {
    if detail.chars().count() <= MAX_TOOLTIP_CHARS {
        return detail.to_string();
    }
    let mut bounded = detail.chars().take(MAX_TOOLTIP_CHARS).collect::<String>();
    bounded.push('…');
    bounded
}

/// The label text of a hint the client sent back, when it is the scalar shape
/// this server emits.
fn label_text(label: &InlayHintLabel) -> Option<&str> {
    match label {
        InlayHintLabel::String(text) => Some(text),
        InlayHintLabel::LabelParts(_) => None,
    }
}
