//! Capability routing and result assembly: the one owner of "which pipeline
//! answers this document, and what does this capability answer when none does".
//!
//! The document-kind split (Source / Json / Json5 / Other) and the
//! per-capability answers built on it live here rather than in
//! `server::dispatch`'s capability computes, so that a business
//! rule — document ownership and the empty answer a capability owes a document
//! it does not own — is not in the session dispatcher. This module owns four
//! things and nothing else:
//!
//! 1. **The route** ([`document_route`]): the one call a capability makes to
//!    learn which pipeline owns a URI. The classification itself has one
//!    implementation — [`crate::features::config::document_kind`] over
//!    [`crate::text::DocumentKind`], derived from the path — and this module
//!    names the four classes in [`Route`], so every capability's match is
//!    exhaustive and none can fall through to a default pipeline.
//! 2. **The capability policy** ([`DocumentPolicy`]): one named answer per route,
//!    written out in full. The **closed-buffer** rule ([`ClosedBuffer`]) is part
//!    of it because it is a capability difference, not a document property: a
//!    closed source document has a published input both diagnostics and
//!    navigation can read, yet only the editor buffer carries the versioned text
//!    a pull report may project. Adding a route or changing a capability's
//!    combination is an edit here plus this module's tests, not of the state
//!    owner or the dispatcher.
//! 3. **Result assembly** ([`pull_document_diagnostics`],
//!    [`document_definition`], [`document_hover`], [`document_completion`],
//!    [`document_semantic_tokens`], [`document_code_actions`],
//!    [`document_highlights`], [`document_outline`],
//!    [`document_folding_ranges`], [`document_formatting`],
//!    [`document_range_formatting`], [`document_references`],
//!    [`document_prepare_rename`], [`document_rename`],
//!    [`document_signature_help`], [`resolve_completion_item`],
//!    [`document_selection_ranges`], [`document_linked_editing_ranges`],
//!    [`document_inlay_hints`], [`resolve_inlay_hint`]):
//!    snapshot + typed params -> protocol result. For the pull report that
//!    includes the **result-id identity policy**
//!    ([`document_previous_names_this_report`]), i.e. which client-cached id
//!    may be answered `Unchanged`; definition and hover choose the symbol
//!    answer first and consult the resource owner only after an empty symbol
//!    answer, while completion merges the source and resource candidates and
//!    carries the list's completeness verdict ([`merge_completion`]); for
//!    semantic tokens it gives a document the classifier does not own the protocol's explicit
//!    empty set instead of ArkTS tokens, leaving token classification, ordering
//!    and `resultId` to [`crate::features::semantic_tokens`]. The
//!    document-local capabilities (code actions, document highlights, outline)
//!    answer from the open buffer;
//!    their policies ([`CODE_ACTIONS`], [`DOCUMENT_HIGHLIGHTS`],
//!    [`DOCUMENT_OUTLINE`]) state whether a route is answered or refused, and
//!    the owners still produce the answer. The occurrence capabilities
//!    ([`REFERENCES`], [`RENAME`]) and signature help ([`SIGNATURE_HELP`]) take
//!    the source-language policy and thread the session's occurrence posting
//!    through to the owner; rename's request-level refusal (invalid new name,
//!    reserved word) stays the owner's and is preserved on every route. An
//!    app-resource caret is not an ArkTS symbol and is answered first, on both
//!    the source and configuration routes, by
//!    [`crate::features::resource`]; the policy above then decides
//!    only whether the ArkTS owner's answer may leave.
//! 4. **The workspace pull's plan and streaming assembly**
//!    ([`workspace_diagnostic_report`] and its session-side twin): the bounded
//!    plan over the project's check targets, the per-target `Full`/`Unchanged`
//!    identity policy, the `$/progress` partial-result boundary, and the
//!    configuration reports appended to the source half. The check itself stays
//!    in [`crate::features::diagnostics`]; this module supplies the route policy
//!    ([`WORKSPACE_DIAGNOSTICS`]) and assembles the final answer.
//!
//! # Purity and dependency direction
//!
//! This module is pure: it names no `Connection`, `TaskPool`, `Cancellation` or
//! mutable `ServerState`, performs no IO, and reads only the frozen
//! [`AnalysisSnapshot`] and typed params. The semantic queries stay in their
//! owners ([`crate::features::diagnostics`], [`crate::features::config`],
//! [`crate::features::definition`]/[`crate::features::hover`]/
//! [`crate::features::completion`], and
//! [`crate::features::resource`] for the `$r` half); nothing semantic is copied
//! here. The workspace pull takes a [`WorkspaceSink`] and a cancellation
//! predicate as *interfaces*: the sink is the session's `$/progress` writer and
//! the predicate its flag, but neither type is reachable from this module, so a
//! test can drive the assembly with a recording sink and a closure. The session
//! keeps request ownership, panic containment, cancellation, the pool,
//! notifications, document sync, `ServerState` and build advancement;
//! `tests/architecture/layer_guard.rs` pins that direction so a reverse
//! dependency on the dispatcher fails a test.

use std::collections::HashMap;
use std::path::PathBuf;

use crate::analysis::check::CheckProfile;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::features::call_hierarchy::{self, CallableUnavailable};
use crate::features::code_action;
use crate::features::completion::{self, CompletionOutcome};
use crate::features::config::{self, ConfigDiagnostics};
use crate::features::definition;
use crate::features::diagnostics::{self, WorkspaceLimits, WorkspaceOutcome, WorkspaceSink};
use crate::features::document_link;
use crate::features::document_symbol;
use crate::features::folding;
use crate::features::format::{self, FormatOutcome};
use crate::features::highlight;
use crate::features::hover;
use crate::features::inlay_hints;
use crate::features::navigation_targets;
use crate::features::references;
use crate::features::rename::{self, RenameError};
use crate::features::resource;
use crate::features::selection;
use crate::features::semantic_tokens;
use crate::features::signature_help;
use crate::features::type_hierarchy::{self, TypeHierarchyUnavailable};
use crate::index::posting::OccurrencePosting;
use crate::text::DocumentKind;
use lsp_types::{
    CallHierarchyIncomingCall, CallHierarchyIncomingCallsParams, CallHierarchyItem,
    CallHierarchyOutgoingCall, CallHierarchyOutgoingCallsParams, CallHierarchyPrepareParams,
    CodeAction, CodeActionParams, CompletionItem, CompletionList, CompletionParams,
    DocumentDiagnosticParams, DocumentDiagnosticReport, DocumentDiagnosticReportResult,
    DocumentFormattingParams, DocumentHighlight, DocumentHighlightParams,
    DocumentRangeFormattingParams, DocumentSymbolParams, DocumentSymbolResponse, FoldingRange,
    FoldingRangeParams, FullDocumentDiagnosticReport, GotoDefinitionParams, GotoDefinitionResponse,
    Hover, HoverParams, InlayHint, InlayHintParams, LinkedEditingRangeParams, LinkedEditingRanges,
    PrepareRenameResponse, ReferenceParams, RelatedFullDocumentDiagnosticReport,
    RelatedUnchangedDocumentDiagnosticReport, RenameParams, SelectionRange, SelectionRangeParams,
    SemanticTokens, SemanticTokensParams, SemanticTokensRangeParams, SemanticTokensRangeResult,
    SemanticTokensResult, SignatureHelp, SignatureHelpParams, TypeHierarchyItem,
    TypeHierarchyPrepareParams, TypeHierarchySubtypesParams, TypeHierarchySupertypesParams,
    UnchangedDocumentDiagnosticReport, WorkspaceDiagnosticParams,
    WorkspaceDocumentDiagnosticReport, WorkspaceFullDocumentDiagnosticReport,
    WorkspaceUnchangedDocumentDiagnosticReport,
};

/// The route of one request: which pipeline the document's path names.
///
/// The four variants are [`DocumentKind`]'s four classes, and the mapping in
/// [`document_route`] is a `match` over that enum with no wildcard, so a new
/// document kind cannot silently inherit a route. The route carries the source
/// language where one applies, because a capability that runs the source
/// pipeline may need it; the JSON dialects stay distinct for the same reason
/// (a configuration answer states which dialect it parsed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// ArkTS/TS/JS source: the source pipeline.
    Source(crate::text::LanguageKind),
    /// `.json`: the configuration pipeline.
    Json,
    /// `.json5`: the configuration pipeline.
    Json5,
    /// A document no pipeline claims.
    Other,
}

/// The route of the document `uri` names.
///
/// The classification is [`config::document_kind`]'s — the one path-derived
/// predicate every config-aware site asks — and this function only lifts its
/// answer into [`Route`]. It reads no `languageId`: an unknown extension must
/// stay [`Route::Other`] rather than being pulled into the source pipeline by a
/// compatibility fallback.
pub fn document_route(uri: &str) -> Route {
    match config::document_kind(uri) {
        DocumentKind::Source(language) => Route::Source(language),
        DocumentKind::Json => Route::Json,
        DocumentKind::Json5 => Route::Json5,
        DocumentKind::Other => Route::Other,
    }
}

/// What a capability answers for a **closed** source document, i.e. one the
/// client has no editor buffer for.
///
/// This is a capability difference, not a document property, which is why it is
/// a parameter of the policy rather than a rule derived from the route: the
/// snapshot can project a closed source document from its published input for
/// every capability, but only the buffer carries the versioned text a pull
/// diagnostic report projects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClosedBuffer {
    /// Answer nothing at all: a closed source document publishes no diagnostics.
    AnswersNothing,
    /// Answer from the published input, exactly like an open buffer. The
    /// navigation capabilities take this arm.
    PublishedInput,
}

/// What one capability answers for one [`Route`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// The source pipeline answers, under this closed-buffer rule.
    Source(ClosedBuffer),
    /// The configuration pipeline answers.
    Configuration,
    /// The capability answers nothing at all.
    Nothing,
}

/// One capability's document-ownership policy: an answer for **each** route.
///
/// The four fields are named after the routes on purpose. A policy is written
/// out in full — there is no wildcard arm and no `Default` — so converting a
/// route into an answer is a four-case match a reader can check against the
/// protocol contract, and adding a route reddens every policy in this module
/// instead of quietly widening the source pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentPolicy {
    pub source: Answer,
    pub json: Answer,
    pub json5: Answer,
    pub other: Answer,
}

impl DocumentPolicy {
    /// The answer this capability owes `route`.
    pub const fn answer(&self, route: Route) -> Answer {
        match route {
            Route::Source(_) => self.source,
            Route::Json => self.json,
            Route::Json5 => self.json5,
            Route::Other => self.other,
        }
    }

    /// The policy of a capability that answers both configuration dialects and
    /// nothing for an unclaimed document, with `closed` deciding what a closed
    /// source document gets. Every snapshot-query capability of this crate has
    /// this shape; `textDocument/diagnostic` is its first consumer (,
    /// slice 1).
    pub const fn snapshot_capability(closed: ClosedBuffer) -> DocumentPolicy {
        DocumentPolicy {
            source: Answer::Source(closed),
            json: Answer::Configuration,
            json5: Answer::Configuration,
            other: Answer::Nothing,
        }
    }

    /// The policy of a capability that answers **source-language buffers**,
    /// under `closed`: a source document and an unclaimed extension, and
    /// nothing for the two configuration dialects.
    ///
    /// Code actions and document highlights take this arm. The unclaimed
    /// route must reach the owner: `AnalysisHost::open` declares an ArkTS
    /// language for an extension the extension table does not know, so an open
    /// `.jsonc` (or other unclaimed) buffer is a source buffer the owner answers
    /// from. Only `.json`/`.json5` are owned by the configuration pipeline and
    /// have no source module for these capabilities.
    pub const fn source_language(closed: ClosedBuffer) -> DocumentPolicy {
        DocumentPolicy {
            source: Answer::Source(closed),
            json: Answer::Nothing,
            json5: Answer::Nothing,
            other: Answer::Source(closed),
        }
    }
}

/// `textDocument/diagnostic`'s policy.
///
/// * a **source** document is answered by the source pipeline, but only while
///   the client has it open — a closed source document publishes no
///   diagnostics, the long-standing policy this entry has always had;
/// * a `.json`/`.json5` document is answered by the configuration pipeline in
///   both buffer states (a configuration pull reads the overlay or the
///   published input, and its `resultId` folds which one);
/// * an unclaimed document is answered with nothing, never with ArkTS syntax
///   findings on a file no pipeline owns.
pub const PULL_DIAGNOSTICS: DocumentPolicy =
    DocumentPolicy::snapshot_capability(ClosedBuffer::AnswersNothing);

/// `textDocument/definition`'s policy.
///
/// * a **source** document answers from the published input in both buffer
///   states: the navigation core reads the published file table and fails
///   closed on a declaration it never published, so a closed project file that
///   *is* published still names its declaration — a closed buffer is not a
///   reason to withdraw a position-local answer;
/// * a `.json`/`.json5` document is answered by the configuration pipeline,
///   whose `$type:name` reference resolves through the merged resource
///   visibility;
/// * an unclaimed document has no definition.
pub const DEFINITION: DocumentPolicy =
    DocumentPolicy::snapshot_capability(ClosedBuffer::PublishedInput);

/// `textDocument/declaration`, `typeDefinition` and `implementation`'s policy
/// all three are source-language capabilities over the published
/// input, exactly like [`DEFINITION`]'s source half. A configuration document
/// has no ArkTS declaration/type/heritage meaning, and an unclaimed document
/// keeps the source buffer's answer only while it is open.
pub const SEMANTIC_NAVIGATION: DocumentPolicy =
    DocumentPolicy::source_language(ClosedBuffer::PublishedInput);

/// `textDocument/prepareTypeHierarchy`, `typeHierarchy/supertypes` and
/// `typeHierarchy/subtypes`'s policy: source-language
/// capabilities over the published input, exactly like
/// [`SEMANTIC_NAVIGATION`]. A configuration document has no ArkTS nominal
/// heritage, and an unclaimed document keeps the source answer only while the
/// client has it open.
pub const TYPE_HIERARCHY: DocumentPolicy =
    DocumentPolicy::source_language(ClosedBuffer::PublishedInput);

