//! Protocol projection for type hierarchy:
//! `textDocument/prepareTypeHierarchy`, `typeHierarchy/supertypes` and
//! `typeHierarchy/subtypes`.
//!
//! The semantic half is [`crate::analysis::type_hierarchy`]'s. This module
//! owns the caret anchor, the versioned `TypeHierarchyItem.data` identity
//! envelope, and the `SurfaceDecl` → `lsp_types::TypeHierarchyItem` projection.
//! Every item carries the declaration's full range and its name token, so the
//! client can reveal both the declaration and the exact name.
//!
//! # Identity, not a path index
//!
//! `data` is a versioned envelope of `(session, path, name token, name text,
//! file revision)`. A later `supertypes`/`subtypes` request resolves that
//! identity through the current snapshot and re-checks the declaration's own
//! name token, name text and kind; it never trusts an index into a path list.
//! A stale item (the file moved on, the buffer was closed and reopened, the
//! declaration disappeared) and an item minted by another session answer the
//! protocol's safe empty result instead of a guessed declaration.
//!
//! # Bounded client payload
//!
//! `item.data` is client-controlled: a request can echo any JSON value. The
//! envelope is bounded before it is cloned and deserialized, so a huge, deep or
//! over-long value is refused instead of walked.

use std::path::PathBuf;

use lsp_types::{
    TypeHierarchyItem, TypeHierarchyPrepareParams, TypeHierarchySubtypesParams,
    TypeHierarchySupertypesParams,
};
use serde::{Deserialize, Serialize};

use crate::analysis::sdk_surface::SurfaceDecl;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::analysis::type_hierarchy::{self, TypeHierarchyOutcome, is_type_hierarchy_type};
use crate::features::lsp_projection::{symbol_kind_for_surface_decl, to_lsp_range};
use crate::features::request::RequestContext;
use crate::text::{TextRange, path_to_uri, uri_to_path};

/// The identity envelope's format version. A `data` value with another version
/// is not ours and answers nothing.
const IDENTITY_VERSION: u8 = 1;

/// The client-controlled `data` envelope's node cap. The envelope is a flat
/// record with a dozen fields; anything deeper or wider is not this server's
/// item.
const MAX_ENVELOPE_NODES: usize = 64;

/// The longest string an envelope may carry. Paths are the long field; a name
/// is separately capped below.
const MAX_ENVELOPE_STRING_BYTES: usize = 8192;

/// The longest declaration name an envelope may assert.
const MAX_NAME_BYTES: usize = 1024;

/// A type-hierarchy answer the snapshot cannot prove.
///
/// The handler maps this to the protocol's `RequestFailed`; a silently short
/// list would look like a successful hierarchy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeHierarchyUnavailable {
    pub message: String,
}

/// The versioned identity carried in `TypeHierarchyItem.data`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct IdentityEnvelope {
    version: u8,
    /// The LSP session that minted the item. A different session's item is
    /// refused even when its path and revisions happen to match.
    session: u64,
    /// Whether the declaring file was an open buffer when the item was minted.
    /// Open and published revisions are different counters, so the flag says
    /// which one `revision` below belongs to.
    open: bool,
    /// The declaring file's revision: the **host's** open-document counter when
    /// the buffer was open (monotonic across close/reopen, unlike the client's
    /// LSP version), else the published input's revision. Unrelated project
    /// edits do not stale an item; an edit to the declaring file does.
    revision: u64,
    path: String,
    /// The declaration's name text. The name range alone cannot distinguish two
    /// declaration shapes written at the same offsets.
    name: String,
    name_start: u32,
    name_end: u32,
}

/// The protocol answer to one `textDocument/prepareTypeHierarchy` request.
///
/// A caret that names no declaration, or names a declaration that is not a
/// nominal type body, answers the protocol's `null`.
pub(crate) fn prepare_type_hierarchy(
    snapshot: &AnalysisSnapshot,
    params: &TypeHierarchyPrepareParams,
) -> Option<Vec<TypeHierarchyItem>> {
    if snapshot.cancelled() {
        return None;
    }
    let context = RequestContext::new(snapshot);
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    let position = params.text_document_position_params.position;
    let (occurrence, _) = context.declaration_at(uri, position)?;
    let module = context.graph().load_uri(&occurrence.uri)?;
    let semantics = context.semantics();
    let declaration = semantics
        .surface()
        .declaration_at(&module, occurrence.range)?;
    if !is_type_hierarchy_type(declaration.kind) {
        return None;
    }
    to_item(snapshot, &declaration).map(|item| vec![item])
}