/// `textDocument/hover`'s policy: the same four answers
/// as [`DEFINITION`]. A closed source document still has a published input the
/// hover owner renders from; a configuration document is the configuration
/// pipeline's answer, including the shared `$type:name` rendering; an unclaimed
/// document has no hover.
pub const HOVER: DocumentPolicy = DocumentPolicy::snapshot_capability(ClosedBuffer::PublishedInput);

/// `textDocument/completion`'s policy: the same four
/// answers as [`DEFINITION`]. The completion owner answers from the published
/// file table (its own completeness verdict already says whether that table was
/// whole), the configuration owner answers `.json`/`.json5` from the overlay or
/// the published input, and an unclaimed document gets the empty complete list
/// — never the ArkTS candidates.
pub const COMPLETION: DocumentPolicy =
    DocumentPolicy::snapshot_capability(ClosedBuffer::PublishedInput);

/// `textDocument/semanticTokens/full`'s policy.
///
/// * a **source** document is answered by the semantic-token classifier from
///   the published input in both buffer states — the classifier reads the
///   frozen CST/binder/namespace surfaces and needs no editor buffer, so a
///   closed project file still projects the same tokens (and `resultId`) it
///   projected while open;
/// * a `.json`/`.json5` document and any unclaimed document get the protocol's
///   **explicit empty** token set (`data` empty, no `resultId`) rather than
///   ArkTS tokens derived from text the classifier does not own. The protocol
///   `null` result stays reserved for a *source* document the snapshot holds no
///   input for.
pub const SEMANTIC_TOKENS: DocumentPolicy =
    DocumentPolicy::snapshot_capability(ClosedBuffer::PublishedInput);

/// `textDocument/codeAction`'s policy.
///
/// The automatic-import quickfix reads the open buffer's source parse, binder
/// and import catalog. A **source-language** buffer is answered — including an
/// unclaimed extension such as `.jsonc`, which the host declares ArkTS on open,
/// so the owner really does produce quickfixes there. `.json`/`.json5` are the
/// configuration pipeline's, and a closed buffer has no caret; both are the
/// capability's **empty** answer.
pub const CODE_ACTIONS: DocumentPolicy =
    DocumentPolicy::source_language(ClosedBuffer::AnswersNothing);

/// `textDocument/documentHighlight`'s policy: the same
/// source-language, open-buffer rule as [`CODE_ACTIONS`]. The highlight owner
/// needs the open document's source parse and line index, so a closed buffer or
/// a configuration document answers with no highlight.
pub const DOCUMENT_HIGHLIGHTS: DocumentPolicy =
    DocumentPolicy::source_language(ClosedBuffer::AnswersNothing);

/// `textDocument/documentSymbol`'s policy.
///
/// The outline is the one document-local capability whose owner still parses a
/// **non-source** buffer: a configuration or unclaimed document has no source
/// parse config, so the owner falls back to a direct parse and keeps its
/// historical outline (pinned by `tests/features/outline_cache.rs`). Every
/// route therefore answers from the same source parser, and only an open buffer
/// is required.
pub const DOCUMENT_OUTLINE: DocumentPolicy = DocumentPolicy {
    source: Answer::Source(ClosedBuffer::AnswersNothing),
    json: Answer::Source(ClosedBuffer::AnswersNothing),
    json5: Answer::Source(ClosedBuffer::AnswersNothing),
    other: Answer::Source(ClosedBuffer::AnswersNothing),
};

/// `textDocument/foldingRange`'s policy.
///
/// Folding shares the outline's shape: the owner answers every open buffer,
/// including a configuration or unclaimed one through its historical direct
/// parse fallback, so every route is the source parser's and only an open
/// buffer is required.
pub const DOCUMENT_FOLDING: DocumentPolicy = DocumentPolicy {
    source: Answer::Source(ClosedBuffer::AnswersNothing),
    json: Answer::Source(ClosedBuffer::AnswersNothing),
    json5: Answer::Source(ClosedBuffer::AnswersNothing),
    other: Answer::Source(ClosedBuffer::AnswersNothing),
};

/// `textDocument/selectionRange`'s policy.
///
/// Selection expansion is the ArkTS CST's, so only a **source-language** buffer
/// answers: an ETS/TS/JS document and an open unclaimed extension (which the
/// host declares ArkTS on open), while `.json`/`.json5` belong to the
/// configuration pipeline and have no selection model of their own. The owner
/// reads the document's frozen parse, and the caret it expands only exists in
/// an editor buffer, so a closed source document answers `null`.
pub const SELECTION_RANGES: DocumentPolicy =
    DocumentPolicy::source_language(ClosedBuffer::AnswersNothing);

/// `textDocument/linkedEditingRange`'s policy: the same source-language,
/// open-buffer rule as [`SELECTION_RANGES`] — linked editing is a caret
/// capability over the same CST parse.
pub const LINKED_EDITING_RANGES: DocumentPolicy =
    DocumentPolicy::source_language(ClosedBuffer::AnswersNothing);

/// `textDocument/documentLink`'s policy.
///
/// The link readers are the two navigation-shaped pipelines: a source document
/// answers from the published input in both buffer states (the clause spans and
/// the resource references are snapshot facts, not editor-buffer state), a
/// `.json`/`.json5` document is answered by the configuration pipeline (path
/// fields and `$type:name` references), and an unclaimed document has no link
/// surface. There is no `documentLink/resolve`: every link is returned
/// complete.
pub const DOCUMENT_LINKS: DocumentPolicy =
    DocumentPolicy::snapshot_capability(ClosedBuffer::PublishedInput);

/// `textDocument/formatting` and `textDocument/rangeFormatting`'s policy
///
/// The formatter owner is the one that selects a backend by document kind:
/// source goes to the ArkTS formatter, `.json`/`.json5` to the configuration
/// formatter, and an unclaimed document (`.jsonc` included) answers no edits.
/// This policy states the same four routes once; the assembly calls the owner
/// for source and configuration buffers and answers nothing for the rest.
pub const FORMATTING: DocumentPolicy =
    DocumentPolicy::snapshot_capability(ClosedBuffer::AnswersNothing);

/// `textDocument/references`' policy.
///
/// References are a source-language capability: the occurrence scan reads the
/// source parse, binder and module graph, so a configuration document (no source
/// parse) and a closed unclaimed buffer answer no locations. An **open**
/// unclaimed extension is a source buffer — `AnalysisHost::open` declares ArkTS
/// for a path the extension table cannot type — so the `Other` route reaches the
/// owner exactly as it does today. A published source document answers in both
/// buffer states because the scan reads the frozen file table, not the editor
/// buffer (`ClosedBuffer::PublishedInput`).
pub const REFERENCES: DocumentPolicy =
    DocumentPolicy::source_language(ClosedBuffer::PublishedInput);

/// `textDocument/prepareRename` and `textDocument/rename`'s policy (,
/// slice 6).
///
/// Both entries are the source-language capability's two halves and share this
/// one policy. The rename owner's **request-level** refusals (an invalid new
/// name, a reserved word under the caret) are answered before any document
/// lookup and are therefore document-kind independent: they stay the owner's on
/// every route. This policy decides only whether a *successful* edit may leave
/// the owner, so a configuration or unclaimed buffer cannot carry an ArkTS edit
/// it has no source parse for.
pub const RENAME: DocumentPolicy = DocumentPolicy::source_language(ClosedBuffer::PublishedInput);

/// `textDocument/signatureHelp`'s policy.
///
/// Signature help scans the open document's source token stream and consults the
/// source parse for the callee's declaration, so only source-language buffers
/// answer. The `Other` route keeps its historical answer for an open unclaimed
/// buffer (the host declares ArkTS on open); a configuration document has no
/// source parse and answers `null`.
pub const SIGNATURE_HELP: DocumentPolicy =
    DocumentPolicy::source_language(ClosedBuffer::PublishedInput);

/// `textDocument/inlayHint` and `inlayHint/resolve`'s policy.
///
/// The hints are the shared inference answer's: a local binding's inferred type
/// and a call's declared parameter names are snapshot facts about the source
/// text, so a published source document answers in both buffer states, exactly
/// like signature help. A `.json`/`.json5` document belongs to the configuration
/// pipeline, which has no ArkTS binding or call to hint, and an unclaimed
/// document that is not open answers nothing.
pub const INLAY_HINTS: DocumentPolicy =
    DocumentPolicy::source_language(ClosedBuffer::PublishedInput);

/// Whether `policy`'s source answer owes a report for `uri` in its current
/// buffer state: the **one** reading of [`ClosedBuffer`] shared by every
/// capability in this module.
fn source_buffer_is_answerable(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    closed: ClosedBuffer,
) -> bool {
    match closed {
        ClosedBuffer::AnswersNothing => snapshot.is_open(uri),
        ClosedBuffer::PublishedInput => true,
    }
}

/// The protocol answer to one `textDocument/diagnostic` pull.
///
/// The dispatcher's compute is exactly this call: [`PULL_DIAGNOSTICS`] decides
/// the route's answer, and [`document_report`] assembles the report. The
/// session's check profile is a fixed input of the session, so it
/// is threaded through unchanged — a detached session answers the syntax-only
/// profile, and the result ids it derives fold the profile in.
pub fn pull_document_diagnostics(
    snapshot: &AnalysisSnapshot,
    params: &DocumentDiagnosticParams,
    profile: CheckProfile,
) -> DocumentDiagnosticReportResult {
    DocumentDiagnosticReportResult::Report(document_report(
        snapshot,
        params.text_document.uri.as_str(),
        params.previous_result_id.as_deref(),
        profile,
        PULL_DIAGNOSTICS,
    ))
}

/// The document report `policy` owes `uri`, given the client's previous id.
///
/// Split out from [`pull_document_diagnostics`] so a test can substitute a
/// policy and observe the answer change without a session, a dispatcher run, or
/// a hand-written copy of any of these rules: the policy is the only input that
/// differs.
pub fn document_report(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    previous_result_id: Option<&str>,
    profile: CheckProfile,
    policy: DocumentPolicy,
) -> DocumentDiagnosticReport {
    match policy.answer(document_route(uri)) {
        Answer::Configuration => configuration_report(snapshot, uri, previous_result_id),
        Answer::Source(closed) => {
            if source_buffer_is_answerable(snapshot, uri, closed) {
                source_report(snapshot, uri, previous_result_id, profile)
            } else {
                full_document_report(None, Vec::new())
            }
        }
        Answer::Nothing => full_document_report(None, Vec::new()),
    }
}

/// The configuration pipeline's report for one document.
///
/// The identity policy is the configuration namespace's own: an answer this
/// snapshot cannot produce (`None`) is an empty full report with no id — there
/// is nothing for the client to keep caching — and a produced answer is
/// `Unchanged` only for exactly its own `resultId`. The configuration ids do
/// not participate in the shared source/workspace namespace, so no
/// cross-namespace id is accepted here.
fn configuration_report(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    previous_result_id: Option<&str>,
) -> DocumentDiagnosticReport {
    match config::config_pull_diagnostics(snapshot, uri) {
        None => full_document_report(None, Vec::new()),
        Some(ConfigDiagnostics { result_id, items }) => {
            if previous_result_id == Some(result_id.as_str()) {
                unchanged_document_report(result_id)
            } else {
                full_document_report(Some(result_id), items)
            }
        }
    }
}

/// The source pipeline's report for one document.
///
/// The source half is one constructor ([`diagnostics::target_report`], issue
/// the same report — ArkTS diagnostics merged with the file's resource
/// diagnostics, in the owner's order — serves this entry and
/// `workspace/diagnostic`, so alternating the two caches one report per file.
///
/// A target this snapshot cannot answer for is not an empty report: with no
/// previous id it is an empty full report (nothing was ever published), and
/// with one it stays `Unchanged` on the id the client holds — the pipeline did
/// not produce a second statement, so it does not invalidate the first.
fn source_report(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    previous_result_id: Option<&str>,
    profile: CheckProfile,
) -> DocumentDiagnosticReport {
    match diagnostics::target_report(snapshot, uri, profile) {
        None => match previous_result_id {
            Some(previous) => unchanged_document_report(previous.to_owned()),
            None => full_document_report(None, Vec::new()),
        },
        Some(report) => {
            if document_previous_names_this_report(previous_result_id, &report.document_id) {
                unchanged_document_report(report.document_id)
            } else {
                full_document_report(Some(report.document_id), report.items)
            }
        }
    }
}

/// Whether the client's previous id names exactly the report this entry would
/// send.
///
/// The document namespace answers `Unchanged` for its own id, and — because
/// both entries build the file through the same constructor — also
/// for the **whole-project** workspace id, whose report for this file is the
/// same items under the same identity. Both are derived from the current
/// `document_id`, which folds in the resource half's content identity, so a
/// workspace id from before a resource-declaration change is not accepted
/// either. A *partial* workspace id (`-wp`) is deliberately not accepted: it
/// named a report the project table could not cover, so it is not the statement
/// this entry publishes. The contract is pinned by
/// `tests/checker/targets.rs`'s
/// `the_two_diagnostic_entries_share_one_report_identity_per_file`.
fn document_previous_names_this_report(previous: Option<&str>, document_id: &str) -> bool {
    previous.is_some_and(|previous| {
        previous == document_id || previous == diagnostics::workspace_result_id(document_id, true)
    })
}

/// The protocol's full document report for one document.
fn full_document_report(
    result_id: Option<String>,
    items: Vec<lsp_types::Diagnostic>,
) -> DocumentDiagnosticReport {
    DocumentDiagnosticReport::Full(RelatedFullDocumentDiagnosticReport {
        related_documents: None,
        full_document_diagnostic_report: FullDocumentDiagnosticReport { result_id, items },
    })
}

/// The protocol's `Unchanged` document report for a result id the client
/// already holds.
fn unchanged_document_report(result_id: String) -> DocumentDiagnosticReport {
    DocumentDiagnosticReport::Unchanged(RelatedUnchangedDocumentDiagnosticReport {
        related_documents: None,
        unchanged_document_diagnostic_report: UnchangedDocumentDiagnosticReport { result_id },
    })
}

/// The protocol answer to one `textDocument/definition` request.
///
/// The source half has two owners. The navigation core answers a symbol first;
/// the resource owner is the fallback only when that symbol answer is empty.
/// This keeps a resolved callee such as `$r` on its SDK declaration while a
/// static resource argument, which has no symbol identity, still reaches every
/// visible resource variant. Every non-empty answer uses the array shape, the
/// form the reference server uses for declaration targets, so a one-location
/// and a merged declaration answer have the same protocol identity.
pub fn document_definition(
    snapshot: &AnalysisSnapshot,
    params: &GotoDefinitionParams,
) -> Option<GotoDefinitionResponse> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    let position = params.text_document_position_params.position;
    let locations = match DEFINITION.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            let symbol_locations = definition::definitions(snapshot, uri, position);
            if symbol_locations.is_empty() {
                resource::resource_definitions(snapshot, uri, position)
            } else {
                symbol_locations
            }
        }
        Answer::Configuration => config::config_definitions(snapshot, uri, position),
        Answer::Source(_) | Answer::Nothing => Vec::new(),
    };
    (!locations.is_empty()).then_some(GotoDefinitionResponse::Array(locations))
}

/// The protocol answer to one `textDocument/declaration` request.
pub fn document_declaration(
    snapshot: &AnalysisSnapshot,
    params: &GotoDefinitionParams,
) -> Option<GotoDefinitionResponse> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    match SEMANTIC_NAVIGATION.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            navigation_targets::document_declaration(snapshot, params)
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => None,
    }
}

/// The protocol answer to one `textDocument/typeDefinition` request.
pub fn document_type_definition(
    snapshot: &AnalysisSnapshot,
    params: &GotoDefinitionParams,
) -> Option<GotoDefinitionResponse> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    match SEMANTIC_NAVIGATION.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            navigation_targets::document_type_definition(snapshot, params)
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => None,
    }
}

/// The protocol answer to one `textDocument/implementation` request.
pub fn document_implementation(
    snapshot: &AnalysisSnapshot,
    params: &GotoDefinitionParams,
) -> Result<Option<GotoDefinitionResponse>, navigation_targets::NavigationUnavailable> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    match SEMANTIC_NAVIGATION.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            navigation_targets::document_implementation(snapshot, params)
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => Ok(None),
    }
}

/// The protocol answer to one `textDocument/prepareCallHierarchy` request.
pub fn document_prepare_call_hierarchy(
    snapshot: &AnalysisSnapshot,
    params: &CallHierarchyPrepareParams,
) -> Option<Vec<CallHierarchyItem>> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    match SEMANTIC_NAVIGATION.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            call_hierarchy::prepare_call_hierarchy(snapshot, params)
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => None,
    }
}

/// The protocol answer to one `callHierarchy/incomingCalls` request.
pub fn document_incoming_calls(
    snapshot: &AnalysisSnapshot,
    params: &CallHierarchyIncomingCallsParams,
) -> Result<Option<Vec<CallHierarchyIncomingCall>>, CallableUnavailable> {
    let uri = params.item.uri.as_str();
    match SEMANTIC_NAVIGATION.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            call_hierarchy::incoming_calls(snapshot, params)
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => Ok(Some(Vec::new())),
    }
}

/// The protocol answer to one `callHierarchy/outgoingCalls` request.
pub fn document_outgoing_calls(
    snapshot: &AnalysisSnapshot,
    params: &CallHierarchyOutgoingCallsParams,
) -> Result<Option<Vec<CallHierarchyOutgoingCall>>, CallableUnavailable> {
    let uri = params.item.uri.as_str();
    match SEMANTIC_NAVIGATION.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            call_hierarchy::outgoing_calls(snapshot, params)
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => Ok(Some(Vec::new())),
    }
}

/// The protocol answer to one `textDocument/prepareTypeHierarchy` request
pub fn document_prepare_type_hierarchy(
    snapshot: &AnalysisSnapshot,
    params: &TypeHierarchyPrepareParams,
) -> Option<Vec<TypeHierarchyItem>> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    match TYPE_HIERARCHY.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            type_hierarchy::prepare_type_hierarchy(snapshot, params)
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => None,
    }
}

/// The protocol answer to one `typeHierarchy/supertypes` request.
pub fn document_type_hierarchy_supertypes(
    snapshot: &AnalysisSnapshot,
    params: &TypeHierarchySupertypesParams,
) -> Result<Option<Vec<TypeHierarchyItem>>, TypeHierarchyUnavailable> {
    let uri = params.item.uri.as_str();
    match TYPE_HIERARCHY.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            type_hierarchy::type_hierarchy_supertypes(snapshot, params)
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => Ok(None),
    }
}

/// The protocol answer to one `typeHierarchy/subtypes` request.
pub fn document_type_hierarchy_subtypes(
    snapshot: &AnalysisSnapshot,
    params: &TypeHierarchySubtypesParams,
) -> Result<Option<Vec<TypeHierarchyItem>>, TypeHierarchyUnavailable> {
    let uri = params.item.uri.as_str();
    match TYPE_HIERARCHY.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            type_hierarchy::type_hierarchy_subtypes(snapshot, params)
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => Ok(None),
    }
}

/// The protocol answer to one `textDocument/hover` request.
///
/// The two source owners are a **fallback**, not a merge: the symbol hover is
/// the answer, and the resource hover is asked only when the navigation core
/// has none. That ordering is the pre-slice behavior and is load-bearing — one
/// caret is either a source symbol or a resource reference, and the first
/// owner that can speak for it wins. Both owners stamp the negotiated markup
/// kind: a `PlainText` client receives the resource facts without Markdown
/// syntax or embedded image previews.
pub fn document_hover(
    snapshot: &AnalysisSnapshot,
    params: &HoverParams,
    markup: lsp_types::MarkupKind,
) -> Option<Hover> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    let position = params.text_document_position_params.position;
    match HOVER.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            hover::hover_as(snapshot, uri, position, markup.clone())
                .or_else(|| resource::resource_hover_as(snapshot, uri, position, markup))
        }
        // The configuration pipeline renders its own Markdown, but its
        // resource-value answer shares the resource renderer and therefore
        // honors the negotiated kind; the source and ETS resource hovers do
        // the same.
        Answer::Configuration => config::config_hover_as(snapshot, uri, position, markup),
        Answer::Source(_) | Answer::Nothing => None,
    }
}

/// The protocol answer to one `textDocument/completion` request.
///
/// The source answer is **one** outcome from
/// [`completion::completion_outcome`] — the completion owner already merges
/// scope symbols, member surfaces, import/named-clause candidates and module
/// paths into that single `(items, complete)` pair. This entry adds the
/// `$r(...)`/`$rawfile(...)` resource candidates, which the completion owner
/// does not answer, and folds their honesty into the protocol flag through
/// [`merge_completion`]. The configuration pipeline answers its own
/// `CompletionList` (its `isIncomplete` is the evaluator's real verdict), and a
/// document no pipeline claims gets the empty complete list.
pub fn document_completion(
    snapshot: &AnalysisSnapshot,
    params: &CompletionParams,
) -> CompletionList {
    let uri = params.text_document_position.text_document.uri.as_str();
    let position = params.text_document_position.position;
    match COMPLETION.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            merge_completion(
                completion::completion_outcome(snapshot, uri, position),
                resource::resource_completion(snapshot, uri, position),
            )
        }
        Answer::Configuration => {
            config::config_completion(snapshot, uri, position).unwrap_or_else(empty_completion)
        }
        Answer::Source(_) | Answer::Nothing => empty_completion(),
    }
}

/// The source and resource completion halves as one protocol list.
///
/// The resource items are **appended** (their labels are dot-segments, so they
/// cannot collide with a source symbol), and either half reporting incomplete
/// makes the list incomplete: a surface that reports complete never overrides
/// one that did not. A resource half that is absent contributes nothing and
/// does not change the source verdict.
fn merge_completion(source: CompletionOutcome, resource: Option<CompletionList>) -> CompletionList {
    let mut list = CompletionList {
        is_incomplete: !source.complete,
        items: source.items,
    };
    if let Some(resource) = resource {
        list.is_incomplete |= resource.is_incomplete;
        list.items.extend(resource.items);
    }
    list
}

/// The empty `CompletionList` an unclaimed (or capability-refused) document
/// gets: no items, and complete because nothing was dropped.
fn empty_completion() -> CompletionList {
    CompletionList {
        is_incomplete: false,
        items: Vec::new(),
    }
}

/// The protocol answer to one `textDocument/semanticTokens/full` request.
///
/// The classifier itself is [`semantic_tokens::semantic_tokens`]: it owns the
/// legend, the classification, the token order and the answer-derived
/// `resultId`/delta encoding. This entry owns only the **document ownership
/// policy** around it ([`SEMANTIC_TOKENS`]): a source document is classified,
/// a configuration or unclaimed document is answered with the protocol's
/// explicit empty set, and a source document with no published input stays
/// `None` (the protocol `null`).
pub fn document_semantic_tokens(
    snapshot: &AnalysisSnapshot,
    params: &SemanticTokensParams,
) -> Option<SemanticTokensResult> {
    let uri = params.text_document.uri.as_str();
    match SEMANTIC_TOKENS.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            semantic_tokens::semantic_tokens(snapshot, uri)
        }
        Answer::Configuration | Answer::Nothing => Some(empty_semantic_tokens()),
        // Impossible under [`SEMANTIC_TOKENS`], which answers every source
        // buffer state from the published input; spelled out so a future
        // policy change fails closed instead of colouring a closed buffer.
        Answer::Source(_) => None,
    }
}

/// The protocol answer to one `textDocument/semanticTokens/range` request.
///
/// This entry owns the same **document ownership policy** as
/// [`document_semantic_tokens`] ([`SEMANTIC_TOKENS`]): a source document is
/// classified over exactly the requested span, a configuration or unclaimed
/// document is answered with the protocol's explicit empty set, and a source
/// document with no published input stays `None`. The range mapping and the
/// intersecting-token rule stay in [`semantic_tokens::semantic_tokens_range`].
pub fn document_semantic_tokens_range(
    snapshot: &AnalysisSnapshot,
    params: &SemanticTokensRangeParams,
) -> Option<SemanticTokensRangeResult> {
    let uri = params.text_document.uri.as_str();
    match SEMANTIC_TOKENS.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            semantic_tokens::semantic_tokens_range(snapshot, uri, params.range)
        }
        Answer::Configuration | Answer::Nothing => Some(empty_semantic_tokens_range()),
        // Impossible under [`SEMANTIC_TOKENS`]; spelled out for the same reason
        // as the full request's arm above.
        Answer::Source(_) => None,
    }
}

/// The protocol's explicit empty range token set: no tokens and no identity.
fn empty_semantic_tokens_range() -> SemanticTokensRangeResult {
    SemanticTokensRangeResult::Tokens(SemanticTokens {
        result_id: None,
        data: Vec::new(),
    })
}

/// The protocol's explicit empty token set: no tokens and no identity.
fn empty_semantic_tokens() -> SemanticTokensResult {
    SemanticTokensResult::Tokens(SemanticTokens {
        result_id: None,
        data: Vec::new(),
    })
}

/// The protocol answer to one `textDocument/codeAction` request.
///
/// The route decision is [`CODE_ACTIONS`] over [`document_route`]; the owner
/// ([`code_action::code_actions`]) still selects and plans the import
/// quickfixes. The generation gate stays in the dispatcher: it reads the
/// session's load state, not the document's route.
pub fn document_code_actions(
    snapshot: &AnalysisSnapshot,
    params: &CodeActionParams,
) -> Vec<CodeAction> {
    let uri = params.text_document.uri.as_str();
    match CODE_ACTIONS.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            let mut actions = code_action::exception_code_actions(snapshot, params);
            actions.extend(code_action::unused_member_code_actions(snapshot, params));
            actions.extend(code_action::code_actions(
                snapshot,
                uri,
                params.range,
                params.context.only.as_deref(),
            ));
            actions
        }
        // The owner's own answer for these routes is the same empty list; the
        // policy states it without asking the owner to re-parse.
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => Vec::new(),
    }
}

/// The protocol answer to one `textDocument/documentHighlight` request.
pub fn document_highlights(
    snapshot: &AnalysisSnapshot,
    params: &DocumentHighlightParams,
) -> Vec<DocumentHighlight> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    match DOCUMENT_HIGHLIGHTS.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            highlight::document_highlight(
                snapshot,
                uri,
                params.text_document_position_params.position,
            )
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => Vec::new(),
    }
}

/// The protocol answer to one `textDocument/documentSymbol` request.
///
/// [`DOCUMENT_OUTLINE`] answers every route from the open buffer, so this entry
/// only enforces the open-buffer requirement and the protocol's `Nested`
/// shape; the outline itself stays in [`document_symbol::document_symbols`].
pub fn document_outline(
    snapshot: &AnalysisSnapshot,
    params: &DocumentSymbolParams,
) -> Option<DocumentSymbolResponse> {
    let uri = params.text_document.uri.as_str();
    match DOCUMENT_OUTLINE.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            document_symbol::document_symbols(snapshot, uri).map(DocumentSymbolResponse::Nested)
        }
        // Unreachable under [`DOCUMENT_OUTLINE`]; kept exhaustive so a future
        // policy that withholds a route fails closed.
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => None,
    }
}

/// The protocol answer to one `textDocument/foldingRange` request.
///
/// [`DOCUMENT_FOLDING`] answers every open buffer; the fold spans stay in
/// [`folding::folding_ranges`].
pub fn document_folding_ranges(
    snapshot: &AnalysisSnapshot,
    params: &FoldingRangeParams,
) -> Vec<FoldingRange> {
    let uri = params.text_document.uri.as_str();
    match DOCUMENT_FOLDING.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            folding::folding_ranges(snapshot, uri)
        }
        // Unreachable under [`DOCUMENT_FOLDING`]; kept exhaustive so a future
        // policy that withholds a route fails closed.
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => Vec::new(),
    }
}

/// The protocol answer to one `textDocument/selectionRange` request.
///
/// The route decision is [`SELECTION_RANGES`] over [`document_route`]; the
/// chains themselves stay in [`selection::selection_ranges`], one per requested
/// position and in the request's own order.
pub fn document_selection_ranges(
    snapshot: &AnalysisSnapshot,
    params: &SelectionRangeParams,
) -> Option<Vec<SelectionRange>> {
    let uri = params.text_document.uri.as_str();
    match SELECTION_RANGES.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            selection::selection_ranges(snapshot, uri, &params.positions)
        }
        // Unreachable under [`SELECTION_RANGES`]; kept exhaustive so a future
        // policy that withholds a route fails closed.
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => None,
    }
}