/// The protocol answer to one `typeHierarchy/supertypes` request.
pub(crate) fn type_hierarchy_supertypes(
    snapshot: &AnalysisSnapshot,
    params: &TypeHierarchySupertypesParams,
) -> Result<Option<Vec<TypeHierarchyItem>>, TypeHierarchyUnavailable> {
    if snapshot.cancelled() {
        return Err(TypeHierarchyUnavailable {
            message: "type hierarchy query was cancelled".to_string(),
        });
    }
    let context = RequestContext::new(snapshot);
    let Some(declaration) = declaration_from_item(&context, &params.item) else {
        return Ok(None);
    };
    let semantics = context.semantics();
    match type_hierarchy::direct_supertypes(snapshot, &semantics, &declaration) {
        TypeHierarchyOutcome::Items(items) => project_items(snapshot, &items).map(Some),
        TypeHierarchyOutcome::Unavailable(message) => Err(TypeHierarchyUnavailable { message }),
    }
}

/// The protocol answer to one `typeHierarchy/subtypes` request.
pub(crate) fn type_hierarchy_subtypes(
    snapshot: &AnalysisSnapshot,
    params: &TypeHierarchySubtypesParams,
) -> Result<Option<Vec<TypeHierarchyItem>>, TypeHierarchyUnavailable> {
    if snapshot.cancelled() {
        return Err(TypeHierarchyUnavailable {
            message: "type hierarchy query was cancelled".to_string(),
        });
    }
    let context = RequestContext::new(snapshot);
    let Some(declaration) = declaration_from_item(&context, &params.item) else {
        return Ok(None);
    };
    let semantics = context.semantics();
    match type_hierarchy::direct_subtypes(snapshot, &semantics, &declaration) {
        TypeHierarchyOutcome::Items(items) => project_items(snapshot, &items).map(Some),
        TypeHierarchyOutcome::Unavailable(message) => Err(TypeHierarchyUnavailable { message }),
    }
}

/// Resolve one item's identity in the current snapshot, or answer nothing.
///
/// A malformed/foreign envelope, a version mismatch, a session or revision that
/// moved, a name that no longer matches, and an identity that no longer names a
/// nominal type body are all the same safe answer: `None`.
fn declaration_from_item(
    context: &RequestContext<'_>,
    item: &TypeHierarchyItem,
) -> Option<SurfaceDecl> {
    // Bound the client payload before copying it: `data` is unbounded client
    // input, so the clone below is only paid for the shape this server accepts
    // (at most [`MAX_ENVELOPE_NODES`] nodes and bounded strings).
    if !envelope_within_bound(item.data.as_ref()?) {
        return None;
    }
    let envelope: IdentityEnvelope = serde_json::from_value(item.data.clone()?).ok()?;
    if envelope.version != IDENTITY_VERSION {
        return None;
    }
    if envelope.session != context.snapshot().session() {
        return None;
    }
    if envelope.path.len() > MAX_ENVELOPE_STRING_BYTES || envelope.name.len() > MAX_NAME_BYTES {
        return None;
    }
    let path = PathBuf::from(&envelope.path);
    // The URI route and the identity must name the same file: a client cannot
    // route by one source URI and resolve another file's declaration. Accept
    // either the canonical URI this server mints for the path or a spelling
    // that decodes to the same path (clients may percent-escape differently).
    let uri_names_path = item.uri.as_str() == path_to_uri(&path)
        || uri_to_path(item.uri.as_str()).is_some_and(|decoded| decoded == path);
    if !uri_names_path {
        return None;
    }
    match (
        envelope.open,
        context.snapshot().open_file_revision(&path),
        context.snapshot().input_revision(&path),
    ) {
        (true, Some(revision), _) | (false, None, Some(revision))
            if revision == envelope.revision => {}
        _ => return None,
    }
    let module = context.graph().load(&path)?;
    let range = TextRange::new(envelope.name_start.into(), envelope.name_end.into());
    let semantics = context.semantics();
    let declaration = semantics.surface().declaration_at(&module, range)?;
    if declaration.name_range != range
        || !is_type_hierarchy_type(declaration.kind)
        || declaration.name.as_deref() != Some(envelope.name.as_str())
    {
        return None;
    }
    Some(declaration)
}

/// Project every declaration in one edge answer, or refuse the whole answer.
///
/// A projection failure is not a shorter hierarchy: it would silently drop a
/// proven edge, so the request fails closed instead.
fn project_items(
    snapshot: &AnalysisSnapshot,
    declarations: &[SurfaceDecl],
) -> Result<Vec<TypeHierarchyItem>, TypeHierarchyUnavailable> {
    declarations
        .iter()
        .map(|declaration| {
            to_item(snapshot, declaration).ok_or_else(|| TypeHierarchyUnavailable {
                message: "a type hierarchy declaration could not be projected".to_string(),
            })
        })
        .collect()
}