/// The protocol answer to one `textDocument/linkedEditingRange` request.
///
/// Same policy and assembly split as [`document_selection_ranges`]; the pair
/// resolution stays in [`selection::linked_editing_ranges`].
pub fn document_linked_editing_ranges(
    snapshot: &AnalysisSnapshot,
    params: &LinkedEditingRangeParams,
) -> Option<LinkedEditingRanges> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    match LINKED_EDITING_RANGES.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            selection::linked_editing_ranges(
                snapshot,
                uri,
                params.text_document_position_params.position,
            )
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => None,
    }
}

/// The protocol answer to one `textDocument/documentLink` request.
///
/// The route decision is [`DOCUMENT_LINKS`] over [`document_route`]. The source
/// reader ([`document_link::source_links`]) consumes the module graph's
/// selected specifiers and the resolved `$r`/`$rawfile`/`sys.*` references; the
/// configuration reader ([`config::config_links`]) consumes the frozen path
/// index and the resource visibility. Both return complete links — nothing here
/// defers a target to `documentLink/resolve`. An unclaimed document and a source
/// document with no published input answer the empty list.
pub fn document_links(
    snapshot: &AnalysisSnapshot,
    params: &lsp_types::DocumentLinkParams,
) -> Vec<lsp_types::DocumentLink> {
    let uri = params.text_document.uri.as_str();
    match DOCUMENT_LINKS.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            document_link::source_links(snapshot, uri)
        }
        Answer::Configuration => config::config_links(snapshot, uri),
        // Unreachable for the source arm under [`DOCUMENT_LINKS`]; exhaustive so
        // a future policy that withholds a route fails closed.
        Answer::Source(_) | Answer::Nothing => Vec::new(),
    }
}

/// The protocol answer to one `textDocument/formatting` request.
///
/// The route decision is [`FORMATTING`] over [`document_route`]; the owner
/// ([`format::format_document`]) still maps the options, picks the backend and
/// validates its candidate. The bounded notice is returned rather than logged:
/// `window/logMessage` is the session's channel, and the dispatcher keeps
/// emitting it.
pub fn document_formatting(
    snapshot: &AnalysisSnapshot,
    params: &DocumentFormattingParams,
) -> FormatOutcome {
    let uri = params.text_document.uri.as_str();
    match FORMATTING.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            format::format_document(snapshot, params)
        }
        Answer::Configuration => format::format_document(snapshot, params),
        Answer::Source(_) | Answer::Nothing => FormatOutcome::default(),
    }
}

/// The protocol answer to one `textDocument/rangeFormatting` request.
///
/// Same policy and assembly split as [`document_formatting`]; the range
/// validation and per-unit edits stay in [`format::format_range`].
pub fn document_range_formatting(
    snapshot: &AnalysisSnapshot,
    params: &DocumentRangeFormattingParams,
) -> FormatOutcome {
    let uri = params.text_document.uri.as_str();
    match FORMATTING.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            format::format_range(snapshot, params)
        }
        Answer::Configuration => format::format_range(snapshot, params),
        Answer::Source(_) | Answer::Nothing => FormatOutcome::default(),
    }
}

/// The protocol answer to one `textDocument/references` request.
///
/// The route decision is [`REFERENCES`]; the occurrence scan and its
/// deterministic order stay in [`crate::features::references`]. The session's
/// occurrence posting is threaded through unchanged: it can only narrow which
/// files the scan loads, never which tokens are occurrences.
pub fn document_references(
    snapshot: &AnalysisSnapshot,
    params: &ReferenceParams,
    posting: Option<&OccurrencePosting>,
) -> Vec<lsp_types::Location> {
    let uri = params.text_document_position.text_document.uri.as_str();
    let position = params.text_document_position.position;
    let mut locations = match REFERENCES.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            references::references_with_posting(
                snapshot,
                posting,
                uri,
                position,
                params.context.include_declaration,
            )
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => Vec::new(),
    };
    // An app-resource caret — an ETS `$r('app.kind.name')` argument, a config
    // `$type:name` value, or an element declaration's own `name` — is not an
    // ArkTS symbol, so the navigation core answers nothing for it and the
    // resource half enumerates its occurrences. Its occurrences
    // may live in configuration documents too, so the resource half answers on
    // both routes; a caret it does not own contributes nothing.
    if let Some(resource) =
        resource::resource_references(snapshot, uri, position, params.context.include_declaration)
    {
        locations.extend(resource);
    }
    locations
}

/// The protocol answer to one `textDocument/prepareRename` request.
///
/// [`RENAME`] is the shared policy of the two rename halves; the range,
/// placeholder and every refusal stay in [`crate::features::rename`].
pub fn document_prepare_rename(
    snapshot: &AnalysisSnapshot,
    params: &lsp_types::TextDocumentPositionParams,
) -> Option<PrepareRenameResponse> {
    let uri = params.text_document.uri.as_str();
    // An app-resource caret is not an ArkTS symbol, so the resource half answers
    // first — on either route, because an element declaration's
    // name and a `$type:name` value live in configuration documents too. A caret
    // it does not own falls through to the navigation core; both answer `null`
    // exactly where a rename would refuse.
    if let Some(answer) = resource::resource_prepare_rename(snapshot, uri, params.position) {
        return Some(answer);
    }
    match RENAME.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            rename::prepare_rename(snapshot, uri, params.position)
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => None,
    }
}

/// The protocol answer to one `textDocument/rename` request.
///
/// The owner's request-level validation runs first and is **not** routed: an
/// invalid new name or a reserved word under the caret is the same
/// `InvalidRename` on every document kind, so a configuration document keeps
/// answering that error exactly as before. [`RENAME`] then decides whether a
/// *successful* edit may leave the owner; a route it refuses carries no ArkTS
/// edit, even if a future policy change made the owner answer one.
pub fn document_rename(
    snapshot: &AnalysisSnapshot,
    params: &RenameParams,
    posting: Option<&OccurrencePosting>,
) -> Result<Option<lsp_types::WorkspaceEdit>, RenameError> {
    let uri = params.text_document_position.text_document.uri.as_str();
    let position = params.text_document_position.position;
    // An app-resource identity is not an ArkTS symbol, so the resource half
    // answers first: a complete edit or an explicit refusal wins,
    // and only a caret the resource half does not own (`Ok(None)`) falls through
    // to the navigation core. A refusal is never a partial edit.
    match resource::resource_rename(snapshot, uri, position, &params.new_name) {
        Ok(Some(edit)) => return Ok(Some(edit)),
        Err(error) => return Err(error),
        Ok(None) => {}
    }
    let answer = rename::rename_with_posting(snapshot, posting, uri, position, &params.new_name);
    let answerable = match RENAME.answer(document_route(uri)) {
        Answer::Source(closed) => source_buffer_is_answerable(snapshot, uri, closed),
        Answer::Configuration | Answer::Nothing => false,
    };
    match answer {
        Ok(_) if !answerable => Ok(None),
        other => other,
    }
}

/// The protocol answer to one `textDocument/signatureHelp` request.
///
/// The route decision is [`SIGNATURE_HELP`]; the call-site scan, inference and
/// overload rendering stay in [`crate::features::signature_help`].
pub fn document_signature_help(
    snapshot: &AnalysisSnapshot,
    params: &SignatureHelpParams,
) -> Option<SignatureHelp> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .as_str();
    match SIGNATURE_HELP.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            signature_help::signature_help(
                snapshot,
                uri,
                params.text_document_position_params.position,
            )
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => None,
    }
}

/// The protocol answer to one `textDocument/inlayHint` request.
///
/// The hint facts, their bounds, their fail-closed rules and the truncation
/// fact belong to [`inlay_hints`]; this entry decides the route and answers the
/// protocol's empty list for every document the capability does not own. The
/// truncation fact travels with the answer because the client must be told the
/// prefix is a prefix (see [`inlay_hints::InlayHintAnswer`]).
pub fn document_inlay_hints(
    snapshot: &AnalysisSnapshot,
    params: &InlayHintParams,
) -> inlay_hints::InlayHintAnswer {
    let uri = params.text_document.uri.as_str();
    match INLAY_HINTS.answer(document_route(uri)) {
        Answer::Source(closed) if source_buffer_is_answerable(snapshot, uri, closed) => {
            inlay_hints::document_inlay_hints(snapshot, params)
        }
        Answer::Source(_) | Answer::Configuration | Answer::Nothing => {
            inlay_hints::InlayHintAnswer::default()
        }
    }
}

/// The protocol answer to one `completionItem/resolve` request.
///
/// A completion item carries its own document envelope (`CompletionItem.data`),
/// not a text-document URI, so there is no route to decide: the completion owner
/// re-queries the envelope's document and returns the item unchanged when the
/// envelope is absent or stale. The entry exists so the session calls the
/// capability owner like every other capability, instead of reaching into
/// [`crate::features::completion`] itself.
pub fn resolve_completion_item(
    snapshot: &AnalysisSnapshot,
    item: &CompletionItem,
) -> CompletionItem {
    completion::resolve(snapshot, item.clone())
}

/// The protocol answer to one `inlayHint/resolve` request.
///
/// Like `completionItem/resolve`, the hint carries its own envelope
/// ([`crate::features::inlay_hints`]'s versioned `data`), not a text-document
/// URI, so the feature owner validates the envelope and returns the hint
/// unchanged when it is stale or does not describe the current text. The entry
/// exists so the session calls the capability owner like every other capability.
pub fn resolve_inlay_hint(snapshot: &AnalysisSnapshot, hint: &InlayHint) -> InlayHint {
    inlay_hints::resolve_inlay_hint(snapshot, hint.clone())
}

/// `workspace/diagnostic`'s policy.
///
/// The workspace pull has the same four routes as every other capability; the
/// difference is only *who supplies the candidate set*:
///
/// * **source** documents are the ArkTS check targets, in both buffer states:
///   the plan intersects the project's frozen check-target enumeration with the
///   published inputs and adds open buffers outside it, so a closed project file
///   is still checked;
/// * `.json`/`.json5` documents are the configuration pipeline's reports: the
///   plan leaves them out of the ArkTS target list and the assembly appends the
///   configuration owner's own reports for the open buffers;
/// * an unclaimed document is never a target of either pipeline.
pub const WORKSPACE_DIAGNOSTICS: DocumentPolicy =
    DocumentPolicy::snapshot_capability(ClosedBuffer::PublishedInput);

/// One whole `workspace/diagnostic` pull, without a progress sink and without
/// partial-result streaming: the shape a caller that only wants the answer (and
/// this module's tests, and the deep-shape ledger) uses.
///
/// It is the same pipeline the dispatcher runs — [`workspace_diagnostic_streaming`]
/// is the streaming twin the session calls — so a plan, an identity decision or
/// a configuration report cannot differ between the two entries.
pub fn workspace_diagnostic_report(
    snapshot: &AnalysisSnapshot,
    project_targets: &[PathBuf],
    params: &WorkspaceDiagnosticParams,
    profile: CheckProfile,
) -> WorkspaceOutcome {
    let mut sink = diagnostics::NoWorkspaceSink;
    let never_cancelled = || false;
    workspace_diagnostic_streaming(
        snapshot,
        project_targets,
        params,
        profile,
        false,
        &mut sink,
        &never_cancelled,
    )
}

/// The streaming form of [`workspace_diagnostic_report`]: the plan is checked
/// through [`diagnostics::workspace_report`], whose bounded chunks go to
/// `sink` (the session's `$/progress` writer) when `streaming` is true, and the
/// configuration pipeline's own reports are appended to the final response.
///
/// `is_cancelled` is a plain predicate, not the session's cancellation type:
/// the feature layer decides *when* to ask (before every target and chunk), the
/// caller owns *what* the answer is. That keeps this module pure while the
/// cancellation/expiry contract stays in the dispatcher's `Pooled` path.
pub(crate) fn workspace_diagnostic_streaming<F>(
    snapshot: &AnalysisSnapshot,
    project_targets: &[PathBuf],
    params: &WorkspaceDiagnosticParams,
    profile: CheckProfile,
    streaming: bool,
    sink: &mut dyn WorkspaceSink,
    is_cancelled: &F,
) -> WorkspaceOutcome
where
    F: Fn() -> bool + Sync,
{
    let limits = WorkspaceLimits {
        profile,
        ..Default::default()
    };
    let plan = diagnostics::workspace_plan(snapshot, project_targets, limits);
    let previous = previous_result_ids(params);
    let mut outcome = diagnostics::workspace_report(
        snapshot,
        &plan,
        &previous,
        limits,
        streaming,
        sink,
        is_cancelled,
    );
    // A cancelled pull is an error answer: the old dispatcher returned before
    // touching the configuration half, and the caller still has to observe
    // `cancelled` first (the partial stream has already been ended by the
    // owner). Appending reports here would be a second, never-sent statement.
    if !outcome.cancelled {
        outcome
            .reports
            .extend(configuration_workspace_reports(snapshot, &previous));
    }
    outcome
}

/// The client's `previousResultIds` as `(uri, id)` pairs, the shape the
/// diagnostics owner compares against.
fn previous_result_ids(params: &WorkspaceDiagnosticParams) -> Vec<(String, String)> {
    params
        .previous_result_ids
        .iter()
        .map(|previous| (previous.uri.to_string(), previous.value.clone()))
        .collect()
}