/// Project one declaration into a `TypeHierarchyItem`, or answer nothing when
/// its shared projection/identity cannot be formed.
fn to_item(snapshot: &AnalysisSnapshot, declaration: &SurfaceDecl) -> Option<TypeHierarchyItem> {
    let path = &declaration.module.path;
    let (open, revision) = match (
        snapshot.open_file_revision(path),
        snapshot.input_revision(path),
    ) {
        (Some(revision), _) => (true, revision),
        (None, Some(revision)) => (false, revision),
        (None, None) => return None,
    };
    let name = declaration.name.clone()?;
    if name.len() > MAX_NAME_BYTES {
        return None;
    }
    let envelope = IdentityEnvelope {
        version: IDENTITY_VERSION,
        session: snapshot.session(),
        open,
        revision,
        path: path.to_string_lossy().into_owned(),
        name,
        name_start: u32::from(declaration.name_range.start()),
        name_end: u32::from(declaration.name_range.end()),
    };
    Some(TypeHierarchyItem {
        name: declaration.name.clone()?,
        kind: symbol_kind_for_surface_decl(declaration)?,
        tags: None,
        detail: Some(declaration.headline.clone()),
        uri: declaration.module.uri.parse().ok()?,
        range: to_lsp_range(&declaration.module.document, declaration.range),
        selection_range: to_lsp_range(&declaration.module.document, declaration.name_range),
        data: Some(serde_json::to_value(envelope).ok()?),
    })
}

/// Whether `value` holds at most [`MAX_ENVELOPE_NODES`] nodes and no string
/// longer than [`MAX_ENVELOPE_STRING_BYTES`]. Iterative, so a deeply nested
/// hostile value cannot recurse.
fn envelope_within_bound(value: &serde_json::Value) -> bool {
    let mut stack = vec![value];
    let mut nodes = 0usize;
    while let Some(value) = stack.pop() {
        nodes += 1;
        if nodes > MAX_ENVELOPE_NODES {
            return false;
        }
        match value {
            serde_json::Value::String(text) if text.len() > MAX_ENVELOPE_STRING_BYTES => {
                return false;
            }
            serde_json::Value::Array(items) => stack.extend(items),
            serde_json::Value::Object(fields) => stack.extend(fields.values()),
            _ => {}
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_identity_envelope_round_trips_through_json() {
        let envelope = IdentityEnvelope {
            version: IDENTITY_VERSION,
            session: 9,
            open: true,
            revision: 7,
            path: "/project/a.ets".to_string(),
            name: "A".to_string(),
            name_start: 12,
            name_end: 13,
        };
        let value = serde_json::to_value(&envelope).expect("serializes");
        let decoded: IdentityEnvelope = serde_json::from_value(value).expect("deserializes");
        assert_eq!(decoded.version, IDENTITY_VERSION);
        assert_eq!(decoded.session, 9);
        assert!(decoded.open);
        assert_eq!(decoded.revision, 7);
        assert_eq!(decoded.path, "/project/a.ets");
        assert_eq!(decoded.name, "A");
        assert_eq!((decoded.name_start, decoded.name_end), (12, 13));
    }

    #[test]
    fn another_format_version_is_not_ours() {
        let value = serde_json::json!({
            "version": IDENTITY_VERSION + 1,
            "session": 1,
            "open": true,
            "revision": 1,
            "path": "/project/a.ets",
            "name": "A",
            "nameStart": 0,
            "nameEnd": 1,
        });
        let envelope: IdentityEnvelope = serde_json::from_value(value).expect("shape parses");
        assert_ne!(envelope.version, IDENTITY_VERSION);
    }

    #[test]
    fn an_envelope_is_bounded_before_deserialization() {
        let mut value = serde_json::json!({ "version": IDENTITY_VERSION });
        for index in 0..MAX_ENVELOPE_NODES {
            value[format!("extra{index}")] = serde_json::Value::Null;
        }
        assert!(!envelope_within_bound(&value));

        let long = serde_json::json!({
            "version": IDENTITY_VERSION,
            "path": "a".repeat(MAX_ENVELOPE_STRING_BYTES + 1),
        });
        assert!(!envelope_within_bound(&long));

        let within = serde_json::json!({
            "version": IDENTITY_VERSION,
            "path": "/project/a.ets",
            "name": "A",
        });
        assert!(envelope_within_bound(&within));
    }
}