/// The configuration pipeline's reports for the open `.json`/`.json5` buffers,
/// appended to the source half of a workspace report.
///
/// This is the workspace pull's configuration route: the plan deliberately does
/// not add configuration buffers to the ArkTS target list, so this is where
/// they answer, through [`config::open_diagnostics`] (which sorts by URI and
/// answers only open buffers). The `Unchanged` decision is the configuration
/// namespace's own `resultId`, exactly as the document pull makes it, and the
/// version is the buffer's when the document is open.
fn configuration_workspace_reports(
    snapshot: &AnalysisSnapshot,
    previous: &[(String, String)],
) -> Vec<WorkspaceDocumentDiagnosticReport> {
    let previous_by_uri: HashMap<&str, &str> = previous
        .iter()
        .map(|(uri, value)| (uri.as_str(), value.as_str()))
        .collect();
    config::open_diagnostics(snapshot)
        .into_iter()
        .filter_map(|(uri, report)| {
            // The policy, not the owner, decides that this route answers: an
            // unclaimed document is not appended even if a future configuration
            // owner were to produce a report for it.
            if !matches!(
                WORKSPACE_DIAGNOSTICS.answer(document_route(&uri)),
                Answer::Configuration
            ) {
                return None;
            }
            let parsed_uri: lsp_types::Uri = uri.parse().ok()?;
            let version = snapshot
                .document(&uri)
                .map(|document| i64::from(document.version()));
            Some(
                if previous_by_uri.get(uri.as_str()) == Some(&report.result_id.as_str()) {
                    WorkspaceDocumentDiagnosticReport::Unchanged(
                        WorkspaceUnchangedDocumentDiagnosticReport {
                            uri: parsed_uri,
                            version,
                            unchanged_document_diagnostic_report:
                                UnchangedDocumentDiagnosticReport {
                                    result_id: report.result_id,
                                },
                        },
                    )
                } else {
                    WorkspaceDocumentDiagnosticReport::Full(WorkspaceFullDocumentDiagnosticReport {
                        uri: parsed_uri,
                        version,
                        full_document_diagnostic_report: FullDocumentDiagnosticReport {
                            result_id: Some(report.result_id),
                            items: report.items,
                        },
                    })
                },
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The declaration name an item's label starts with: a rendered scope
    /// label keeps the plain name first (`value: 1`).
    fn label_head(label: &str) -> &str {
        let end = label.find([':', '(', '<']).unwrap_or(label.len());
        &label[..end]
    }
    use std::path::PathBuf;
    use std::sync::Arc;

    use crate::analysis::host::AnalysisHost;
    use crate::base_db::MemLoaderIo;
    use crate::project::{ProjectModel, SdkVersions};
    use crate::resolution::SdkModel;
    use crate::text::Document;

    /// A project with no modules: routing is a property of the path and the
    /// snapshot, so the fixture needs neither a manifest nor an SDK.
    fn project() -> Arc<ProjectModel> {
        Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "routing-test".to_string(),
        })
    }

    const SOURCE_URI: &str = "file:///workspace/project/page.ets";
    const JSON_URI: &str = "file:///workspace/project/module.json";
    const JSON5_URI: &str = "file:///workspace/project/module.json5";
    const OTHER_URI: &str = "file:///workspace/project/page.jsonc";

    /// A host with `documents` opened, snapshotted afterwards.
    fn snapshot_with(documents: &[(&str, &str)]) -> AnalysisSnapshot {
        let mut host = AnalysisHost::new(project(), Arc::new(SdkModel::empty()));
        for (uri, text) in documents {
            host.open(Document::new(*uri, 1, *text));
        }
        host.snapshot()
    }

    /// The report a pull of `uri` answers, as `(result_id, items)` or the
    /// protocol's `Unchanged` id.
    fn pull(
        snapshot: &AnalysisSnapshot,
        uri: &str,
        previous: Option<&str>,
        policy: DocumentPolicy,
    ) -> DocumentReport {
        match document_report(snapshot, uri, previous, CheckProfile::Full, policy) {
            DocumentDiagnosticReport::Full(report) => DocumentReport::Full(
                report.full_document_diagnostic_report.result_id,
                report.full_document_diagnostic_report.items.len(),
            ),
            DocumentDiagnosticReport::Unchanged(report) => {
                DocumentReport::Unchanged(report.unchanged_document_diagnostic_report.result_id)
            }
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum DocumentReport {
        Full(Option<String>, usize),
        Unchanged(String),
    }

    /// The four routes, and the one classification source they come from: the
    /// route of a URI is its path's document kind, never its `languageId`.
    #[test]
    fn every_uri_has_exactly_one_route() {
        assert!(
            matches!(document_route(SOURCE_URI), Route::Source(_)),
            "a source path routes to the source pipeline"
        );
        assert_eq!(document_route(JSON_URI), Route::Json);
        assert_eq!(document_route(JSON5_URI), Route::Json5);
        assert_eq!(
            document_route(OTHER_URI),
            Route::Other,
            "`.jsonc` belongs to the editor's built-in support ()"
        );
        assert_eq!(
            document_route("untitled:Untitled-1"),
            Route::Other,
            "a URI naming no path is claimed by no pipeline"
        );
        // The route is the classification, not a second spelling of it.
        for uri in [SOURCE_URI, JSON_URI, JSON5_URI, OTHER_URI] {
            let kind = config::document_kind(uri);
            assert!(
                matches!(
                    (kind, document_route(uri)),
                    (DocumentKind::Source(_), Route::Source(_))
                        | (DocumentKind::Json, Route::Json)
                        | (DocumentKind::Json5, Route::Json5)
                        | (DocumentKind::Other, Route::Other)
                ),
                "{uri}: the route mirrors the classification ({kind:?})"
            );
        }
    }

    /// The pull policy states all four answers, and the source answer carries
    /// the closed-buffer rule.
    #[test]
    fn the_pull_policy_answers_all_four_routes() {
        assert_eq!(
            PULL_DIAGNOSTICS.answer(Route::Source(crate::text::LanguageKind::ArkTs)),
            Answer::Source(ClosedBuffer::AnswersNothing)
        );
        assert_eq!(PULL_DIAGNOSTICS.answer(Route::Json), Answer::Configuration);
        assert_eq!(PULL_DIAGNOSTICS.answer(Route::Json5), Answer::Configuration);
        assert_eq!(PULL_DIAGNOSTICS.answer(Route::Other), Answer::Nothing);
    }

    /// Success: an open source document is answered by the source pipeline with
    /// a result id, and the id it hands back is answered `Unchanged`.
    #[test]
    fn an_open_source_document_answers_a_full_report_then_unchanged() {
        let snapshot = snapshot_with(&[(SOURCE_URI, "const value: any = 1;\n")]);
        let first = pull(&snapshot, SOURCE_URI, None, PULL_DIAGNOSTICS);
        let DocumentReport::Full(Some(result_id), items) = first else {
            panic!("an open source document answers a full report with an id: {first:?}");
        };
        assert_eq!(items, 1, "the restriction finding is published");

        let again = pull(&snapshot, SOURCE_URI, Some(&result_id), PULL_DIAGNOSTICS);
        assert_eq!(
            again,
            DocumentReport::Unchanged(result_id),
            "the id the client holds names this report"
        );
        // A different id is not this report: the client gets the full answer.
        let stale = pull(
            &snapshot,
            SOURCE_URI,
            Some("not-this-report"),
            PULL_DIAGNOSTICS,
        );
        assert!(
            matches!(stale, DocumentReport::Full(Some(_), 1)),
            "an id naming another report is answered in full: {stale:?}"
        );
    }

    /// A snapshot in which `SOURCE_URI`'s text is **published** as a frozen
    /// input while no buffer is open for it — the exact state the closed-buffer
    /// rule is about: the source pipeline *could* answer for this file, and the
    /// policy decides whether the capability lets it.
    fn snapshot_with_closed_published_source() -> AnalysisSnapshot {
        let path = PathBuf::from("/workspace/project/page.ets");
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(&path, "const value: any = 1;\n");
        let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io);
        let report = host.load_reachable(std::slice::from_ref(&path));
        assert_eq!(report.files, 1, "the load publishes the one source file");
        assert!(
            !host.snapshot().is_open(SOURCE_URI),
            "the document is published, not open"
        );
        host.snapshot()
    }

    /// Boundary: a closed source document publishes no diagnostics — a full
    /// empty report **without** a result id, and a previous id cannot turn that
    /// into `Unchanged` (the closed buffer is not the statement the client
    /// cached).
    ///
    /// The snapshot *can* answer for this file, which is the point: the same
    /// document under [`ClosedBuffer::PublishedInput`] is the source pipeline's
    /// report, with its id and its item. The answer is the capability's policy,
    /// not the snapshot's ability.
    #[test]
    fn a_closed_source_document_answers_nothing() {
        let snapshot = snapshot_with_closed_published_source();
        let closed = pull(&snapshot, SOURCE_URI, None, PULL_DIAGNOSTICS);
        assert_eq!(closed, DocumentReport::Full(None, 0));

        let with_previous = pull(
            &snapshot,
            SOURCE_URI,
            Some("held-document-id"),
            PULL_DIAGNOSTICS,
        );
        assert_eq!(
            with_previous,
            DocumentReport::Full(None, 0),
            "a closed buffer has no report to call unchanged"
        );

        let published_input = DocumentPolicy::snapshot_capability(ClosedBuffer::PublishedInput);
        let answered = pull(&snapshot, SOURCE_URI, None, published_input);
        let DocumentReport::Full(Some(result_id), 1) = answered else {
            panic!(
                "under the published-input rule the same closed document is the \
                 source pipeline's report: {answered:?}"
            );
        };
        assert_eq!(
            pull(&snapshot, SOURCE_URI, Some(&result_id), published_input),
            DocumentReport::Unchanged(result_id),
            "and its id round-trips like an open buffer's"
        );
    }

    /// The policy is the only input that decides a capability's answer, so
    /// substituting a combination is an edit of this module and its tests —
    /// never of the session state owner or the dispatcher (
    /// reviewable counter-example).
    ///
    /// Mutation evidence: make `document_report` derive its answer from the
    /// route instead of the policy and the configuration half of this test
    /// answers a full report where it asserts the empty one.
    #[test]
    fn a_substituted_policy_changes_the_answer_without_a_session() {
        // The configuration half: a policy that answers nothing there returns
        // the unclaimed report for a `.json` document the snapshot can answer.
        let json = snapshot_with(&[(JSON_URI, "{}\n")]);
        assert!(
            matches!(
                pull(&json, JSON_URI, None, PULL_DIAGNOSTICS),
                DocumentReport::Full(Some(_), _)
            ),
            "the fixture premise: the configuration pipeline answers this document"
        );
        let mut configurationless = PULL_DIAGNOSTICS;
        configurationless.json = Answer::Nothing;
        assert_eq!(
            pull(&json, JSON_URI, None, configurationless),
            DocumentReport::Full(None, 0),
            "the capability's policy, not the document's path, decides the answer"
        );
        // …and the `.json5` field is read independently: only `json` changed.
        assert!(
            matches!(
                pull(&json, JSON5_URI, None, configurationless),
                DocumentReport::Full(None, 0)
            ),
            "a `.json5` document this snapshot does not hold answers nothing"
        );

        // The source half: a capability that does not answer source documents
        // gets the empty report for an open buffer the source pipeline answers.
        let source = snapshot_with(&[(SOURCE_URI, "const value: any = 1;\n")]);
        let mut sourceless = PULL_DIAGNOSTICS;
        sourceless.source = Answer::Nothing;
        assert_eq!(
            pull(&source, SOURCE_URI, None, sourceless),
            DocumentReport::Full(None, 0),
            "an open buffer is answered only because the policy routes it"
        );
    }

    /// Success and boundary: both configuration dialects are answered by the
    /// configuration pipeline, `Unchanged` only for their own id, and an
    /// unclaimed document is the empty full report even when the client holds
    /// an id.
    #[test]
    fn configuration_documents_and_unclaimed_documents_take_their_own_routes() {
        let snapshot = snapshot_with(&[(JSON_URI, "{}\n"), (JSON5_URI, "{}\n")]);
        for uri in [JSON_URI, JSON5_URI] {
            let first = pull(&snapshot, uri, None, PULL_DIAGNOSTICS);
            let DocumentReport::Full(Some(result_id), _) = first else {
                panic!(
                    "{uri}: a configuration document answers a full report with an id: {first:?}"
                );
            };
            assert_eq!(
                pull(&snapshot, uri, Some(&result_id), PULL_DIAGNOSTICS),
                DocumentReport::Unchanged(result_id),
                "{uri}: its own id is the report it names"
            );
            assert!(
                matches!(
                    pull(&snapshot, uri, Some("workspace-id"), PULL_DIAGNOSTICS),
                    DocumentReport::Full(Some(_), _)
                ),
                "{uri}: the configuration namespace accepts no other id"
            );
        }

        let unclaimed = snapshot_with(&[(OTHER_URI, "{ \"a\": 1\n")]);
        assert_eq!(
            pull(&unclaimed, OTHER_URI, None, PULL_DIAGNOSTICS),
            DocumentReport::Full(None, 0),
            "an unclaimed document is never diagnosed as ArkTS or as configuration"
        );
        assert_eq!(
            pull(&unclaimed, OTHER_URI, Some("anything"), PULL_DIAGNOSTICS),
            DocumentReport::Full(None, 0),
            "and it never answers Unchanged: there is no report to hold"
        );
    }

    /// Failure: a source document this snapshot cannot answer for keeps the
    /// client's id (`Unchanged`) instead of withdrawing it, and answers a full
    /// empty report when the client holds nothing.
    #[test]
    fn an_unanswerable_source_target_states_nothing_new() {
        let snapshot = snapshot_with(&[]);
        let policy = DocumentPolicy::snapshot_capability(ClosedBuffer::PublishedInput);
        assert_eq!(
            pull(
                &snapshot,
                "file:///workspace/project/never-published.ets",
                None,
                policy
            ),
            DocumentReport::Full(None, 0)
        );
        assert_eq!(
            pull(
                &snapshot,
                "file:///workspace/project/never-published.ets",
                Some("held-id"),
                policy
            ),
            DocumentReport::Unchanged("held-id".to_string()),
            "no new statement is produced, so the held one is not invalidated"
        );
    }

    /// The cross-entry identity policy of the source namespace:
    /// which client-cached id this entry may answer `Unchanged`.
    ///
    /// Moved here from the dispatcher's test module with the policy it pins
    /// the rule is this owner's, so its test is too.
    #[test]
    fn a_document_pull_accepts_its_own_id_and_the_whole_project_workspace_id() {
        let document_id = "abcdef-r7";
        assert!(document_previous_names_this_report(
            Some(document_id),
            document_id
        ));
        assert!(
            document_previous_names_this_report(
                Some(&diagnostics::workspace_result_id(document_id, true)),
                document_id
            ),
            "the whole-project workspace id names the same report"
        );
        assert!(
            !document_previous_names_this_report(
                Some(&diagnostics::workspace_result_id(document_id, false)),
                document_id
            ),
            "a partial workspace id named a narrower report"
        );
        // Both ids carry the resource half's content identity, so the stale
        // ids of a report whose resource content differed are stale here too —
        // this is the reverse direction of the shared-report equivalence that
        // B1 found broken.
        assert!(
            !document_previous_names_this_report(Some("abcdef-r6"), document_id),
            "a document id naming another resource content identity is stale"
        );
        assert!(
            !document_previous_names_this_report(
                Some(&diagnostics::workspace_result_id("abcdef-r6", true)),
                document_id
            ),
            "the workspace id of that older report is stale as well"
        );
        assert!(!document_previous_names_this_report(
            Some("other"),
            document_id
        ));
        assert!(!document_previous_names_this_report(None, document_id));
    }

    /// The three navigation policies are named values, and each answers all
    /// four routes. They agree with the pull policy on the configuration and
    /// unclaimed answers, and differ only where the capability differs: a
    /// closed source document is answered from the published input by all
    /// three position-local capabilities.
    #[test]
    fn the_navigation_policies_answer_all_four_routes() {
        for policy in [DEFINITION, HOVER, COMPLETION] {
            assert_eq!(
                policy.answer(Route::Source(crate::text::LanguageKind::ArkTs)),
                Answer::Source(ClosedBuffer::PublishedInput)
            );
            assert_eq!(policy.answer(Route::Json), Answer::Configuration);
            assert_eq!(policy.answer(Route::Json5), Answer::Configuration);
            assert_eq!(policy.answer(Route::Other), Answer::Nothing);
        }
    }

    /// The shared closed-buffer reading: a published-input capability answers
    /// in both buffer states, a "nothing" capability only while the client
    /// holds the buffer.
    #[test]
    fn the_closed_buffer_rule_is_one_shared_reading() {
        let open = snapshot_with(&[(SOURCE_URI, "")]);
        assert!(source_buffer_is_answerable(
            &open,
            SOURCE_URI,
            ClosedBuffer::PublishedInput
        ));
        assert!(source_buffer_is_answerable(
            &open,
            SOURCE_URI,
            ClosedBuffer::AnswersNothing
        ));
        let closed = snapshot_with(&[]);
        assert!(source_buffer_is_answerable(
            &closed,
            SOURCE_URI,
            ClosedBuffer::PublishedInput
        ));
        assert!(
            !source_buffer_is_answerable(&closed, SOURCE_URI, ClosedBuffer::AnswersNothing),
            "a closed buffer publishes no pull report"
        );
    }

    const SYMBOL_SOURCE: &str = "const value = 1;\nvalue;\n";

    /// Success: a source identifier routes to the navigation core and a
    /// one-location answer keeps the reference server's array shape.
    #[test]
    fn definition_answers_a_source_symbol_as_one_array_location() {
        let snapshot = snapshot_with(&[(SOURCE_URI, SYMBOL_SOURCE)]);
        let params = definition_params(SOURCE_URI, position_after(SYMBOL_SOURCE, "value", 1));
        match document_definition(&snapshot, &params) {
            Some(GotoDefinitionResponse::Array(mut locations)) => {
                assert_eq!(locations.len(), 1);
                let location = locations.pop().expect("one location");
                assert_eq!(location.uri, text_uri(SOURCE_URI));
                assert_eq!(
                    location.range,
                    lsp_types::Range {
                        start: lsp_types::Position {
                            line: 0,
                            character: 6,
                        },
                        end: lsp_types::Position {
                            line: 0,
                            character: 11,
                        },
                    },
                    "the declaration token, not a guessed range"
                );
            }
            other => panic!("a source symbol answers one array location: {other:?}"),
        }
    }

    /// Boundary: an unclaimed document has no definition, and the source
    /// pipeline is not consulted for it.
    #[test]
    fn definition_answers_nothing_for_an_unclaimed_document() {
        let snapshot = snapshot_with(&[(OTHER_URI, "{ \"a\": 1 }\n")]);
        assert!(
            document_definition(
                &snapshot,
                &definition_params(OTHER_URI, lsp_types::Position::default())
            )
            .is_none()
        );
    }

    /// Boundary: a nonempty symbol answer returns its declaration group
    /// directly, so the array shape remains independent of resource fallback.
    #[test]
    fn definition_keeps_the_array_shape_for_a_merged_declaration_group() {
        const OVERLOADED: &str = "function pick(value: number): number;\n\
function pick(value: string): string;\n\
function pick(value: number | string): number | string { return value; }\n\
pick(1);\n";
        let snapshot = snapshot_with(&[(SOURCE_URI, OVERLOADED)]);
        let params = definition_params(SOURCE_URI, position_after(OVERLOADED, "pick", 3));
        match document_definition(&snapshot, &params) {
            Some(GotoDefinitionResponse::Array(locations)) => {
                assert_eq!(
                    locations.len(),
                    3,
                    "every signature and the implementation: {locations:?}"
                );
                assert!(
                    locations
                        .iter()
                        .all(|location| location.uri == text_uri(SOURCE_URI)),
                    "the group stays in the declaring file: {locations:?}"
                );
            }
            other => panic!("an overload group answers the array shape: {other:?}"),
        }
    }

    /// Success: a source symbol routes to the hover owner and carries the
    /// Markdown rendering it stamps.
    #[test]
    fn hover_answers_a_source_symbol_with_markdown() {
        let snapshot = snapshot_with(&[(SOURCE_URI, SYMBOL_SOURCE)]);
        let params = hover_params(SOURCE_URI, position_after(SYMBOL_SOURCE, "value", 0));
        let hover = document_hover(&snapshot, &params, lsp_types::MarkupKind::Markdown)
            .expect("a source symbol answers a hover");
        match hover.contents {
            lsp_types::HoverContents::Markup(lsp_types::MarkupContent { kind, value }) => {
                assert_eq!(kind, lsp_types::MarkupKind::Markdown);
                assert_eq!(
                    value, "```ets\nconst value: 1\n```\n\ndeclared at line 0, character 6",
                    "the declaration headline carries the inferred scalar type"
                );
            }
            other => panic!("the source hover is Markdown: {other:?}"),
        }
    }

    /// Boundary: an unclaimed document has no hover, from either source owner.
    #[test]
    fn hover_answers_nothing_for_an_unclaimed_document() {
        let snapshot = snapshot_with(&[(OTHER_URI, "{ \"a\": 1 }\n")]);
        assert!(
            document_hover(
                &snapshot,
                &hover_params(OTHER_URI, lsp_types::Position::default()),
                lsp_types::MarkupKind::Markdown
            )
            .is_none()
        );
    }

    /// The completeness composition of the completion answer, in one truth
    /// table: either half being incomplete makes the list incomplete, the
    /// source items stay first, and an absent resource half changes nothing.
    #[test]
    fn completion_merges_the_source_and_resource_halves() {
        let source_item = completion_item("value");
        let resource_item = completion_item("app_name");
        let source = |complete: bool| CompletionOutcome {
            items: vec![source_item.clone()],
            complete,
        };

        let source_only = merge_completion(source(true), None);
        assert!(!source_only.is_incomplete);
        assert_eq!(labels(&source_only), vec!["value"]);

        let resource_only_incomplete = merge_completion(
            source(true),
            Some(lsp_types::CompletionList {
                is_incomplete: true,
                items: vec![resource_item.clone()],
            }),
        );
        assert!(
            resource_only_incomplete.is_incomplete,
            "an incomplete resource half makes the whole list incomplete"
        );
        assert_eq!(
            labels(&resource_only_incomplete),
            vec!["value", "app_name"],
            "the resource items are appended, never prepended"
        );

        let source_only_incomplete = merge_completion(source(false), None);
        assert!(source_only_incomplete.is_incomplete);

        let both_incomplete = merge_completion(
            source(false),
            Some(lsp_types::CompletionList {
                is_incomplete: true,
                items: vec![resource_item],
            }),
        );
        assert!(both_incomplete.is_incomplete);

        let complete_resource = merge_completion(
            source(false),
            Some(lsp_types::CompletionList {
                is_incomplete: false,
                items: Vec::new(),
            }),
        );
        assert!(
            complete_resource.is_incomplete,
            "a complete resource half never overrides an incomplete source half"
        );
    }

    /// Success and boundary: the source list carries the scope candidate and
    /// its own verdict; an unclaimed document gets the empty complete list.
    #[test]
    fn completion_routes_the_source_and_unclaimed_answers() {
        const SOURCE: &str = "const value = 1;\nval\n";
        let snapshot = snapshot_with(&[
            (SOURCE_URI, SOURCE),
            (JSON_URI, "{}\n"),
            (OTHER_URI, "{}\n"),
        ]);
        let params = completion_params(SOURCE_URI, position_after(SOURCE, "\nval", 0));
        let source_answer = document_completion(&snapshot, &params);
        assert!(
            source_answer
                .items
                .iter()
                .any(|item| label_head(&item.label) == "value"),
            "the scope symbol is offered: {:?}",
            labels(&source_answer)
        );

        let unclaimed = document_completion(
            &snapshot,
            &completion_params(OTHER_URI, lsp_types::Position::default()),
        );
        assert_eq!(
            unclaimed,
            lsp_types::CompletionList {
                is_incomplete: false,
                items: Vec::new(),
            },
            "an unclaimed document gets no ArkTS candidates and no incompleteness"
        );
    }

    /// The semantic-token policy states all four answers: source documents are
    /// classified from the published input in either buffer state, the two
    /// configuration dialects and an unclaimed document get the explicit empty
    /// set.
    #[test]
    fn the_semantic_token_policy_answers_all_four_routes() {
        assert_eq!(
            SEMANTIC_TOKENS.answer(Route::Source(crate::text::LanguageKind::ArkTs)),
            Answer::Source(ClosedBuffer::PublishedInput)
        );
        assert_eq!(SEMANTIC_TOKENS.answer(Route::Json), Answer::Configuration);
        assert_eq!(SEMANTIC_TOKENS.answer(Route::Json5), Answer::Configuration);
        assert_eq!(SEMANTIC_TOKENS.answer(Route::Other), Answer::Nothing);
    }

    /// Success and failure: a source document keeps the classifier's tokens
    /// (including its answer-derived `resultId`), every other route answers the
    /// protocol's explicit empty set, and a source document the snapshot holds
    /// no input for stays `null`.
    #[test]
    fn semantic_tokens_answer_source_tokens_and_the_explicit_empty_set() {
        let snapshot = snapshot_with(&[
            (SOURCE_URI, "const value = 1;\nvalue;\n"),
            (JSON_URI, "{}\n"),
            (OTHER_URI, "{}\n"),
        ]);
        let tokens = |uri: &str| document_semantic_tokens(&snapshot, &semantic_tokens_params(uri));

        let SemanticTokensResult::Tokens(source) =
            tokens(SOURCE_URI).expect("a source document answers")
        else {
            panic!("the full request always answers the Tokens form");
        };
        assert!(
            source.result_id.is_some(),
            "the classifier's answer-derived id is kept"
        );
        assert!(
            !source.data.is_empty(),
            "the source declaration is classified: {:?}",
            source.data
        );

        for uri in [JSON_URI, JSON5_URI, OTHER_URI] {
            let SemanticTokensResult::Tokens(empty) =
                tokens(uri).expect("a non-source route answers the explicit empty set")
            else {
                panic!("the full request always answers the Tokens form");
            };
            assert!(empty.data.is_empty(), "{uri}: no ArkTS tokens");
            assert_eq!(empty.result_id, None, "{uri}: no identity to cache");
        }

        assert!(
            tokens("file:///workspace/project/never-published.ets").is_none(),
            "a source document with no published input stays the protocol's null"
        );
    }

    /// The workspace policy states the same four routes: source targets are the
    /// ArkTS pipeline's, configuration buffers are the configuration
    /// pipeline's, and an unclaimed document is never a target of either.
    #[test]
    fn the_workspace_pull_policy_answers_all_four_routes() {
        assert_eq!(
            WORKSPACE_DIAGNOSTICS.answer(Route::Source(crate::text::LanguageKind::ArkTs)),
            Answer::Source(ClosedBuffer::PublishedInput)
        );
        assert_eq!(
            WORKSPACE_DIAGNOSTICS.answer(Route::Json),
            Answer::Configuration
        );
        assert_eq!(
            WORKSPACE_DIAGNOSTICS.answer(Route::Json5),
            Answer::Configuration
        );
        assert_eq!(WORKSPACE_DIAGNOSTICS.answer(Route::Other), Answer::Nothing);
    }

    /// Success: the workspace pull answers the source half from the ArkTS
    /// pipeline and appends the configuration pipeline's own report for an open
    /// `.json` buffer; an unclaimed open document is answered by neither. The
    /// second pull, holding both ids, gets `Unchanged` for both halves.
    #[test]
    fn the_workspace_pull_routes_the_source_and_configuration_documents() {
        let snapshot = snapshot_with(&[
            (SOURCE_URI, "const value: any = 1;\n"),
            (JSON_URI, "{}\n"),
            (OTHER_URI, "{}\n"),
        ]);
        let params = workspace_params(Vec::new());
        let outcome = workspace_diagnostic_report(&snapshot, &[], &params, CheckProfile::Full);
        assert!(!outcome.cancelled);
        let answered: Vec<(&str, Option<&str>)> = outcome
            .reports
            .iter()
            .map(|report| (workspace_report_uri(report), workspace_report_id(report)))
            .collect();
        assert_eq!(
            answered.iter().map(|(uri, _)| *uri).collect::<Vec<_>>(),
            vec![SOURCE_URI, JSON_URI],
            "the source half comes first and the configuration half is appended; \
             the unclaimed document is answered by neither pipeline"
        );
        let ids: Vec<lsp_types::PreviousResultId> = answered
            .iter()
            .map(|(uri, id)| lsp_types::PreviousResultId {
                uri: uri.parse().expect("a document uri"),
                value: id.expect("both halves publish an id").to_string(),
            })
            .collect();

        let again = workspace_diagnostic_report(
            &snapshot,
            &[],
            &workspace_params(ids.clone()),
            CheckProfile::Full,
        );
        assert_eq!(again.reports.len(), 2, "both halves answer again");
        for (report, previous) in again.reports.iter().zip(&ids) {
            assert!(
                matches!(report, WorkspaceDocumentDiagnosticReport::Unchanged(_)),
                "{}: the held id names this report",
                previous.uri.as_str()
            );
            assert_eq!(
                workspace_report_id(report),
                Some(previous.value.as_str()),
                "{}: Unchanged answers the held id",
                previous.uri.as_str()
            );
        }
    }

    /// Boundary: a **closed** source file named by the project's check-target
    /// enumeration is still a target (the published input is enough), while a
    /// closed configuration file is not — the configuration half is the open
    /// set, exactly as the document pull's buffer rule.
    #[test]
    fn the_workspace_pull_answers_a_closed_project_source_and_no_closed_configuration() {
        let snapshot = snapshot_with_closed_published_source();
        let project_targets = [PathBuf::from("/workspace/project/page.ets")];
        let outcome = workspace_diagnostic_report(
            &snapshot,
            &project_targets,
            &workspace_params(Vec::new()),
            CheckProfile::Full,
        );
        assert_eq!(
            outcome.reports.len(),
            1,
            "only the source enumeration answers"
        );
        let report = &outcome.reports[0];
        assert_eq!(workspace_report_uri(report), SOURCE_URI);
        assert!(
            matches!(report, WorkspaceDocumentDiagnosticReport::Full(_)),
            "a closed target publishes the source report"
        );
    }

    /// Cleanup: a cancelled pull answers no report and no chunk, and the
    /// work-done stream still ends exactly once.
    #[test]
    fn a_cancelled_workspace_pull_answers_nothing_and_ends_progress_once() {
        let snapshot = snapshot_with(&[(SOURCE_URI, "const value = 1;\n")]);
        let mut sink = RecordingSink::default();
        let cancelled = || true;
        let outcome = workspace_diagnostic_streaming(
            &snapshot,
            &[],
            &workspace_params(Vec::new()),
            CheckProfile::SyntaxOnly,
            true,
            &mut sink,
            &cancelled,
        );
        assert!(outcome.cancelled);
        assert!(outcome.reports.is_empty(), "a cancelled pull has no report");
        assert!(sink.chunks.is_empty(), "and streams no partial result");
        assert!(
            matches!(
                sink.progress.first(),
                Some(crate::features::diagnostics::WorkspaceProgress::Begin { .. })
            ),
            "the work-done stream opened: {:?}",
            sink.progress
        );
        assert_eq!(
            sink.progress
                .iter()
                .filter(|progress| matches!(
                    progress,
                    crate::features::diagnostics::WorkspaceProgress::End { .. }
                ))
                .count(),
            1,
            "the work-done stream ends exactly once: {:?}",
            sink.progress
        );
    }

    /// Streaming: a report over the one-message bound streams every chunk but
    /// the last through the sink, and a caller without a partial-result token
    /// gets the first bounded chunk plus an explicitly incomplete report.
    #[test]
    fn a_workspace_pull_streams_every_chunk_but_the_last() {
        let limit = crate::features::diagnostics::MAX_WORKSPACE_REPORT_ITEMS;
        let texts: Vec<(String, String)> = (0..=limit)
            .map(|index| {
                (
                    format!("file:///workspace/project/f{index:03}.ets"),
                    format!("const value{index} = {index};\n"),
                )
            })
            .collect();
        let documents: Vec<(&str, &str)> = texts
            .iter()
            .map(|(uri, text)| (uri.as_str(), text.as_str()))
            .collect();
        let snapshot = snapshot_with(&documents);

        let mut sink = RecordingSink::default();
        let never_cancelled = || false;
        let streamed = workspace_diagnostic_streaming(
            &snapshot,
            &[],
            &workspace_params(Vec::new()),
            CheckProfile::SyntaxOnly,
            true,
            &mut sink,
            &never_cancelled,
        );
        assert_eq!(
            streamed.reports.len(),
            1,
            "the final response carries the tail"
        );
        assert_eq!(
            sink.chunks.len(),
            1,
            "every chunk before the tail streams: {:?}",
            sink.chunks.iter().map(Vec::len).collect::<Vec<_>>()
        );
        assert_eq!(sink.chunks[0].len(), limit, "the streamed chunk is bounded");
        assert_eq!(streamed.streamed, limit);
        assert!(!streamed.completeness.response_truncated);

        let mut no_sink = RecordingSink::default();
        let unstreamed = workspace_diagnostic_streaming(
            &snapshot,
            &[],
            &workspace_params(Vec::new()),
            CheckProfile::SyntaxOnly,
            false,
            &mut no_sink,
            &never_cancelled,
        );
        assert_eq!(
            unstreamed.reports.len(),
            limit,
            "without a partial-result token the response is the first bounded chunk"
        );
        assert!(no_sink.chunks.is_empty());
        assert!(
            unstreamed.completeness.response_truncated,
            "and the report says the tail was dropped"
        );
    }

    /// Code actions and highlights answer the open **source-language** buffer
    /// (a source document *and* an unclaimed extension the host declares
    /// ArkTS), and nothing for the configuration dialects; the outline answers
    /// every open buffer (its owner keeps the historical direct-parse fallback
    /// for configuration documents). The policies state all four routes, so
    /// none can inherit a route silently.
    #[test]
    fn the_document_local_policies_state_every_route() {
        for policy in [CODE_ACTIONS, DOCUMENT_HIGHLIGHTS] {
            assert_eq!(
                policy.answer(Route::Source(crate::text::LanguageKind::ArkTs)),
                Answer::Source(ClosedBuffer::AnswersNothing)
            );
            assert_eq!(policy.answer(Route::Json), Answer::Nothing);
            assert_eq!(policy.answer(Route::Json5), Answer::Nothing);
            assert_eq!(
                policy.answer(Route::Other),
                Answer::Source(ClosedBuffer::AnswersNothing),
                "an open unclaimed buffer is a source-language buffer the host declares ArkTS"
            );
        }
        for route in [
            Route::Source(crate::text::LanguageKind::ArkTs),
            Route::Json,
            Route::Json5,
            Route::Other,
        ] {
            assert_eq!(
                DOCUMENT_OUTLINE.answer(route),
                Answer::Source(ClosedBuffer::AnswersNothing),
                "the outline's owner answers every document kind: {route:?}"
            );
        }
    }

    /// The routing entry is the owner's answer for an open source buffer
    /// (the success path is pinned with a real candidate in
    /// `tests/features/code_action_import.rs`), answers nothing for a closed
    /// buffer, a non-source route, or a `context.only` that excludes quickfix.
    #[test]
    fn code_actions_route_the_source_buffer_and_refuse_the_other_states() {
        const SOURCE: &str = "helper;\n";
        let snapshot = snapshot_with(&[(SOURCE_URI, SOURCE)]);
        let position = position_at(SOURCE, nth_offset(SOURCE, "helper", 0));
        let range = lsp_types::Range::new(position, position);
        assert_eq!(
            document_code_actions(&snapshot, &code_action_params(SOURCE_URI, position, None)),
            code_action::code_actions(&snapshot, SOURCE_URI, range, None),
            "the owner's selection and ordering are unchanged"
        );

        let closed = snapshot_with(&[]);
        assert!(
            document_code_actions(&closed, &code_action_params(SOURCE_URI, position, None))
                .is_empty(),
            "a closed buffer answers no action"
        );

        let configuration = snapshot_with(&[(JSON_URI, SOURCE)]);
        assert!(
            document_code_actions(
                &configuration,
                &code_action_params(JSON_URI, position, None)
            )
            .is_empty(),
            "a configuration route has no source module to answer from"
        );

        let refactor_only = code_action_params(
            SOURCE_URI,
            position,
            Some(&[lsp_types::CodeActionKind::REFACTOR]),
        );
        assert!(
            document_code_actions(&snapshot, &refactor_only).is_empty(),
            "a request for another kind is the capability's unsupported state"
        );
    }

    /// Success: the highlight set is the owner's, through the routing entry.
    /// Unavailable/unsupported: a closed buffer and a non-source route answer
    /// no highlight.
    #[test]
    fn highlights_answer_the_open_source_buffer_only() {
        const SOURCE: &str = "const value = 1;\nvalue;\n";
        let snapshot = snapshot_with(&[(SOURCE_URI, SOURCE)]);
        let position = position_after(SOURCE, "value", 1);
        let answer = document_highlights(&snapshot, &highlight_params(SOURCE_URI, position));
        assert!(!answer.is_empty(), "the use highlights its declaration");
        assert_eq!(
            answer,
            highlight::document_highlight(&snapshot, SOURCE_URI, position),
            "the owner's ranges and kinds are unchanged"
        );

        let closed = snapshot_with(&[]);
        assert!(
            document_highlights(&closed, &highlight_params(SOURCE_URI, position)).is_empty(),
            "a closed buffer answers no highlight"
        );

        let configuration = snapshot_with(&[(JSON_URI, SOURCE)]);
        assert!(
            document_highlights(&configuration, &highlight_params(JSON_URI, position)).is_empty(),
            "a configuration route answers no highlight"
        );

        // An unclaimed extension is an open source-language buffer: the owner
        // answers it, and the routing entry must not refuse it.
        let unclaimed = snapshot_with(&[(OTHER_URI, SOURCE)]);
        let unclaimed_highlights =
            document_highlights(&unclaimed, &highlight_params(OTHER_URI, position));
        assert!(
            !unclaimed_highlights.is_empty(),
            "an unclaimed extension buffer highlights like a source buffer"
        );
        assert_eq!(
            unclaimed_highlights,
            highlight::document_highlight(&unclaimed, OTHER_URI, position),
            "the owner's ranges and kinds are unchanged on the unclaimed route"
        );
    }

    /// The outline answers every open buffer through its owner — including the
    /// configuration/unclaimed fallback parse, whose historical answer may be
    /// empty — and answers `None` for a closed one.
    #[test]
    fn the_outline_answers_every_open_buffer_and_refuses_a_closed_one() {
        for (uri, text) in [
            (SOURCE_URI, "const value = 1;\n"),
            (JSON5_URI, "{\n  module: {\n    name: 'entry'\n  }\n}\n"),
            (OTHER_URI, "const value = 1;\n"),
        ] {
            let snapshot = snapshot_with(&[(uri, text)]);
            let answer = document_outline(&snapshot, &symbol_params(uri));
            let owner = document_symbol::document_symbols(&snapshot, uri)
                .map(DocumentSymbolResponse::Nested);
            assert_eq!(answer, owner, "{uri}: the owner's outline is unchanged");
        }

        let closed = snapshot_with(&[]);
        assert!(
            document_outline(&closed, &symbol_params(SOURCE_URI)).is_none(),
            "a closed buffer has no outline"
        );
    }

    /// Formatting answers source and configuration buffers (the owner picks the
    /// backend) and nothing for an unclaimed document; folding answers every
    /// open buffer through the source parser. Both policies write all four
    /// routes out, so no route can inherit silently.
    #[test]
    fn the_formatting_and_folding_policies_state_every_route() {
        assert_eq!(
            FORMATTING.answer(Route::Source(crate::text::LanguageKind::ArkTs)),
            Answer::Source(ClosedBuffer::AnswersNothing)
        );
        assert_eq!(FORMATTING.answer(Route::Json), Answer::Configuration);
        assert_eq!(FORMATTING.answer(Route::Json5), Answer::Configuration);
        assert_eq!(FORMATTING.answer(Route::Other), Answer::Nothing);
        for route in [
            Route::Source(crate::text::LanguageKind::ArkTs),
            Route::Json,
            Route::Json5,
            Route::Other,
        ] {
            assert_eq!(
                DOCUMENT_FOLDING.answer(route),
                Answer::Source(ClosedBuffer::AnswersNothing),
                "folding's owner answers every open buffer: {route:?}"
            );
        }
    }

    /// Folding is the owner's answer for every open route (including the
    /// configuration/unclaimed fallback parse) and empty for a closed buffer.
    #[test]
    fn folding_answers_every_open_buffer_and_refuses_a_closed_one() {
        for (uri, text) in [
            (SOURCE_URI, "struct A {\n  build() {\n  }\n}\n"),
            (JSON_URI, "{\n  \"a\": {\n    \"b\": 1\n  }\n}\n"),
            (JSON5_URI, "{\n  a: {\n    b: 1\n  }\n}\n"),
            (OTHER_URI, "struct A {\n  build() {\n  }\n}\n"),
        ] {
            let snapshot = snapshot_with(&[(uri, text)]);
            assert_eq!(
                document_folding_ranges(&snapshot, &folding_params(uri)),
                folding::folding_ranges(&snapshot, uri),
                "{uri}: the owner's folds are unchanged"
            );
        }

        let closed = snapshot_with(&[]);
        assert!(
            document_folding_ranges(&closed, &folding_params(SOURCE_URI)).is_empty(),
            "a closed buffer has no folds"
        );
    }

    /// Whole-document formatting answers source and configuration buffers with
    /// the owner's edits/notice and answers nothing for an unclaimed document;
    /// a closed buffer is empty.
    #[test]
    fn formatting_routes_the_document_backends_and_refuses_other() {
        for (uri, text) in [
            (SOURCE_URI, "const value=1;\n"),
            (JSON_URI, "{\"a\":1}\n"),
            (JSON5_URI, "{ a: 1 }\n"),
        ] {
            let snapshot = snapshot_with(&[(uri, text)]);
            let params = formatting_params(uri);
            assert_eq!(
                document_formatting(&snapshot, &params),
                format::format_document(&snapshot, &params),
                "{uri}: the owner's edits and notice are unchanged"
            );
        }

        let unclaimed = snapshot_with(&[(OTHER_URI, "const value=1;\n")]);
        assert_eq!(
            document_formatting(&unclaimed, &formatting_params(OTHER_URI)),
            FormatOutcome::default(),
            "an unclaimed document answers no edits and no notice"
        );

        let closed = snapshot_with(&[]);
        assert_eq!(
            document_formatting(&closed, &formatting_params(SOURCE_URI)),
            FormatOutcome::default(),
            "a closed buffer answers no edits"
        );
    }

    /// Range formatting follows the same policy and keeps the owner's per-unit
    /// edits; an unclaimed or closed buffer is empty.
    #[test]
    fn range_formatting_routes_the_document_backends_and_refuses_other() {
        for (uri, text) in [
            (SOURCE_URI, "const a=1;\nconst b=2;\n"),
            (JSON_URI, "{\"a\":1,\"b\":2}\n"),
            (JSON5_URI, "{ a: 1, b: 2 }\n"),
        ] {
            let snapshot = snapshot_with(&[(uri, text)]);
            let params = range_formatting_params(uri);
            assert_eq!(
                document_range_formatting(&snapshot, &params),
                format::format_range(&snapshot, &params),
                "{uri}: the owner's range edits are unchanged"
            );
        }

        let unclaimed = snapshot_with(&[(OTHER_URI, "const a=1;\n")]);
        assert_eq!(
            document_range_formatting(&unclaimed, &range_formatting_params(OTHER_URI)),
            FormatOutcome::default(),
            "an unclaimed document answers no range edits"
        );

        let closed = snapshot_with(&[]);
        assert_eq!(
            document_range_formatting(&closed, &range_formatting_params(SOURCE_URI)),
            FormatOutcome::default(),
            "a closed buffer answers no range edits"
        );
    }

    #[derive(Default)]
    struct RecordingSink {
        chunks: Vec<Vec<WorkspaceDocumentDiagnosticReport>>,
        progress: Vec<crate::features::diagnostics::WorkspaceProgress>,
    }

    impl crate::features::diagnostics::WorkspaceSink for RecordingSink {
        fn progress(&mut self, progress: crate::features::diagnostics::WorkspaceProgress) {
            self.progress.push(progress);
        }

        fn chunk(&mut self, reports: Vec<WorkspaceDocumentDiagnosticReport>) {
            self.chunks.push(reports);
        }
    }

    fn workspace_params(previous: Vec<lsp_types::PreviousResultId>) -> WorkspaceDiagnosticParams {
        WorkspaceDiagnosticParams {
            identifier: None,
            previous_result_ids: previous,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    fn semantic_tokens_params(uri: &str) -> SemanticTokensParams {
        SemanticTokensParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri.parse().expect("a document uri"),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    fn workspace_report_uri(report: &WorkspaceDocumentDiagnosticReport) -> &str {
        match report {
            WorkspaceDocumentDiagnosticReport::Full(report) => report.uri.as_str(),
            WorkspaceDocumentDiagnosticReport::Unchanged(report) => report.uri.as_str(),
        }
    }

    fn workspace_report_id(report: &WorkspaceDocumentDiagnosticReport) -> Option<&str> {
        match report {
            WorkspaceDocumentDiagnosticReport::Full(report) => {
                report.full_document_diagnostic_report.result_id.as_deref()
            }
            WorkspaceDocumentDiagnosticReport::Unchanged(report) => Some(
                report
                    .unchanged_document_diagnostic_report
                    .result_id
                    .as_str(),
            ),
        }
    }

    fn completion_item(label: &str) -> lsp_types::CompletionItem {
        lsp_types::CompletionItem {
            label: label.to_string(),
            ..lsp_types::CompletionItem::default()
        }
    }

    fn labels(list: &lsp_types::CompletionList) -> Vec<&str> {
        list.items.iter().map(|item| item.label.as_str()).collect()
    }

    fn text_uri(uri: &str) -> lsp_types::Uri {
        uri.parse().expect("a well-formed test URI")
    }

    fn code_action_params(
        uri: &str,
        position: lsp_types::Position,
        only: Option<&[lsp_types::CodeActionKind]>,
    ) -> CodeActionParams {
        CodeActionParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: text_uri(uri) },
            range: lsp_types::Range::new(position, position),
            context: lsp_types::CodeActionContext {
                diagnostics: Vec::new(),
                only: only.map(<[lsp_types::CodeActionKind]>::to_vec),
                ..Default::default()
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    fn highlight_params(uri: &str, position: lsp_types::Position) -> DocumentHighlightParams {
        DocumentHighlightParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: text_uri(uri) },
                position,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    fn folding_params(uri: &str) -> FoldingRangeParams {
        FoldingRangeParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: text_uri(uri) },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    fn formatting_params(uri: &str) -> DocumentFormattingParams {
        DocumentFormattingParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: text_uri(uri) },
            options: lsp_types::FormattingOptions {
                tab_size: 2,
                insert_spaces: true,
                ..lsp_types::FormattingOptions::default()
            },
            work_done_progress_params: Default::default(),
        }
    }

    fn range_formatting_params(uri: &str) -> DocumentRangeFormattingParams {
        DocumentRangeFormattingParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: text_uri(uri) },
            range: lsp_types::Range::new(
                lsp_types::Position::new(0, 0),
                lsp_types::Position::new(2, 0),
            ),
            options: lsp_types::FormattingOptions {
                tab_size: 2,
                insert_spaces: true,
                ..lsp_types::FormattingOptions::default()
            },
            work_done_progress_params: Default::default(),
        }
    }

    fn symbol_params(uri: &str) -> DocumentSymbolParams {
        DocumentSymbolParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: text_uri(uri) },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    fn definition_params(
        uri: &str,
        position: lsp_types::Position,
    ) -> lsp_types::GotoDefinitionParams {
        lsp_types::GotoDefinitionParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: text_uri(uri) },
                position,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        }
    }

    fn hover_params(uri: &str, position: lsp_types::Position) -> lsp_types::HoverParams {
        lsp_types::HoverParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: text_uri(uri) },
                position,
            },
            work_done_progress_params: Default::default(),
        }
    }

    fn completion_params(uri: &str, position: lsp_types::Position) -> lsp_types::CompletionParams {
        lsp_types::CompletionParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: text_uri(uri) },
                position,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        }
    }

    /// The UTF-16 position just past the `occurrence`-th `needle`.
    fn position_after(text: &str, needle: &str, occurrence: usize) -> lsp_types::Position {
        position_at(text, nth_offset(text, needle, occurrence) + needle.len())
    }

    fn nth_offset(text: &str, needle: &str, occurrence: usize) -> usize {
        if needle.is_empty() {
            return 0;
        }
        let mut search = 0;
        let mut found = 0;
        loop {
            let index = text[search..]
                .find(needle)
                .unwrap_or_else(|| panic!("`{needle}` occurs {occurrence} times in {text:?}"))
                + search;
            if found == occurrence {
                return index;
            }
            found += 1;
            search = index + needle.len();
        }
    }

    /// `offset` as the protocol's UTF-16 line/character position.
    fn position_at(text: &str, offset: usize) -> lsp_types::Position {
        let before = &text[..offset];
        let line_start = before.rfind('\n').map_or(0, |index| index + 1);
        lsp_types::Position {
            line: before.matches('\n').count() as u32,
            character: text[line_start..offset].encode_utf16().count() as u32,
        }
    }
    /// The remaining position capabilities state all four routes once, and the
    /// source-language rule is the same one code actions and highlights use.
    #[test]
    fn the_position_policies_answer_all_four_routes() {
        for policy in [REFERENCES, RENAME, SIGNATURE_HELP] {
            assert_eq!(
                policy.answer(Route::Source(crate::text::LanguageKind::ArkTs)),
                Answer::Source(ClosedBuffer::PublishedInput)
            );
            assert_eq!(
                policy.answer(Route::Other),
                Answer::Source(ClosedBuffer::PublishedInput),
                "an open unclaimed buffer is a source buffer (the host declares ArkTS)"
            );
            assert_eq!(policy.answer(Route::Json), Answer::Nothing);
            assert_eq!(policy.answer(Route::Json5), Answer::Nothing);
        }
    }

    fn reference_params(uri: &str, position: lsp_types::Position) -> ReferenceParams {
        ReferenceParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: text_uri(uri) },
                position,
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: lsp_types::ReferenceContext {
                include_declaration: true,
            },
        }
    }

    fn position_params(
        uri: &str,
        position: lsp_types::Position,
    ) -> lsp_types::TextDocumentPositionParams {
        lsp_types::TextDocumentPositionParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: text_uri(uri) },
            position,
        }
    }

    fn signature_params(uri: &str, position: lsp_types::Position) -> SignatureHelpParams {
        SignatureHelpParams {
            text_document_position_params: position_params(uri, position),
            work_done_progress_params: Default::default(),
            context: None,
        }
    }

    fn rename_params(uri: &str, position: lsp_types::Position, new_name: &str) -> RenameParams {
        RenameParams {
            text_document_position: position_params(uri, position),
            new_name: new_name.to_string(),
            work_done_progress_params: Default::default(),
        }
    }

    /// Success: on a source document the routed entries answer exactly what
    /// their owners answer — the same locations, range, placeholder, help and
    /// edit set.
    #[test]
    fn the_routed_position_queries_equal_their_owners_on_source() {
        let text = "const value = 1;\nconst use = value;\n";
        let snapshot = snapshot_with(&[(SOURCE_URI, text)]);
        let position = position_at(text, text.find("value").expect("declaration"));

        assert_eq!(
            document_references(&snapshot, &reference_params(SOURCE_URI, position), None),
            references::references(&snapshot, SOURCE_URI, position, true)
        );
        assert_eq!(
            document_prepare_rename(&snapshot, &position_params(SOURCE_URI, position)),
            rename::prepare_rename(&snapshot, SOURCE_URI, position)
        );
        assert_eq!(
            format!(
                "{:?}",
                document_rename(
                    &snapshot,
                    &rename_params(SOURCE_URI, position, "renamed"),
                    None
                )
            ),
            format!(
                "{:?}",
                rename::rename(&snapshot, SOURCE_URI, position, "renamed")
            )
        );

        let call = "function pick(value: number) { return value; }\npick(1);\n";
        let snapshot = snapshot_with(&[(SOURCE_URI, call)]);
        let position = position_at(call, call.rfind("pick(1)").expect("call") + 5);
        assert_eq!(
            document_signature_help(&snapshot, &signature_params(SOURCE_URI, position)),
            signature_help::signature_help(&snapshot, SOURCE_URI, position)
        );
    }

    /// A configuration document owns no source position answer: no references,
    /// no rename advertisement, no signature help. Rename's request-level
    /// refusal is the exception and stays identical to the owner's — the
    /// reserved word is `InvalidParams` on every document kind.
    #[test]
    fn a_configuration_document_answers_no_source_position_query() {
        let text = "{ if: 1, foo: bar(1) }\n";
        let snapshot = snapshot_with(&[(JSON5_URI, text)]);
        let position = position_at(text, text.find("if").expect("key"));

        assert!(
            document_references(&snapshot, &reference_params(JSON5_URI, position), None).is_empty()
        );
        assert_eq!(
            document_prepare_rename(&snapshot, &position_params(JSON5_URI, position)),
            None
        );
        assert_eq!(
            document_signature_help(&snapshot, &signature_params(JSON5_URI, position)),
            None
        );
        assert_eq!(
            format!(
                "{:?}",
                document_rename(
                    &snapshot,
                    &rename_params(JSON5_URI, position, "renamed"),
                    None
                )
            ),
            format!(
                "{:?}",
                rename::rename(&snapshot, JSON5_URI, position, "renamed")
            ),
            "a well-formed rename on a configuration document answers nothing"
        );
        assert!(
            matches!(
                document_rename(&snapshot, &rename_params(JSON5_URI, position, "x"), None),
                Err(RenameError::Invalid(_))
            ),
            "the reserved-word refusal is request-level and is not routed away"
        );
    }

    /// An open unclaimed extension is a source buffer, so the `Other` route
    /// still reaches the owner (the host declares ArkTS on open).
    #[test]
    fn an_unclaimed_open_buffer_keeps_its_source_answer() {
        let text = "const value = 1;\nconst use = value;\n";
        let snapshot = snapshot_with(&[(OTHER_URI, text)]);
        let position = position_at(text, text.find("value").expect("declaration"));
        assert_eq!(
            document_references(&snapshot, &reference_params(OTHER_URI, position), None),
            references::references(&snapshot, OTHER_URI, position, true),
            "the unclaimed route is answered by the source owner, not refused"
        );
    }

    /// A closed source document is still published input: the occurrence scan
    /// answers from the frozen table in both buffer states.
    #[test]
    fn a_closed_published_source_keeps_its_occurrence_answer() {
        let snapshot = snapshot_with_closed_published_source();
        let text = "const value: any = 1;\n";
        let position = position_at(text, text.find("value").expect("declaration"));
        assert_eq!(
            document_references(&snapshot, &reference_params(SOURCE_URI, position), None),
            references::references(&snapshot, SOURCE_URI, position, true)
        );
        assert_eq!(
            document_prepare_rename(&snapshot, &position_params(SOURCE_URI, position)),
            rename::prepare_rename(&snapshot, SOURCE_URI, position)
        );
    }

    /// Failure: the routed entry preserves the owner's refusal class, so the
    /// session's `InvalidParams`/`RequestFailed` mapping sees the same error.
    #[test]
    fn a_rename_failure_keeps_its_owner_classification() {
        let text = "export function pick(value: number) { return value; }\n";
        let snapshot = snapshot_with(&[(SOURCE_URI, text)]);
        let position = position_at(text, text.find("pick").expect("declaration"));

        assert!(matches!(
            document_rename(&snapshot, &rename_params(SOURCE_URI, position, "if"), None),
            Err(RenameError::Invalid(_))
        ));
        // The empty project cannot prove the exported symbol is in-file.
        assert!(matches!(
            document_rename(
                &snapshot,
                &rename_params(SOURCE_URI, position, "choose"),
                None
            ),
            Err(RenameError::IncompleteProject(_))
        ));
    }

    /// `completionItem/resolve` has no document route: the item's own envelope
    /// names the document, and an item without one is returned unchanged.
    #[test]
    fn resolving_a_completion_item_is_the_owner_answer() {
        let snapshot = snapshot_with(&[(SOURCE_URI, "const value = 1;\n")]);
        let item = CompletionItem::default();
        assert_eq!(
            resolve_completion_item(&snapshot, &item),
            completion::resolve(&snapshot, item)
        );
    }
}
