//! Document and workspace diagnostics (design §13, §15 M1): the LSP adapter
//! over the protocol-independent check pipeline in [`crate::analysis::check`].
//!
//! Everything protocol-shaped happens here and only here: URI → [`FileId`],
//! byte range → UTF-16 LSP range, and the pull-diagnostics result id. The
//! pipeline itself — stage order, language-mode gates, dedupe and sort — is
//! `analysis::check::diagnostics(snapshot, file_id, CheckProfile::Full)`, the
//! same entry a checker or a batch command calls; this module adds no stage
//! and filters no individual diagnostic.
//!
//! **No rule is appended here**: the unresolved-identifier
//! report (TS 2304) runs inside `analysis::check`'s `Full` profile, the same
//! `analysis::unresolved_names::diagnostics` entry the closed-file `hapx check`
//! consumes, so this adapter only projects the pipeline's result and both answer
//! the same report. The rule's fail-closed envelope and the Full-profile gate
//!  live in the owning module and the pipeline.
//!
//! # What is a diagnostic target
//!
//! One question decides it, and it is asked of the SDK model rather than of a
//! path layout spelled here ([`SdkModel::owns_declaration_file`]):
//!
//! * a **project** document — anything outside the SDK's declaration tree — is
//!   a target: every open buffer and every check target the project load
//!   published is checked with [`CheckProfile::Full`] and its diagnostics are
//!   published;
//! * an **SDK-owned declaration** (a `.d.ts`/`.d.ets` under the SDK's
//!   declaration subroot) is a **read-only analysis input**, never a target.
//!   Its parse, its symbols and its members are still built and indexed — the
//!   loader publishes it, definition/hover/completion/references answer from
//!   it, and the read-only rename policy refuses to edit it — but the pull
//!   report for it is empty.
//!
//! The two are not the same claim as "the SDK file is clean". SDK declarations
//! are generated and immutable, so a diagnostic anchored in one is not
//! actionable for the developer and is not this server's to publish; the
//! parser is *separately* required to understand the legal declaration syntax
//! the SDK really uses (`tests/resolution/sdk_declarations.rs`, and the real-SDK
//! gate in `tests/process/real_sdk_e2e.rs` measures the SDK's own parser diagnostics to
//! zero). Silencing an SDK path without fixing the parser behind it would hide
//! a real defect, which is exactly why the parser evidence is asserted
//! independently of the publication policy.
//!
//! # The three diagnostic entry points, and what each owns
//!
//! | Entry | Scope | Source | Bounds |
//! | --- | --- | --- | --- |
//! | `textDocument/diagnostic` | one document | the open overlay (or a published input) | one document |
//! | `workspace/diagnostic` | the project | the load's check-target enumeration ∩ published inputs, plus open buffers outside it | plan, worker set, one response, streaming |
//! | `hapx check` | the project | the same enumeration, over its own `CheckSession` host and budget | its own budget and schedule |
//!
//! All three run the **same** pipeline entry
//! ([`crate::analysis::check::diagnostics`]) and stamp the **same** strategy
//! revision ([`CHECK_STRATEGY_REVISION`]); none of them re-implements a stage or
//! a rule. They differ in *who owns the loading*: the LSP server loads at
//! `initialize`, on `arkts/reloadProject`, on a watcher batch, and in
//! `workspace/diagnostic`'s one bounded prepare step per revision — never in a
//! compute — while `hapx check` owns its own bounded load and re-enumerates on
//! every run. The module section *Project workspace diagnostics* below states
//! the workspace report's bounds and the one completeness rule it is presented
//! under.
//!
//! # Result ids
//!
//! Every report still carries a **stable result id** and answers `Unchanged` to
//! a repeat request, so the protocol is unchanged: a client that pulls twice
//! does one comparison and no analysis. Two build properties are part of the
//! id's digest — [`DIAGNOSTIC_POLICY_REVISION`] (which documents this server
//! *publishes* diagnostics for) and [`CHECK_STRATEGY_REVISION`] (which stages
//! and rules produced them) — precisely so that a client holding a result id
//! from a server whose policy or strategy differed is answered with a full
//! report instead of `Unchanged`, which is what lets an editor clear stale
//! diagnostics instead of keeping them forever. Both namespaces also carry the
//! report's resource half: the document id folds in the content identity of the
//! resource diagnostics ([`crate::features::resource::resource_diagnostics`]),
//! and the workspace namespace adds the report's completeness marker
//! ([`workspace_result_id`]), so a partial report is never cached under a whole
//! one's id and a resource declaration moving under unmoved ETS text invalidates
//! the ids of both entries.
//!
//! [`FileId`]: crate::base_db::FileId
//! [`SdkModel::owns_declaration_file`]: crate::resolution::sdk::SdkModel::owns_declaration_file

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use super::config::document_kind;
use super::lsp_projection::to_lsp_range;
use crate::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use crate::analysis::diagnostics::{Diagnostic, DiagnosticCode};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::syntax::{LanguageMode, SyntaxFeature};
use crate::text::document::Document;
use crate::text::{DocumentKind, path_to_uri, uri_to_path};
use sha2::{Digest, Sha256};

/// Which diagnostic **policy** a result id was produced under, folded into the
/// digest (see [`result_id_for`]).
///
/// Bump this whenever the set of documents this server publishes diagnostics
/// for, or the stages it runs, changes — not when a rule's wording changes
/// (that is an SDK/checker change and moves the id through its own inputs).
/// Its two jobs are to keep two builds' ids from colliding across an upgrade
/// and to document, in one string, the policy the current numbers describe.
/// The value below states both publication facts the module docs make: SDK
/// declarations are not diagnostic targets, and the unresolved identifier
/// report (TS 2304, ) is part of the shared pipeline this edge
/// publishes — so a client holding an id from a server that ran neither rule is
/// never answered `Unchanged` with a stale report. The rule's move from this
/// edge into the pipeline did not change the LSP document set (the edge already
/// ran it), so the value stays; the pipeline's own revision moved instead
/// ([`CHECK_STRATEGY_REVISION`]).
const DIAGNOSTIC_POLICY_REVISION: &str =
    "sdk-declarations-are-not-diagnostic-targets+unresolved-name-report+reference-rule-identity-v2";

/// One target's full report, before any `previous`-id comparison.
///
/// See [`target_report`] for what "target" means and when it is `None`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TargetReport {
    /// The stable current digest ([`result_id_for`]): the analysis identity of
    /// the file, shared by both diagnostic entries and stable across processes.
    pub result_id: String,
    /// The **document-namespace** id of this same report: the analysis identity
    /// with the resource half's content identity folded in.
    ///
    /// The resource identity is a digest of the resource diagnostics this
    /// report publishes ([`crate::features::resource::resource_diagnostics`]):
    /// a pure function of the frozen inputs, so it is stable across processes,
    /// and it moves exactly when the resource half of the report moves. It is
    /// deliberately *not* the resource index's build counter
    /// ([`ResourceIndex::revision`]), which is process-local and would move the
    /// id on every restart.
    ///
    /// The **workspace namespace** is keyed by *this* id plus its completeness
    /// marker ([`workspace_result_id`]), so a workspace id carries the same
    /// resource signal: one report, cached under both names.
    pub document_id: String,
    /// The LSP diagnostics, empty for a clean file **and** for an SDK-owned
    /// declaration (whose diagnostics are never published).
    pub items: Vec<lsp_types::Diagnostic>,
}

/// Compute the full diagnostic set for `uri`. Returns `(result_id, diags)`.
///
/// `previous_result_id` is compared against the current stable digest:
/// when equal, `result_id` is `None` and diags are empty, signalling an
/// "unchanged" report to the server (design §13).
///
/// The URI is answered whenever the snapshot can project it — an open
/// document or a **closed** file the preload published as an input (see
/// [`target_report`]). `(None, empty)` means the snapshot holds no text or
/// parse config for the URI at all, or that the client's id is current.
pub fn document_diagnostics(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    previous_result_id: Option<&str>,
) -> (Option<String>, Vec<lsp_types::Diagnostic>) {
    document_diagnostics_with_profile(snapshot, uri, previous_result_id, CheckProfile::Full)
}

/// [`document_diagnostics`] under an explicit check profile.
///
/// A **detached** session (a workspace with no project manifest) runs
/// [`CheckProfile::SyntaxOnly`]: every stage past lexical/syntax decides from a
/// project context this session never observed — the module set, the package
/// set, the SDK's ambient surface — so running it would report "cannot find
/// module", "cannot find name" and type mismatches as *deterministic* findings
/// about code whose context is merely absent. Refusing those stages is the
/// suppression the issue asks for; the alternative (running them and filtering
/// by code afterwards) both costs the same work and cannot prove the filtered
/// set is complete.
///
/// The profile is part of the result id
/// ([`result_id_for_profile`]), so a client that cached a report the session
/// can no longer produce is answered with a full one rather than `Unchanged`.
pub fn document_diagnostics_with_profile(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    previous_result_id: Option<&str>,
    profile: CheckProfile,
) -> (Option<String>, Vec<lsp_types::Diagnostic>) {
    let Some(report) = target_report(snapshot, uri, profile) else {
        return (None, Vec::new());
    };
    if previous_result_id == Some(report.document_id.as_str()) {
        return (None, Vec::new());
    }
    (Some(report.document_id), report.items)
}

/// One diagnostic target's full report, before any `previous`-id comparison.
///
/// A **target** is one file the server publishes diagnostics for: an open
/// buffer, or a closed file the preload published as an input. `None` means
/// the snapshot cannot answer for the URI at all — no text or no parse config,
/// because the file was never published (an unreadable target, a budget stop)
/// or was withdrawn. That is deliberately not the same answer as an empty
/// report: "I could not read this file" and "this file is clean" must not
/// collapse into one protocol value (module docs, *What is a diagnostic
/// target*).
///
/// An **SDK-owned declaration** answers `Some` with an empty item list: the
/// report exists (the client may cache it and the id still tracks the file)
/// but the server publishes no diagnostic for it. See [`is_sdk_owned_document`].
pub(crate) fn target_report(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    profile: CheckProfile,
) -> Option<TargetReport> {
    let preferred;
    let snapshot = if snapshot.document(uri).is_some()
        && uri_to_path(uri)
            .and_then(|path| snapshot.document_by_path(&path))
            .is_some_and(|document| document.uri() != uri)
    {
        preferred = snapshot.clone().with_document_uri(Some(uri));
        &preferred
    } else {
        snapshot
    };
    let file_id = snapshot.file_id(uri)?;
    // The two inputs every downstream answer needs. Asking for them first is
    // what makes `None` mean "cannot answer" rather than "answered empty".
    snapshot.text(file_id)?;
    snapshot.parse_config(file_id)?;
    let result_id = result_id_for_profile(snapshot, uri, profile)?;
    // The projection of the target's own text: the open overlay when the client
    // has the buffer open, otherwise a `Document` built from the frozen
    // published input. Neither arm reads the filesystem.
    let mut items = if is_sdk_owned_document(snapshot, uri) {
        Vec::new()
    } else {
        let owned;
        let document: &Document = match snapshot.document(uri) {
            Some(document) => document,
            None => {
                owned = snapshot.input_document(uri)?;
                &owned
            }
        };
        let diagnostics = internal_diagnostics_at(snapshot, file_id, uri, profile);
        let parsed = snapshot.parse_uri(uri);
        let resources = snapshot.config().sys_table.consistent_resources.clone();
        diagnostics
            .into_iter()
            .map(|diagnostic| {
                let mut lsp = to_lsp_diagnostic(document, &diagnostic);
                if let Some(parsed) = parsed.as_deref() {
                    crate::features::diagnostic_quickfix::attach_ets_lint_data(
                        uri,
                        document,
                        &parsed.output,
                        &resources,
                        &diagnostic,
                        &mut lsp,
                    );
                }
                lsp
            })
            .collect()
    };
    // The resource half belongs to *this* report, not to one of its callers
    // `textDocument/diagnostic` and `workspace/diagnostic` build
    // every file through this one constructor, so a client that alternates the
    // two entries caches one report per file instead of two. The workspace entry
    // used to omit these items entirely, and a workspace pull could then present
    // a clean file that still has resource errors.
    //
    // The **content identity** of that half is folded into the id below, so a
    // resource declaration changing on disk invalidates the report even though
    // the ETS text did not move — while a rebuild that changed nothing this
    // report publishes leaves every id exactly where it was.
    let (resource_items, resource_identity) =
        crate::features::resource::resource_diagnostics(snapshot, uri);
    items.extend(resource_items);
    // Cross-file name proofs can change the published items while the
    // target's own analysis identity stays fixed. Both pull entries consume
    // this content identity, so neither can retain an obsolete `Unchanged`.
    let content =
        serde_json::to_vec(&items).expect("LSP diagnostics contain only JSON serializable fields");
    let content_identity = digest(&[&content]);
    let document_id = format!("{result_id}-r{resource_identity}-d{content_identity}");
    Some(TargetReport {
        result_id,
        document_id,
        items,
    })
}

// ---------------------------------------------------------------------------
// Project workspace diagnostics
// ---------------------------------------------------------------------------
//
// `workspace/diagnostic` used to enumerate the editor's open buffers. It now
// answers for the project's **check targets** — the enumeration the preload
// already published as inputs — plus any open buffer outside that enumeration,
// under hard bounds and with an honest completeness statement.
//
// # Where the targets come from
//
// The plan is built from the check-target list a project load enumerated
// ([`crate::analysis::loader::ProjectLoad::targets`], retained by the server's
// state owner) intersected with the snapshot's **published inputs**. The query
// path never walks the disk: a target the load did not publish is skipped and
// counted, and a target the snapshot cannot project is not answered at all.
// That is the same source `hapx check` enumerates (`check::session`), so the
// two consumers agree on what a "project file" is.
//
// # Bounds, streaming and honesty
//
// Nothing here aggregates an unbounded JSON value:
//
// * [`MAX_WORKSPACE_TARGETS`] caps the plan (the queue);
// * [`MAX_WORKSPACE_REPORT_ITEMS`] caps one protocol message — a partial
//   result chunk or the final response;
// * [`WORKSPACE_WORKERS`] caps the worker set;
// * and when the plan does not fit one message, the excess is streamed through
//   [`WorkspaceSink::chunk`] (a `$/progress` partial result) rather than folded
//   into one response. A pull whose client provided no partial-result token is
//   answered with the first bounded chunk and its report is marked
//   **incomplete**, never presented as whole.
//
// [`WorkspaceCompleteness`] is the single rule that decides whether the report
// may be called complete. It mirrors [`crate::analysis::snapshot::InputCompleteness`]
// (directory/budget/watcher truncation) plus the SDK-ambient axis and the two
// bounds this module adds, and it is stated in one place so the work-done
// message, the caller's summary and the tests cannot disagree.

/// The **strategy revision** of the shared check pipeline
/// ([`crate::analysis::check::CHECK_STRATEGY_REVISION`]).
///
/// One value for both consumers: this adapter folds it into every pull result
/// id, so a client holding an id from a build with a different strategy is
/// answered with a full report; the project checker stamps it into its report
/// for the same reason.
pub(crate) use crate::analysis::check::CHECK_STRATEGY_REVISION;

/// Hard cap on the number of check targets one workspace pull plans. The plan
/// **is** the queue: no work item is ever created outside it, so this is the
/// queue's upper bound.
pub const MAX_WORKSPACE_TARGETS: usize = 2048;

/// Hard cap on the document reports one protocol message carries — a
/// `$/progress` partial-result chunk or the final response. A plan larger than
/// this is streamed in chunks and never folded into one JSON value.
pub const MAX_WORKSPACE_REPORT_ITEMS: usize = 200;

/// The fixed worker set one workspace report is checked with. Small on purpose:
/// a pull runs while the editor waits, and past a handful of workers the
/// parse-bound work stops scaling.
pub const WORKSPACE_WORKERS: usize = 4;

/// The bounds one workspace pull runs under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WorkspaceLimits {
    pub max_targets: usize,
    pub max_report_items: usize,
    pub workers: usize,
    /// How deep each target is checked: a session serving a
    /// project passes [`CheckProfile::Full`], a detached one
    /// [`CheckProfile::SyntaxOnly`], so the open buffers a detached session does
    /// check are not reported with the context-missing false positives a
    /// project-only analysis would emit. A depth bound like the counts above,
    /// which is why it lives here rather than as another argument.
    pub profile: CheckProfile,
}

impl Default for WorkspaceLimits {
    fn default() -> WorkspaceLimits {
        WorkspaceLimits {
            max_targets: MAX_WORKSPACE_TARGETS,
            max_report_items: MAX_WORKSPACE_REPORT_ITEMS,
            workers: WORKSPACE_WORKERS,
            profile: CheckProfile::Full,
        }
    }
}

/// Why a target is in the plan: the report id and the version field differ,
/// and the SDK-owned case is the publication policy's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkspaceTargetKind {
    /// A source file the project's check-target enumeration named.
    Project,
    /// An open buffer the enumeration did not name — a file the editor opened
    /// from outside the source roots, or one loaded after the last enumeration.
    Open,
    /// An SDK-owned declaration the client opened: reported **empty**, with no
    /// diagnostic published (module docs, *What is a diagnostic target*).
    SdkDeclaration,
}

/// One file a workspace pull reports on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkspaceTarget {
    /// The URI the snapshot keys this file by (an open buffer keeps the
    /// client's own spelling).
    pub uri: String,
    pub path: PathBuf,
    pub kind: WorkspaceTargetKind,
}

/// The plan one workspace pull runs: the bounded, URI-ordered target list plus
/// the targets that were deliberately left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WorkspacePlan {
    /// The targets, sorted by URI (stable across runs and machines).
    pub targets: Vec<WorkspaceTarget>,
    /// Enumerated check targets the snapshot could not project: no published
    /// text or parse config (an unreadable file, a budget stop). **Not** clean
    /// — a target here was not checked.
    pub unpublished: Vec<PathBuf>,
    /// Enumerated paths a different pipeline owns (a `.json`/`.json5`
    /// configuration buffer). Never a diagnostics target of this pipeline.
    pub not_source: Vec<PathBuf>,
    /// How many check targets the loader enumerated.
    pub enumerated: usize,
    /// [`MAX_WORKSPACE_TARGETS`] cut the plan short, or the load itself was
    /// truncated.
    pub truncated: bool,
}

impl WorkspacePlan {
    /// Whether the plan covers every enumerated check target.
    pub fn is_complete(&self, snapshot: &AnalysisSnapshot) -> bool {
        snapshot.project_inputs_complete()
            && !self.truncated
            && self.unpublished.is_empty()
            && self
                .targets
                .iter()
                .filter(|t| t.kind == WorkspaceTargetKind::Project)
                .count()
                == self.enumerated.saturating_sub(self.not_source.len())
    }
}

/// The single completeness rule a workspace report is presented under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceCompleteness {
    /// Check targets the loader enumerated for this report.
    pub enumerated: usize,
    /// Targets the plan checked.
    pub planned: usize,
    /// Targets whose report was produced. Structurally equal to `planned`; a
    /// difference means a target the plan accepted could not be answered.
    pub checked: usize,
    /// Enumerated targets with no published text or parse config.
    pub unpublished: usize,
    /// The plan bound cut the target list.
    pub plan_truncated: bool,
    /// [`crate::analysis::snapshot::InputCompleteness::is_complete`] for the
    /// snapshot the report was computed from: directory/budget/watcher.
    pub input_complete: bool,
    /// The SDK's ambient declaration surface was published completely. An
    /// unresolved ambient name may be *unknown* rather than absent otherwise.
    pub sdk_ambient_complete: bool,
    /// The report did not fit one response and the client provided no
    /// partial-result token, so the tail was dropped.
    pub response_truncated: bool,
}

impl WorkspaceCompleteness {
    /// Whether the report may be presented as a whole-project statement.
    pub fn is_complete(&self) -> bool {
        self.input_complete
            && self.sdk_ambient_complete
            && !self.plan_truncated
            && !self.response_truncated
            && self.unpublished == 0
            && self.checked == self.planned
    }

    /// The honesty statement a caller publishes: one sentence naming the
    /// report's scope and, when it is not whole, every axis that is not.
    pub fn summary(&self) -> String {
        if self.is_complete() {
            return format!(
                "workspace diagnostics: complete, {} of {} project files checked",
                self.checked, self.enumerated
            );
        }
        let mut reasons: Vec<String> = Vec::new();
        if !self.input_complete {
            reasons.push(
                "the project input table is incomplete (a budget stop, an unreadable path, or a \
                 degraded watcher)"
                    .to_string(),
            );
        }
        if !self.sdk_ambient_complete {
            reasons.push("the SDK's ambient declaration surface is incomplete".to_string());
        }
        if self.plan_truncated {
            reasons.push(format!(
                "only the first {} of {enumerated} check targets were planned",
                self.planned,
                enumerated = self.enumerated
            ));
        }
        if self.unpublished > 0 {
            reasons.push(format!(
                "{} enumerated target(s) have no published input",
                self.unpublished
            ));
        }
        if self.checked != self.planned {
            reasons.push(format!(
                "{} of {} planned targets could not be answered",
                self.planned - self.checked,
                self.planned
            ));
        }
        if self.response_truncated {
            reasons.push(format!(
                "the report exceeded one response and no partial-result token was provided, so \
                 only the first {MAX_WORKSPACE_REPORT_ITEMS} reports were sent"
            ));
        }
        format!(
            "workspace diagnostics: partial, {} of {} project files checked ({})",
            self.checked,
            self.enumerated,
            reasons.join("; ")
        )
    }
}

/// Bounded progress a workspace pull reports through
/// [`WorkspaceSink::progress`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WorkspaceProgress {
    /// The plan is known: `total` targets are about to be checked.
    Begin { total: usize },
    /// `checked` of `total` targets are done.
    Report { checked: usize, total: usize },
    /// Exactly once, including for a cancelled pull. `message` is the honest
    /// scope statement ([`WorkspaceCompleteness::summary`]).
    End { message: String },
}

/// The consumer of one workspace pull's streamed output.
///
/// The feature layer owns *what* is streamed and in which order; the caller
/// owns *how* (the protocol's `$/progress` notifications). A sink that does
/// nothing is legal — a client with no progress and no partial-result token
/// gets the single bounded final response.
pub(crate) trait WorkspaceSink {
    fn progress(&mut self, progress: WorkspaceProgress);

    /// One bounded chunk of document reports, in URI order. Only called for
    /// the chunks that must be streamed as partial results (every chunk but
    /// the last); the last chunk is returned by [`workspace_report`].
    fn chunk(&mut self, reports: Vec<lsp_types::WorkspaceDocumentDiagnosticReport>);
}

/// What one workspace pull produced.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceOutcome {
    /// The tail of the report: the final response's items. At most
    /// `limits.max_report_items`.
    pub reports: Vec<lsp_types::WorkspaceDocumentDiagnosticReport>,
    pub completeness: WorkspaceCompleteness,
    /// How many reports were streamed through [`WorkspaceSink::chunk`].
    pub streamed: usize,
    /// The client cancelled the pull; `reports` is empty.
    pub cancelled: bool,
}

/// A do-nothing sink: the shape a caller without progress or partial-result
/// support passes.
pub(crate) struct NoWorkspaceSink;

impl WorkspaceSink for NoWorkspaceSink {
    fn progress(&mut self, _progress: WorkspaceProgress) {}

    fn chunk(&mut self, _reports: Vec<lsp_types::WorkspaceDocumentDiagnosticReport>) {}
}

/// Build the plan one workspace pull runs (see the module section docs).
///
/// `project_targets` is the last project load's check-target enumeration, in
/// the loader's normalized path order. Open buffers outside it are added. The
/// result is sorted by URI, so two pulls over the same state report in the same
/// order whatever order the workers finished in.
pub(crate) fn workspace_plan(
    snapshot: &AnalysisSnapshot,
    project_targets: &[PathBuf],
    limits: WorkspaceLimits,
) -> WorkspacePlan {
    let mut plan = WorkspacePlan {
        enumerated: project_targets.len(),
        truncated: project_targets.len() > limits.max_targets,
        ..WorkspacePlan::default()
    };
    // Keyed by URI, so the traversal order cannot reach the report and a
    // duplicate spelling collapses to one target.
    let mut by_uri: BTreeMap<String, WorkspaceTarget> = BTreeMap::new();
    for path in project_targets.iter().take(limits.max_targets) {
        // The URI an open buffer is keyed by wins over the canonical spelling:
        // the report and the document pull must name one identity (see
        // `AnalysisSnapshot::file_id_for_path`).
        let uri = match snapshot.document_by_path(path) {
            Some(document) => document.uri().to_string(),
            None => path_to_uri(path),
        };
        if is_sdk_owned_document(snapshot, &uri) {
            by_uri.insert(
                uri.clone(),
                WorkspaceTarget {
                    uri,
                    path: path.clone(),
                    kind: WorkspaceTargetKind::SdkDeclaration,
                },
            );
            continue;
        }
        if !matches!(document_kind(&uri), DocumentKind::Source(_)) {
            plan.not_source.push(path.clone());
            continue;
        }
        if snapshot.file_id_for_path(path).is_none() {
            plan.unpublished.push(path.clone());
            continue;
        }
        by_uri.insert(
            uri.clone(),
            WorkspaceTarget {
                uri,
                path: path.clone(),
                kind: WorkspaceTargetKind::Project,
            },
        );
    }
    // Open buffers the enumeration did not name. A configuration buffer is the
    // configuration pipeline's and is left out here, exactly as before.
    for document in snapshot.documents() {
        let uri = document.uri().to_string();
        if by_uri.contains_key(&uri) {
            continue;
        }
        if !matches!(document_kind(&uri), DocumentKind::Source(_)) {
            continue;
        }
        let Some(path) = uri_to_path(&uri) else {
            continue;
        };
        let kind = if is_sdk_owned_document(snapshot, &uri) {
            WorkspaceTargetKind::SdkDeclaration
        } else {
            WorkspaceTargetKind::Open
        };
        by_uri.insert(uri.clone(), WorkspaceTarget { uri, path, kind });
    }
    let mut targets: Vec<WorkspaceTarget> = by_uri.into_values().collect();
    if targets.len() > limits.max_targets {
        targets.truncate(limits.max_targets);
        plan.truncated = true;
    }
    plan.targets = targets;
    plan
}

/// Check every target of `plan` and report under `limits`, streaming chunks
/// through `sink` and stopping when `is_cancelled` answers `true`.
///
/// This is the whole workspace pull: one bounded plan, a fixed worker set, a
/// cancellation check before every claimed target and before every chunk, and
/// stable URI ordering in the output. It reads only the snapshot — see the
/// module section docs.
///
/// `limits` carries the check profile every target is checked at:
/// see [`WorkspaceLimits::profile`] for why a detached session passes
/// [`CheckProfile::SyntaxOnly`].
pub(crate) fn workspace_report<F>(
    snapshot: &AnalysisSnapshot,
    plan: &WorkspacePlan,
    previous: &[(String, String)],
    limits: WorkspaceLimits,
    streaming: bool,
    sink: &mut dyn WorkspaceSink,
    is_cancelled: &F,
) -> WorkspaceOutcome
where
    F: Fn() -> bool + Sync,
{
    let total = plan.targets.len();
    let previous: HashMap<&str, &str> = previous
        .iter()
        .map(|(uri, id)| (uri.as_str(), id.as_str()))
        .collect();
    // The completeness the per-file ids are keyed under. The response bound is
    // not part of it here: a report whose *content* is incomplete must not be
    // cached under the id a complete one would use, and "content" is decided by
    // the plan and the snapshot, not by how the items are streamed.
    let content_complete = plan.is_complete(snapshot) && snapshot.sdk_ambient_complete();
    sink.progress(WorkspaceProgress::Begin { total });

    let mut cancelled = false;
    let answers = if total == 0 {
        Vec::new()
    } else {
        check_targets(
            snapshot,
            &plan.targets,
            limits.profile,
            limits.workers,
            is_cancelled,
            &mut cancelled,
        )
    };
    let checked = answers.iter().filter(|answer| answer.is_some()).count();

    // Chunking. A cancelled pull streams nothing: its answer is an error, and
    // the caller still receives the `End` reason below.
    let mut chunks: Vec<Vec<lsp_types::WorkspaceDocumentDiagnosticReport>> = Vec::new();
    if !cancelled {
        let mut chunk: Vec<lsp_types::WorkspaceDocumentDiagnosticReport> = Vec::new();
        for (target, answer) in plan.targets.iter().zip(answers.iter()) {
            let Some(report) = answer else {
                continue;
            };
            let version = snapshot
                .document(&target.uri)
                .map(|document| i64::from(document.version()));
            match target_item(
                target,
                report,
                previous.get(target.uri.as_str()).copied(),
                version,
                content_complete,
            ) {
                Some(item) => chunk.push(item),
                None => continue,
            }
            if chunk.len() >= limits.max_report_items.max(1) {
                chunks.push(std::mem::take(&mut chunk));
            }
        }
        if !chunk.is_empty() {
            chunks.push(chunk);
        }
    }

    // A plan that fits one message is answered in full. A larger one streams
    // every chunk but the last through the sink; the tail is the response.
    let mut streamed = 0usize;
    let mut response_truncated = false;
    let reports = if cancelled {
        Vec::new()
    } else if chunks.len() <= 1 {
        chunks.pop().unwrap_or_default()
    } else if streaming {
        // The last chunk is the final response; everything before it streams.
        let last = chunks.pop().unwrap_or_default();
        for chunk in chunks {
            streamed += chunk.len();
            sink.chunk(chunk);
            sink.progress(WorkspaceProgress::Report {
                checked: streamed.min(total),
                total,
            });
        }
        last
    } else {
        // No partial-result token: the caller cannot stream, so the response is
        // the first bounded chunk and the report says the tail was dropped.
        response_truncated = true;
        chunks.remove(0)
    };

    let completeness = WorkspaceCompleteness {
        enumerated: plan.enumerated,
        planned: total,
        checked,
        unpublished: plan.unpublished.len(),
        plan_truncated: plan.truncated,
        input_complete: snapshot.project_inputs_complete(),
        sdk_ambient_complete: snapshot.sdk_ambient_complete(),
        response_truncated,
    };
    sink.progress(WorkspaceProgress::End {
        message: if cancelled {
            format!("workspace diagnostics: cancelled after {checked} of {total} planned targets")
        } else {
            completeness.summary()
        },
    });
    WorkspaceOutcome {
        reports,
        completeness,
        streamed,
        cancelled,
    }
}

/// One whole workspace pull over `project_targets`, with no progress sink and
/// no partial-result token: the convenience entry the feature-level tests and
/// the query-path IO probes drive.
///
/// It is deliberately the *same* pipeline the server runs
/// ([`workspace_plan`] then [`workspace_report`]); it exists so a caller that
/// wants the answer and nothing else does not have to assemble the two stages
/// itself.
///
/// It checks at [`CheckProfile::Full`] — the depth of a session that serves a
/// project, which is every caller of this convenience entry — while the server
/// passes its own session profile to [`workspace_report`] (a detached session
/// passes [`CheckProfile::SyntaxOnly`], ).
pub fn workspace_report_once(
    snapshot: &AnalysisSnapshot,
    project_targets: &[PathBuf],
    previous: &[(String, String)],
) -> WorkspaceOutcome {
    let limits = WorkspaceLimits::default();
    let plan = workspace_plan(snapshot, project_targets, limits);
    let mut sink = NoWorkspaceSink;
    let never_cancelled = || false;
    workspace_report(
        snapshot,
        &plan,
        previous,
        limits,
        false,
        &mut sink,
        &never_cancelled,
    )
}

/// Check every target on a fixed worker set of at most `workers` threads, in
/// plan order.
///
/// The bound is structural: the set is `min(workers, targets)` wide and no
/// wider, and each target is claimed exactly once from an atomic ticket, so the
/// worker order never reaches the report (the caller re-orders by the plan).
/// A worker that sees `is_cancelled` stops claiming, and so does the whole set;
/// `cancelled` reports whether the stop was the client's cancellation rather
/// than a thread the OS refused. `profile` is the depth each target is checked
/// at, threaded straight to [`target_report`].
fn check_targets<F>(
    snapshot: &AnalysisSnapshot,
    targets: &[WorkspaceTarget],
    profile: CheckProfile,
    workers: usize,
    is_cancelled: &F,
    cancelled: &mut bool,
) -> Vec<Option<TargetReport>>
where
    F: Fn() -> bool + Sync,
{
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let count = targets.len();
    let mut answers: Vec<Option<TargetReport>> = (0..count).map(|_| None).collect();
    if count == 0 {
        return answers;
    }
    // The queue is the plan itself: every ticket is drawn once, and no work
    // item exists outside `0..count`.
    let bound = workers.clamp(1, count);
    let next = AtomicUsize::new(0);
    let stop = AtomicBool::new(false);
    let collected: Mutex<Vec<(usize, TargetReport)>> = Mutex::new(Vec::new());
    {
        let next = &next;
        let stop = &stop;
        let collected = &collected;
        std::thread::scope(|scope| {
            for _ in 0..bound {
                let spawned = std::thread::Builder::new().spawn_scoped(scope, move || {
                    loop {
                        if stop.load(Ordering::SeqCst) || is_cancelled() {
                            stop.store(true, Ordering::SeqCst);
                            return;
                        }
                        let index = next.fetch_add(1, Ordering::SeqCst);
                        let Some(target) = targets.get(index) else {
                            return;
                        };
                        let Some(report) = target_report(snapshot, &target.uri, profile) else {
                            continue;
                        };
                        collected
                            .lock()
                            .expect("workspace answer buffer")
                            .push((index, report));
                    }
                });
                // A refused thread is not a silent shortfall: the set is
                // smaller than asked, which the caller observes as unanswered
                // targets and therefore as an incomplete report.
                if spawned.is_err() {
                    stop.store(true, Ordering::SeqCst);
                }
            }
        });
    }
    *cancelled = stop.load(Ordering::SeqCst) && is_cancelled();
    let collected = std::mem::take(&mut *collected.lock().expect("workspace answer buffer"));
    for (index, report) in collected {
        if let Some(slot) = answers.get_mut(index) {
            *slot = Some(report);
        }
    }
    answers
}

/// One target's protocol report: `Unchanged` for a client-held current id, a
/// full report otherwise. `None` when the URI cannot be parsed into a protocol
/// URI (unreachable for a plan built from snapshot identities).
fn target_item(
    target: &WorkspaceTarget,
    report: &TargetReport,
    previous: Option<&str>,
    version: Option<i64>,
    content_complete: bool,
) -> Option<lsp_types::WorkspaceDocumentDiagnosticReport> {
    let uri: lsp_types::Uri = target.uri.parse().ok()?;
    let result_id = workspace_result_id(&report.document_id, content_complete);
    if previous_names_this_report(previous, report, content_complete) {
        return Some(lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(
            lsp_types::WorkspaceUnchangedDocumentDiagnosticReport {
                uri,
                version,
                unchanged_document_diagnostic_report:
                    lsp_types::UnchangedDocumentDiagnosticReport { result_id },
            },
        ));
    }
    Some(lsp_types::WorkspaceDocumentDiagnosticReport::Full(
        lsp_types::WorkspaceFullDocumentDiagnosticReport {
            uri,
            version,
            full_document_diagnostic_report: lsp_types::FullDocumentDiagnosticReport {
                result_id: Some(result_id),
                items: report.items.clone(),
            },
        },
    ))
}

/// Whether the client's previous id names exactly the report this pull would
/// send, at exactly this completeness.
///
/// The workspace-namespace id always matches. The **document**-namespace id
/// ([`TargetReport::document_id`], which already folds the resource half's
/// content identity) also matches — the two entries build the file through the
/// same constructor, so the items are literally the same report —
/// but only while the project table is whole: under an incomplete table the
/// workspace statement is narrower than the document one, and answering it
/// `Unchanged` would present a partial scope as the report the client holds.
/// The response still carries the workspace-namespace id, so the client's next
/// workspace pull converges on the id it just stored.
///
/// Both ids are derived from the *same* current report, so neither can accept a
/// client id that names a report whose resource half differed (the stale
/// `-wc` a resource-declaration change used to leave valid): the resource
/// signal is inside the document id that the workspace id is built from.
fn previous_names_this_report(
    previous: Option<&str>,
    report: &TargetReport,
    content_complete: bool,
) -> bool {
    previous.is_some_and(|previous| {
        previous == workspace_result_id(&report.document_id, content_complete)
            || (content_complete && previous == report.document_id)
    })
}

/// The workspace-namespace result id of one target.
///
/// It is the document-namespace id plus a **completeness marker**: a report
/// produced while the project table was incomplete must not be answered
/// `Unchanged` once the table is whole, so the two ids differ and the client
/// earns a fresh full report. The namespace is separate from
/// `textDocument/diagnostic`'s on purpose — the two report shapes carry
/// different scopes — but because its input is the document id it carries the
/// same analysis identity **and** the same resource content identity, which is
/// what makes a workspace id a proof about the whole report rather than about
/// its ArkTS half alone.
pub(crate) fn workspace_result_id(document_result_id: &str, content_complete: bool) -> String {
    let marker = if content_complete { 'c' } else { 'p' };
    format!("{document_result_id}-w{marker}")
}

/// Internal diagnostics for `uri`: the full pipeline
/// ([`CheckProfile::Full`]) for the open document at that URI, finalized
/// (deduped and stably sorted).
///
/// Empty when the URI is not an open document — the LSP-facing contract this
/// entry has always had, because only a document carries the versioned text
/// the pull report projects. A *closed* file that the snapshot holds as a
/// published input is diagnosable through
/// [`analysis::check::diagnostics`](crate::analysis::check::diagnostics)
/// instead; this wrapper is not the place to change that (its callers compare
/// against editor documents).
///
/// Empty, too, for an **SDK-owned declaration**
/// ([`is_sdk_owned_document`]): such a file is a read-only analysis input, not
/// a diagnostic target (module docs). The document itself is untouched — it
/// stays open, parsed, indexed and queryable — so the emptiness is about
/// publication, not about analysis.
pub fn internal_diagnostics(snapshot: &AnalysisSnapshot, uri: &str) -> Vec<Diagnostic> {
    let Some(file_id) = snapshot.file_id(uri) else {
        return Vec::new();
    };
    if snapshot.document_by_id(file_id).is_none() {
        return Vec::new();
    }
    internal_diagnostics_at(snapshot, file_id, uri, CheckProfile::Full)
}

/// The shared stage entry behind [`internal_diagnostics`] and
/// the full pipeline for one file the snapshot can project.
///
/// Empty when the snapshot holds no text or parse config for `file_id` (an
/// interned-but-never-published file), or when the file is an SDK-owned
/// declaration, whose diagnostics are never published — see the module docs.
/// This is the one place the target gates are applied, so the document pull and
/// the workspace pull cannot disagree about them.
///
/// It adds no rule: every diagnostic in the answer comes from
/// [`crate::analysis::check::diagnostics`], including the unresolved identifier
/// report (TS 2304), which the pipeline runs under the `Full` profile (issues
/// /). The SDK-owned gate stays here because it is a publication policy,
/// not a provable-absence condition the analysis layer can decide.
fn internal_diagnostics_at(
    snapshot: &AnalysisSnapshot,
    file_id: crate::base_db::FileId,
    uri: &str,
    profile: CheckProfile,
) -> Vec<Diagnostic> {
    if snapshot.text(file_id).is_none() || snapshot.parse_config(file_id).is_none() {
        return Vec::new();
    }
    if is_sdk_owned_document(snapshot, uri) {
        return Vec::new();
    }
    check_diagnostics(snapshot, file_id, profile)
}

/// Whether the document at `uri` is a declaration the **SDK** owns, i.e. one
/// of the read-only inputs the SDK model indexes rather than a file this
/// project owns.
///
/// The decision is [`SdkModel::owns_declaration_file`]'s, asked over the URI's
/// decoded path: no feature-layer path layout, no extension-only test (a
/// `.d.ts` in the project's own source tree is the project's and keeps its
/// diagnostics), and no filesystem access — the model recorded both spellings
/// of its declaration subroot when it was built, so a request stays IO-free and
/// the read budget is untouched.
///
/// [`SdkModel::owns_declaration_file`]: crate::resolution::sdk::SdkModel::owns_declaration_file
pub fn is_sdk_owned_document(snapshot: &AnalysisSnapshot, uri: &str) -> bool {
    uri_to_path(uri).is_some_and(|path| snapshot.sdk.owns_declaration_file(&path))
}

/// Convert an internal diagnostic into an LSP diagnostic.
///
/// Rules with reference checker identities keep their public codes and sources
/// so editor suppressions and quick fixes keyed on those identities can match.
pub fn to_lsp_diagnostic(doc: &Document, diag: &Diagnostic) -> lsp_types::Diagnostic {
    lsp_types::Diagnostic {
        range: to_lsp_range(doc, diag.range),
        severity: Some(diag.severity.into()),
        code: Some(match diag.code {
            DiagnosticCode::SdkExceptionUnhandled => {
                lsp_types::NumberOrString::String("addTryCatch".to_owned())
            }
            DiagnosticCode::SdkAsyncExceptionUnhandled => {
                lsp_types::NumberOrString::String("addAsyncCatch".to_owned())
            }
            DiagnosticCode::ArkUiInvalidInitOfList => {
                lsp_types::NumberOrString::String("invalidInitOfList".to_owned())
            }
            DiagnosticCode::ArkUiEntryStructExported => {
                lsp_types::NumberOrString::String("entryStructNoExport".to_owned())
            }
            DiagnosticCode::ArkUiColorConsistent => {
                lsp_types::NumberOrString::String("colorConsistentWarning".to_owned())
            }
            DiagnosticCode::ArkUiVpAndPxSize => {
                lsp_types::NumberOrString::String("vpAndPxSizeWarning".to_owned())
            }
            DiagnosticCode::ArkUiVpSize => {
                lsp_types::NumberOrString::String("vpSizeWarning".to_owned())
            }
            DiagnosticCode::ArkUiNoNonUISyntax => {
                lsp_types::NumberOrString::String("noNonUISyntax".to_owned())
            }
            DiagnosticCode::ArkUiDisallowDecoratorInEntry => {
                lsp_types::NumberOrString::String("disallowDecoratorInEntry".to_owned())
            }
            DiagnosticCode::ArkUiPropertyTypeNoAny => {
                lsp_types::NumberOrString::String("propertyTypeNoAny".to_owned())
            }
            _ => lsp_types::NumberOrString::Number(diag.code.number() as i32),
        }),
        source: Some(
            match diag.code {
                DiagnosticCode::SdkExceptionUnhandled
                | DiagnosticCode::SdkAsyncExceptionUnhandled
                | DiagnosticCode::ArkUiInvalidInitOfList
                | DiagnosticCode::ArkUiEntryStructExported
                | DiagnosticCode::ArkUiColorConsistent
                | DiagnosticCode::ArkUiVpAndPxSize
                | DiagnosticCode::ArkUiVpSize
                | DiagnosticCode::ArkUiNoNonUISyntax
                | DiagnosticCode::ArkUiDisallowDecoratorInEntry
                | DiagnosticCode::ArkUiPropertyTypeNoAny => "etsLint",
                DiagnosticCode::DeclarationUnusedImport
                | DiagnosticCode::DeclarationUnusedParameter
                | DiagnosticCode::DeclarationUnusedMember
                | DiagnosticCode::DeclarationUnusedLocal
                | DiagnosticCode::ApplicabilityCanIUse
                | DiagnosticCode::SdkDeprecated
                | DiagnosticCode::PermissionNotDeclared => "tsCheck",
                _ => "arkts",
            }
            .to_owned(),
        ),
        message: diag.message.clone(),
        data: reference_checker_data(diag.code),
        ..lsp_types::Diagnostic::default()
    }
}

/// The `data` tag the reference checker attaches to a diagnostic it owns.
///
/// `tsserver` publishes the code again as `data` for the two applicability
/// codes, and a symbol-class string for the unused/deprecated declaration
/// codes; editor quick fixes and suppressions key on that tag, so a diagnostic
/// that carries only `code` does not compare equal to the reference answer even
/// when range, message, severity and source already agree. The tags are the
/// reference's own spellings (`depreciatedSymbol` included).
fn reference_checker_data(code: DiagnosticCode) -> Option<serde_json::Value> {
    match code {
        DiagnosticCode::ApplicabilityCanIUse => Some(serde_json::Value::from(28057u32)),
        DiagnosticCode::PermissionNotDeclared => Some(serde_json::Value::from(28079u32)),
        DiagnosticCode::DeclarationUnusedImport
        | DiagnosticCode::DeclarationUnusedParameter
        | DiagnosticCode::DeclarationUnusedMember
        | DiagnosticCode::DeclarationUnusedLocal => Some(serde_json::Value::from("unusedSymbol")),
        DiagnosticCode::SdkDeprecated => Some(serde_json::Value::from("depreciatedSymbol")),
        _ => None,
    }
}

/// Stable digest for a target's diagnostics: sha256 over its per-file
/// revision, document version/text, file-scoped project inputs, SDK identity,
/// the shared [`CHECK_STRATEGY_REVISION`], and — for the documents the
/// API-gated ArkUI rules apply to — the SDK-derived compile level (see the
/// branch below).
/// Unrelated file changes do not invalidate this id. No timestamps (design
/// §13).
///
/// `None` when the snapshot cannot project the URI at all: no identity, no
/// published text or parse config (a file the preload never read, or one it
/// withdrew). An **open** document and a **closed** published input take the
/// same path; the open overlay's version and text win when both exist, exactly
/// like every other snapshot query.
///
/// [`DIAGNOSTIC_POLICY_REVISION`] and [`CHECK_STRATEGY_REVISION`] are the two
/// inputs of the digest that are properties of this build rather than of the
/// document: a *policy* or *strategy* change invalidates every cached report,
/// so a client that kept a result id across a server upgrade is answered with
/// a full report instead of `Unchanged` (module docs, *Result ids*).
pub fn result_id_for(snapshot: &AnalysisSnapshot, uri: &str) -> Option<String> {
    result_id_for_profile(snapshot, uri, CheckProfile::Full)
}

/// [`result_id_for`] under an explicit check profile.
///
/// The profile is part of the digest for the same reason the policy and the
/// strategy revision are: it is a property of *how this session answers*, not of
/// the document. A client that cached the full pipeline's report must not be
/// told `Unchanged` by a session that now answers syntax-only, or it would keep
/// publishing diagnostics this server no longer stands behind.
pub fn result_id_for_profile(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    profile: CheckProfile,
) -> Option<String> {
    let file_id = snapshot.file_id(uri)?;
    // The open overlay wins; the published input answers behind it. Only a
    // file with neither (an interned-but-never-published id) has no id.
    let path = uri_to_path(uri)?;
    let (version, text) = match snapshot.document_by_id(file_id) {
        Some(document) => (document.version(), document.text().to_string()),
        None => (0, snapshot.text(file_id)?.to_string()),
    };
    // The per-file revision: the open overlay's own counter when the client has
    // the buffer open, otherwise the published input's transaction revision.
    // Both name "how new is this file's text", which is what the digest needs;
    // an input the load never published has neither and takes the `?` below.
    let revision = match snapshot.file_revision(file_id) {
        Some(revision) => revision,
        None => snapshot.input_revision(&path)?,
    }
    .to_le_bytes();
    let version = version.to_le_bytes();
    let parse_config = snapshot.parse_config(file_id)?;
    let language_mode = [match parse_config.language_mode {
        LanguageMode::ArkTs => 0,
        LanguageMode::TypeScript => 1,
        LanguageMode::JavaScript => 2,
        LanguageMode::EtsStatic => 3,
    }];
    let api_level = parse_config.api_level.unwrap_or(u32::MAX).to_le_bytes();
    let syntax_features = parse_config.features.bits().to_le_bytes();
    // The SDK-derived rule option is an input of the API-gated ArkUI rules
    // (7011/7013/7014/7016), and those run for ArkTS documents with the ArkUI
    // DSL feature only — the same gate `analysis::check::diagnostics` uses for
    // the stage. Only such a document therefore carries the level in its
    // fingerprint: a TypeScript/JavaScript (or feature-off) document's
    // diagnostics cannot depend on it, so an SDK-metadata change must not
    // invalidate its result id.
    let compile_sdk_level = if parse_config.language_mode == LanguageMode::ArkTs
        && parse_config.supports(SyntaxFeature::ArkUiDsl)
    {
        snapshot
            .sdk
            .compile_sdk_level()
            .unwrap_or(u32::MAX)
            .to_le_bytes()
    } else {
        u32::MAX.to_le_bytes()
    };
    let project_fingerprint = snapshot.project.diagnostic_fingerprint_for(&path);
    // The API-applicability report depends on the selected
    // product's three SDK levels, bundle type, runtime OS, device set and
    // compiler options — none of which the per-file project fingerprint
    // carries. The context id hashes exactly those facts (plus the SDK and
    // capability generations), so a product/target/device/bundle switch
    // withdraws the previous report instead of answering `Unchanged`.
    let applicability_identity = crate::analysis::applicability::context_for_path(
        snapshot,
        &path,
        &hapx_project::config::SelectionRequest::default(),
    )
    .map(|context| context.id().as_str().to_owned())
    .unwrap_or_default();
    let profile_marker = [profile.marker()];
    Some(digest(&[
        DIAGNOSTIC_POLICY_REVISION.as_bytes(),
        CHECK_STRATEGY_REVISION.as_bytes(),
        &profile_marker,
        &revision,
        &version,
        text.as_bytes(),
        project_fingerprint.as_bytes(),
        applicability_identity.as_bytes(),
        snapshot.sdk.identity().as_bytes(),
        &language_mode,
        &api_level,
        &syntax_features,
        &compile_sdk_level,
    ]))
}

/// The id recipe's one hash: each part followed by a `0xff` separator, so no
/// part can forge a boundary with the next (the byte is not valid UTF-8).
///
/// Shared with the resource projection
/// ([`crate::features::resource::resource_diagnostics`]), which hashes the
/// resource half's published content into the identity the document id folds
/// in, so every result-id recipe separates its fields the same way.
pub(crate) fn digest(parts: &[&[u8]]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part);
        hasher.update([0xff]);
    }
    let out = hasher.finalize();
    out.iter().map(|b| format!("{b:02x}")).collect()
}

/// The stage helpers the pipeline in [`crate::analysis::check`] runs, still
/// reachable under their historical `features::diagnostics::stages` path.
/// They are re-exports, not wrappers: there is one implementation, in the
/// analysis layer, and no second copy here.
pub use crate::analysis::check::stages;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    use crate::analysis::diagnostics::{DiagnosticCode, Severity};
    use crate::analysis::host::AnalysisHost;
    use crate::base_db::{SourceRootConfig, SourceRootId};
    use crate::project::{ProjectModel, SdkVersions};
    use crate::resolution::SdkModel;
    use crate::syntax::SyntaxFeature;
    use crate::syntax::ast::{Item, ItemKind, Module};
    use crate::syntax::error::SyntaxErrorKind;
    use crate::text::TextRange;

    #[test]
    fn lexical_diagnostic_maps_byte_range_to_utf16_and_preserves_contract() {
        let text = "const value = 1;\r\nlet \u{1f980} = 2;";
        let document = Document::new("file:///workspace/project/a.ets", 1, text);
        // The caret entry's lexer is the crate's only lex of a document; the
        // lexical error it reports is what the pipeline's first stage sees.
        let lexical_error = crate::features::caret::Lexer::new()
            .lexed(&document)
            .errors
            .iter()
            .find(|error| error.kind == Some(SyntaxErrorKind::LexInvalidCharacter))
            .cloned()
            .expect("the crab emoji is not a valid identifier");
        let diagnostic = stages::syntax_diagnostics(&[lexical_error]);
        let lsp = to_lsp_diagnostic(&document, &diagnostic[0]);

        assert_eq!(
            lsp.range,
            lsp_types::Range {
                start: lsp_types::Position {
                    line: 1,
                    character: 4,
                },
                end: lsp_types::Position {
                    line: 1,
                    character: 6,
                },
            },
            "the four-byte emoji occupies two UTF-16 code units"
        );
        assert_eq!(lsp.code, Some(lsp_types::NumberOrString::Number(1127)));
        assert_eq!(lsp.severity, Some(lsp_types::DiagnosticSeverity::ERROR));
        assert_eq!(lsp.source.as_deref(), Some("arkts"));
        assert_eq!(lsp.message, "Invalid character.");
    }

    #[test]
    fn unused_members_keep_the_typescript_check_source() {
        let document = Document::new(
            "file:///workspace/project/page.ets",
            1,
            "class Page { private value = 0; }\n",
        );
        let diagnostic = Diagnostic::new(
            DiagnosticCode::DeclarationUnusedMember,
            Severity::Warning,
            TextRange::new(20u32.into(), 25u32.into()),
            "'value' is declared but its value is never read.".to_owned(),
        );
        let lsp = to_lsp_diagnostic(&document, &diagnostic);
        assert_eq!(lsp.code, Some(lsp_types::NumberOrString::Number(6133)));
        assert_eq!(lsp.severity, Some(lsp_types::DiagnosticSeverity::WARNING));
        assert_eq!(lsp.source.as_deref(), Some("tsCheck"));
        assert_eq!(lsp.data, Some(serde_json::Value::from("unusedSymbol")));
    }

    #[test]
    fn reference_checker_data_tags_match_the_published_symbol_class() {
        let document = Document::new(
            "file:///workspace/project/page.ets",
            1,
            "const value = 1;\n",
        );
        let cases = [
            (
                DiagnosticCode::ApplicabilityCanIUse,
                serde_json::Value::from(28057u32),
            ),
            (
                DiagnosticCode::PermissionNotDeclared,
                serde_json::Value::from(28079u32),
            ),
            (
                DiagnosticCode::DeclarationUnusedLocal,
                serde_json::Value::from("unusedSymbol"),
            ),
            (
                DiagnosticCode::SdkDeprecated,
                serde_json::Value::from("depreciatedSymbol"),
            ),
        ];
        for (code, expected) in cases {
            let diagnostic = Diagnostic::new(
                code,
                Severity::Warning,
                TextRange::new(0u32.into(), 5u32.into()),
                "message".to_owned(),
            );
            let lsp = to_lsp_diagnostic(&document, &diagnostic);
            assert_eq!(lsp.data, Some(expected), "{code:?}");
        }
        // A checker code the reference does not tag keeps `data` absent.
        let untagged = Diagnostic::new(
            DiagnosticCode::DeclarationDuplicateName,
            Severity::Warning,
            TextRange::new(0u32.into(), 5u32.into()),
            "message".to_owned(),
        );
        assert_eq!(to_lsp_diagnostic(&document, &untagged).data, None);
    }

    #[test]
    fn list_initialization_uses_the_etslint_wire_identity() {
        let document = Document::new("file:///workspace/project/page.ets", 1, "List() {}\n");
        let diagnostic = Diagnostic::new(
            DiagnosticCode::ArkUiInvalidInitOfList,
            Severity::Warning,
            TextRange::new(0u32.into(), 4u32.into()),
            "You are advised to initialize the width and height attributes of the List component.",
        );
        let lsp = to_lsp_diagnostic(&document, &diagnostic);
        assert_eq!(
            lsp.code,
            Some(lsp_types::NumberOrString::String(
                "invalidInitOfList".to_owned()
            ))
        );
        assert_eq!(lsp.source.as_deref(), Some("etsLint"));
        assert_eq!(diagnostic.code.number(), 7017);
    }

    #[test]
    fn etslint_families_use_the_reference_wire_identities() {
        let document = Document::new("file:///workspace/project/page.ets", 1, "x");
        for (diagnostic_code, wire_code) in [
            (
                DiagnosticCode::ArkUiColorConsistent,
                "colorConsistentWarning",
            ),
            (DiagnosticCode::ArkUiVpAndPxSize, "vpAndPxSizeWarning"),
            (DiagnosticCode::ArkUiVpSize, "vpSizeWarning"),
            (DiagnosticCode::ArkUiNoNonUISyntax, "noNonUISyntax"),
            (
                DiagnosticCode::ArkUiDisallowDecoratorInEntry,
                "disallowDecoratorInEntry",
            ),
            (DiagnosticCode::ArkUiPropertyTypeNoAny, "propertyTypeNoAny"),
        ] {
            let diagnostic = Diagnostic::new(
                diagnostic_code,
                Severity::Warning,
                TextRange::new(0u32.into(), 1u32.into()),
                "message",
            );
            let lsp = to_lsp_diagnostic(&document, &diagnostic);
            assert_eq!(
                lsp.code,
                Some(lsp_types::NumberOrString::String(wire_code.to_owned()))
            );
            assert_eq!(lsp.source.as_deref(), Some("etsLint"));
        }
    }

    #[test]
    fn exported_entry_struct_warns_at_the_decorator_from_api_ten() {
        let source =
            "@Entry({ routeName: 'page' })\n@Component\nexport struct Page { build() {} }\n";
        let parsed = crate::syntax::parse(source);
        let document = Document::new("file:///workspace/project/page.ets", 1, source);
        let rule = DiagnosticCode::ArkUiEntryStructExported;
        assert!(
            stages::arkui_diagnostics(&parsed.module, source, None)
                .iter()
                .all(|item| item.code != rule),
            "an unknown SDK level keeps the API-gated rule silent"
        );
        assert!(
            stages::arkui_diagnostics(&parsed.module, source, Some(9))
                .iter()
                .all(|item| item.code != rule)
        );
        let diagnostics = stages::arkui_diagnostics(&parsed.module, source, Some(10));
        let diagnostic = diagnostics.iter().find(|item| item.code == rule).unwrap();
        assert_eq!(diagnostic.range, parsed.module.items[0].decorators[0].range);
        let lsp = to_lsp_diagnostic(&document, diagnostic);
        assert_eq!(
            lsp.code,
            Some(lsp_types::NumberOrString::String(
                "entryStructNoExport".to_owned()
            ))
        );
        assert_eq!(lsp.source.as_deref(), Some("etsLint"));
        assert_eq!(lsp.severity, Some(lsp_types::DiagnosticSeverity::WARNING));

        let source = "@Entry @Component struct Page { build() {} }\nexport { Page };\n";
        let parsed = crate::syntax::parse(source);
        assert!(
            stages::arkui_diagnostics(&parsed.module, source, Some(10))
                .iter()
                .all(|item| item.code != rule)
        );
    }

    #[test]
    fn restriction_scan_flags_annotations_generics_and_unions() {
        let text = "const a: any = 1;\nlet b: unknown = 2;\nconst c: Array<any> = [];\nconst u: string | any = '';\n";
        // One item per line so spans are known precisely.
        let lines: Vec<&str> = text.lines().collect();
        let mut items = Vec::new();
        let mut offset = 0usize;
        for line in lines {
            let start = offset as u32;
            let end = (offset + line.len()) as u32;
            items.push(Item {
                kind: ItemKind::Const,
                name: Some("x".to_string()),
                name_range: Some(TextRange::new(start.into(), (start + 1).into())),
                range: TextRange::new(start.into(), end.into()),
                body_range: None,
                is_export: false,
                decorators: Vec::new(),
                members: Vec::new(),
                import_names: Vec::new(),
                export_names: Vec::new(),
                module_specifier: None,
                signature: None,
            });
            offset += line.len() + 1; // +1 for the newline
        }
        let module = Module {
            items,
            ..Module::empty()
        };
        let diagnostics = stages::restriction_diagnostics(&module, text);
        let wants = [
            DiagnosticCode::RestrictionExplicitAny,
            DiagnosticCode::RestrictionUnknownType,
            DiagnosticCode::RestrictionExplicitAny,
            DiagnosticCode::RestrictionExplicitAny,
        ];
        assert_eq!(
            diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code)
                .collect::<Vec<_>>(),
            wants
        );
        // The first report is anchored on the `any` token itself.
        assert_eq!(
            u32::from(diagnostics[0].range.start()),
            text.find("any").expect("any token") as u32
        );
    }

    #[test]
    fn restriction_scan_skips_strings_templates_and_comments() {
        let text = "const s = \"text: any\";\nconst t = `hi: unknown`;\n// const u: unknown = 1;\nconst ok: number = 3;\n";
        let lines: Vec<&str> = text.lines().collect();
        let mut items = Vec::new();
        let mut offset = 0usize;
        for line in lines {
            let start = offset as u32;
            let end = (offset + line.len()) as u32;
            items.push(Item {
                kind: ItemKind::Const,
                name: Some("x".to_string()),
                name_range: Some(TextRange::new(start.into(), (start + 1).into())),
                range: TextRange::new(start.into(), end.into()),
                body_range: None,
                is_export: false,
                decorators: Vec::new(),
                members: Vec::new(),
                import_names: Vec::new(),
                export_names: Vec::new(),
                module_specifier: None,
                signature: None,
            });
            offset += line.len() + 1;
        }
        let module = Module {
            items,
            ..Module::empty()
        };
        let diagnostics = stages::restriction_diagnostics(&module, text);
        assert!(diagnostics.is_empty(), "got {diagnostics:?}");
    }

    #[test]
    fn restriction_scan_ignores_non_type_identifiers() {
        let text =
            "const anyValue = 5;\nconst other = anyValue;\nfunction call(any) { return any; }\n";
        let lines: Vec<&str> = text.lines().collect();
        let mut items = Vec::new();
        let mut offset = 0usize;
        for line in lines {
            let start = offset as u32;
            let end = (offset + line.len()) as u32;
            items.push(Item {
                kind: ItemKind::Const,
                name: Some("x".to_string()),
                name_range: Some(TextRange::new(start.into(), (start + 1).into())),
                range: TextRange::new(start.into(), end.into()),
                body_range: None,
                is_export: false,
                decorators: Vec::new(),
                members: Vec::new(),
                import_names: Vec::new(),
                export_names: Vec::new(),
                module_specifier: None,
                signature: None,
            });
            offset += line.len() + 1;
        }
        let module = Module {
            items,
            ..Module::empty()
        };
        let diagnostics = stages::restriction_diagnostics(&module, text);
        assert!(diagnostics.is_empty(), "got {diagnostics:?}");
    }

    #[test]
    fn arkui_flags_missing_build_and_entry_outside_component() {
        fn struct_item(decorators: &[&str], name_range: (u32, u32), members: Vec<Item>) -> Item {
            Item {
                kind: ItemKind::Struct,
                name: Some("S".to_string()),
                name_range: Some(TextRange::new(name_range.0.into(), name_range.1.into())),
                range: TextRange::new(0u32.into(), 100u32.into()),
                body_range: Some(TextRange::new(30u32.into(), 90u32.into())),
                is_export: false,
                decorators: decorators
                    .iter()
                    .map(|name| Decorator {
                        name: name.to_string(),
                        range: TextRange::new(0u32.into(), 1u32.into()),
                    })
                    .collect(),
                members,
                import_names: Vec::new(),
                export_names: Vec::new(),
                module_specifier: None,
                signature: None,
            }
        }

        /// A struct whose only member is a `build()` method.
        fn with_build() -> Item {
            Item {
                kind: ItemKind::Function,
                name: Some("build".to_string()),
                name_range: Some(TextRange::new(40u32.into(), 45u32.into())),
                range: TextRange::new(35u32.into(), 60u32.into()),
                body_range: Some(TextRange::new(50u32.into(), 60u32.into())),
                is_export: false,
                decorators: Vec::new(),
                members: Vec::new(),
                import_names: Vec::new(),
                export_names: Vec::new(),
                module_specifier: None,
                signature: None,
            }
        }

        use crate::syntax::ast::Decorator;

        let module = Module {
            items: vec![
                struct_item(&["Component"], (20, 21), vec![]),
                struct_item(&["Entry"], (30, 31), vec![]),
                struct_item(&["Component"], (40, 41), vec![with_build()]),
                struct_item(&["Component"], (50, 51), vec![with_build()]),
            ],
            ..Module::empty()
        };
        let diagnostics = stages::arkui_diagnostics(&module, "", None);
        assert_eq!(
            diagnostics
                .iter()
                .map(|diagnostic| diagnostic.code)
                .collect::<Vec<_>>(),
            [
                // `requireBuildFunction` is about every struct, so both the
                // `@Component` struct and the `@Entry`-only struct report it.
                DiagnosticCode::ArkUiStructMissingBuild,
                DiagnosticCode::ArkUiStructMissingBuild,
                DiagnosticCode::ArkUiMainStructMissingDecorators,
            ]
        );
        assert_eq!(
            u32::from(diagnostics[0].range.start()),
            20,
            "missing build is anchored on the struct name"
        );
        assert_eq!(
            u32::from(diagnostics[1].range.start()),
            30,
            "the @Entry-only struct misses its build too"
        );
        assert_eq!(
            u32::from(diagnostics[2].range.start()),
            30,
            "the decorator warning is anchored on the struct name"
        );
    }

    /// The file-scoped duplicate-`@Entry` rule fires on **every** `@Entry`
    /// decorator once the file has more than one (DevEco `etsLint` probe:
    /// `entry_duplicate_on_struct`, `entry_two_structs`, and the same-line
    /// form all report `duplicateEntry` on both decorator spans).
    #[test]
    fn arkui_duplicate_entry_fires_on_every_entry_decorator() {
        use crate::syntax::ast::Decorator;

        fn component_struct(name_range: (u32, u32), decorators: &[(&str, u32, u32)]) -> Item {
            let build = Item {
                kind: ItemKind::Function,
                name: Some("build".to_string()),
                name_range: Some(TextRange::new(70u32.into(), 75u32.into())),
                range: TextRange::new(65u32.into(), 90u32.into()),
                body_range: Some(TextRange::new(80u32.into(), 90u32.into())),
                is_export: false,
                decorators: Vec::new(),
                members: Vec::new(),
                import_names: Vec::new(),
                export_names: Vec::new(),
                module_specifier: None,
                signature: None,
            };
            Item {
                kind: ItemKind::Struct,
                name: Some("S".to_string()),
                name_range: Some(TextRange::new(name_range.0.into(), name_range.1.into())),
                range: TextRange::new(0u32.into(), 100u32.into()),
                body_range: Some(TextRange::new(60u32.into(), 95u32.into())),
                is_export: false,
                decorators: decorators
                    .iter()
                    .map(|(name, start, end)| Decorator {
                        name: (*name).to_string(),
                        range: TextRange::new((*start).into(), (*end).into()),
                    })
                    .collect(),
                members: vec![build],
                import_names: Vec::new(),
                export_names: Vec::new(),
                module_specifier: None,
                signature: None,
            }
        }

        let module = Module {
            items: vec![
                component_struct((20, 21), &[("Entry", 0, 6), ("Component", 7, 17)]),
                component_struct((30, 31), &[("Entry", 40, 46), ("Component", 47, 57)]),
            ],
            ..Module::empty()
        };
        let diagnostics = stages::arkui_diagnostics(&module, "", None);
        assert_eq!(
            diagnostics
                .iter()
                .map(|diagnostic| (diagnostic.code, u32::from(diagnostic.range.start())))
                .collect::<Vec<_>>(),
            [
                (DiagnosticCode::ArkUiDuplicateEntry, 0),
                (DiagnosticCode::ArkUiDuplicateEntry, 40),
            ],
            "both @Entry decorators are anchored, in source order"
        );
    }

    #[test]
    fn arkts_only_diagnostics_follow_the_open_document_language() {
        fn project() -> Arc<ProjectModel> {
            Arc::new(ProjectModel {
                effective: Default::default(),
                root: PathBuf::from("/workspace/project"),
                workspace_uri: "file:///workspace/project".to_string(),
                modules: Vec::new(),
                products: Vec::new(),
                sdk: SdkVersions::default(),
                issues: Vec::new(),
                config_digest: "language-mode-test".to_string(),
            })
        }

        fn codes_for(document: Document, project: Arc<ProjectModel>) -> Vec<DiagnosticCode> {
            let uri = document.uri().to_string();
            let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
            host.open(document);
            internal_diagnostics(&host.snapshot(), &uri)
                .into_iter()
                .map(|diagnostic| diagnostic.code)
                .collect()
        }

        let source = "const unsafeValue: any = 1;\n@Entry\nstruct Page {}\n";
        let arkts_codes = codes_for(
            Document::from_lsp("file:///workspace/project/page.ets", "arkts", 1, source),
            project(),
        );
        assert!(
            arkts_codes.contains(&DiagnosticCode::RestrictionExplicitAny),
            "ArkTS must run restriction diagnostics; got {arkts_codes:?}"
        );
        assert!(
            arkts_codes.contains(&DiagnosticCode::ArkUiMainStructMissingDecorators),
            "ArkTS must run ArkUI diagnostics; got {arkts_codes:?}"
        );

        for language_id in ["typescript", "javascript"] {
            let codes = codes_for(
                Document::from_lsp("file:///workspace/project/page.ets", language_id, 1, source),
                project(),
            );
            assert!(
                codes.iter().all(|code| {
                    !matches!(
                        code,
                        DiagnosticCode::RestrictionExplicitAny
                            | DiagnosticCode::RestrictionUnknownType
                            | DiagnosticCode::ArkUiStructMissingBuild
                            | DiagnosticCode::ArkUiMainStructMissingDecorators
                    )
                }),
                "{language_id} must skip ArkTS restriction and ArkUI stages; got {codes:?}"
            );
        }
    }

    #[test]
    fn result_id_is_stable_within_snapshot_and_sensitive_to_inputs() {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "config-v1".to_string(),
        });
        let uri = "file:///workspace/project/a.ets";
        let mut host = AnalysisHost::new(project.clone(), Arc::new(SdkModel::empty()));
        host.open(Document::new(uri, 3, "text"));
        let snapshot = host.snapshot();
        let id = result_id_for(&snapshot, uri).expect("open document has an id");
        assert_eq!(result_id_for(&snapshot, uri).as_deref(), Some(id.as_str()));

        // Text change (same version from the host's perspective after a new
        // snapshot) changes the id.
        host.change(
            uri,
            4,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "other".to_string(),
            }],
        )
        .unwrap();
        let changed = host.snapshot();
        let changed_id = result_id_for(&changed, uri).expect("id");
        assert_ne!(changed_id, id);

        // Missing document -> None.
        assert_eq!(
            result_id_for(&snapshot, "file:///workspace/project/missing.ets"),
            None
        );
    }

    /// An SDK root directory with a `<root>/default/sdk-pkg.json` writer: the
    /// same directory can be re-labelled with another API level, so two models
    /// differ in the metadata only — not in the root identity the digest also
    /// carries.
    fn sdk_root_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temporary SDK root");
        std::fs::create_dir_all(dir.path().join("default")).expect("SDK default directory");
        dir
    }

    fn sdk_model_at(dir: &tempfile::TempDir, level: u32) -> SdkModel {
        std::fs::write(
            dir.path().join("default").join("sdk-pkg.json"),
            format!(
                "{{\"meta\":{{\"version\":\"1.0.0\"}},\"data\":\
                 {{\"apiVersion\":\"{level}\",\"platformVersion\":\"5.0.0\"}}}}"
            ),
        )
        .expect("sdk-pkg.json");
        let model = SdkModel::new(dir.path().to_path_buf());
        assert_eq!(model.compile_sdk_level(), Some(level));
        model
    }

    /// The SDK-derived `compile_sdk_level` is a diagnostics input: it selects
    /// the `struct-missing-decorator` branch (7011 from API 12, 7014 below),
    /// so a different level must produce a different result id — and the id
    /// must only follow the rules, never drift between identical queries. The
    /// file-level half (an unrelated document edit leaves this id alone) is
    /// locked by `unrelated_file_change_does_not_invalidate_result_id`.
    #[test]
    fn result_id_is_sensitive_to_the_sdk_compile_level() {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "sdk-compile-level".to_string(),
        });
        let uri = "file:///workspace/project/a.ets";
        let source = "struct Index {\n  build() {\n  }\n}\n";

        // The id plus the code numbers the same snapshot publishes, so the test
        // proves the id moved *because* the SDK-gated rules moved.
        let probe = |sdk: SdkModel| -> (String, Vec<u32>) {
            let mut host = AnalysisHost::new(project.clone(), Arc::new(sdk));
            host.open(Document::new(uri, 1, source));
            let snapshot = host.snapshot();
            let id = result_id_for(&snapshot, uri).expect("open document has an id");
            assert_eq!(
                result_id_for(&snapshot, uri).as_deref(),
                Some(id.as_str()),
                "repeated queries answer the same id"
            );
            let codes = internal_diagnostics(&snapshot, uri)
                .into_iter()
                .map(|diagnostic| diagnostic.code.number())
                .collect();
            (id, codes)
        };

        let sdk_dir = sdk_root_dir();
        let (id11, codes11) = probe(sdk_model_at(&sdk_dir, 11));
        let (id12, codes12) = probe(sdk_model_at(&sdk_dir, 12));
        let (id_unknown, codes_unknown) = probe(SdkModel::empty());

        assert!(codes11.contains(&7014) && !codes11.contains(&7011));
        assert!(codes12.contains(&7011) && !codes12.contains(&7014));
        assert!(
            !codes_unknown.contains(&7011) && !codes_unknown.contains(&7014),
            "an unknown level keeps every API-gated rule silent: {codes_unknown:?}"
        );
        assert_ne!(id11, id12, "the API gate input is part of the fingerprint");
        assert_ne!(id11, id_unknown);
        assert_ne!(id12, id_unknown);

        // A TypeScript document never runs the ArkUI stage, so its diagnostics
        // cannot depend on the level: the same SDK-metadata change must leave
        // its id alone (only the documents the input can affect are
        // invalidated).
        let ts_uri = "file:///workspace/project/a.ts";
        let ts_id = |sdk: SdkModel| -> String {
            let mut host = AnalysisHost::new(project.clone(), Arc::new(sdk));
            host.open(Document::new(ts_uri, 1, "const a = 1;\n"));
            result_id_for(&host.snapshot(), ts_uri).expect("open document has an id")
        };
        assert_eq!(
            ts_id(sdk_model_at(&sdk_dir, 11)),
            ts_id(sdk_model_at(&sdk_dir, 12)),
            "a non-ArkTS document's id ignores the SDK compile level"
        );
    }

    #[test]
    fn source_root_config_changes_only_affected_result_ids() {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "source-root-config".to_string(),
        });
        let uri_a = "file:///workspace/project/a.ets";
        let uri_b = "file:///workspace/project/b.ets";
        let root_a = SourceRootId::from_raw(1);
        let root_b = SourceRootId::from_raw(2);
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.open(Document::new(uri_a, 1, "struct A {}"));
        host.open(Document::new(uri_b, 1, "struct B {}"));
        host.set_file_source_root(uri_a, root_a);
        host.set_file_source_root(uri_b, root_b);
        host.set_source_root_config(root_a, SourceRootConfig::arkts());
        host.set_source_root_config(root_b, SourceRootConfig::arkts());
        let before = host.snapshot();
        let id_a = result_id_for(&before, uri_a).expect("a result id");
        let id_b = result_id_for(&before, uri_b).expect("b result id");

        host.set_source_root_config(
            root_a,
            SourceRootConfig {
                api_level: Some(12),
                syntax_features: SourceRootConfig::arkts()
                    .syntax_features
                    .without(SyntaxFeature::StructDeclaration),
                ..SourceRootConfig::arkts()
            },
        );
        let after = host.snapshot();

        assert_ne!(result_id_for(&after, uri_a).as_deref(), Some(id_a.as_str()));
        assert_eq!(result_id_for(&after, uri_b).as_deref(), Some(id_b.as_str()));
        assert!(
            internal_diagnostics(&after, uri_a)
                .iter()
                .any(|diagnostic| diagnostic.code == DiagnosticCode::SyntaxUnexpectedToken)
        );
        assert!(
            internal_diagnostics(&after, uri_b)
                .iter()
                .all(|diagnostic| diagnostic.code != DiagnosticCode::SyntaxUnexpectedToken)
        );
    }

    #[test]
    fn unrelated_file_change_does_not_invalidate_result_id() {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "config-v1".to_string(),
        });
        let uri_a = "file:///workspace/project/a.ets";
        let uri_b = "file:///workspace/project/b.ets";
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.open(Document::new(uri_a, 1, "const a = 1;"));
        let before = host.snapshot();
        let id_a = result_id_for(&before, uri_a).expect("a result id");

        host.open(Document::new(uri_b, 1, "const b = 1;"));
        host.change(
            uri_b,
            2,
            &[lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "const b = 2;".to_string(),
            }],
        )
        .unwrap();
        let after = host.snapshot();

        assert!(after.revision > before.revision, "global state did change");
        assert_eq!(result_id_for(&after, uri_a).as_deref(), Some(id_a.as_str()));
        assert_ne!(
            result_id_for(&after, uri_b),
            result_id_for(&before, uri_b),
            "new/changed b has its own result id"
        );
    }

    #[test]
    fn document_diagnostics_missing_document_is_empty() {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "c".to_string(),
        });
        let uri = "file:///workspace/project/a.ets";
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.open(Document::new(uri, 1, "text"));
        let snapshot = host.snapshot();

        // A closed document yields no id and no diagnostics, regardless of
        // the previous result id.
        let (id, diags) =
            document_diagnostics(&snapshot, "file:///workspace/project/nope.ets", Some("x"));
        assert_eq!(id, None);
        assert!(diags.is_empty());
    }

    #[test]
    fn document_diagnostics_matching_previous_reports_unchanged() {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "c".to_string(),
        });
        let uri = "file:///workspace/project/a.ets";
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.open(Document::new(uri, 1, "text"));
        let snapshot = host.snapshot();

        // The unchanged path never re-analyzes the document: a matching
        // previous id short-circuits to (None, empty). The id is the shared
        // single-file identity, the resource half's content identity included
        let current = target_report(&snapshot, uri, CheckProfile::Full)
            .expect("open document report")
            .document_id;
        let (id, diags) = document_diagnostics(&snapshot, uri, Some(current.as_str()));
        assert_eq!(id, None);
        assert!(diags.is_empty());
    }

    #[test]
    fn document_diagnostics_changed_returns_full_report() {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "c".to_string(),
        });
        let uri = "file:///workspace/project/a.ets";
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.open(Document::new(uri, 1, "text"));
        let snapshot = host.snapshot();

        let current = target_report(&snapshot, uri, CheckProfile::Full)
            .expect("open document report")
            .document_id;
        // No previous id: a full report keyed by the stable current id.
        let (id, diags) = document_diagnostics(&snapshot, uri, None);
        assert_eq!(id.as_deref(), Some(current.as_str()));
        assert!(diags.is_empty(), "clean document has no diagnostics");
        // A stale (but `Some`) previous id is not "unchanged": same report.
        let (id, diags) = document_diagnostics(&snapshot, uri, Some("stale"));
        assert_eq!(id.as_deref(), Some(current.as_str()));
        assert!(diags.is_empty());
    }

    #[test]
    fn a_workspace_pull_accepts_the_document_id_only_for_a_whole_project() {
        let report = TargetReport {
            result_id: "abcdef".to_string(),
            document_id: "abcdef-r7".to_string(),
            items: Vec::new(),
        };
        // The workspace namespace id always names this report.
        assert!(previous_names_this_report(
            Some(&workspace_result_id("abcdef-r7", false)),
            &report,
            false
        ));
        assert!(previous_names_this_report(
            Some(&workspace_result_id("abcdef-r7", true)),
            &report,
            true
        ));
        // The document namespace id names the same report — the two entries
        // build it through one constructor — but only while the project table
        // is whole.
        assert!(previous_names_this_report(Some("abcdef-r7"), &report, true));
        assert!(!previous_names_this_report(
            Some("abcdef-r7"),
            &report,
            false
        ));
        // A document id naming a report whose **resource half** differed is
        // stale: the resource content identity is the `-r…` part, so the same
        // analysis identity under a different one is not this report.
        assert!(!previous_names_this_report(
            Some("abcdef-r6"),
            &report,
            true
        ));
        // The stale **workspace** id of that same older report is equally not
        // this report. This is the acceptance that used to answer `Unchanged`
        // to a client holding a workspace id across a resource-declaration
        // change: `-wc` cannot be the resource-blind suffix it
        // once was.
        assert!(!previous_names_this_report(
            Some(&workspace_result_id("abcdef-r6", true)),
            &report,
            true
        ));
        assert!(!previous_names_this_report(
            Some(&workspace_result_id("abcdef-r6", false)),
            &report,
            false
        ));
        // A partial workspace report is not the whole-project statement.
        assert!(!previous_names_this_report(
            Some(&workspace_result_id("abcdef-r7", false)),
            &report,
            true
        ));
        // A different identity, or no previous id at all, never matches.
        assert!(!previous_names_this_report(Some("other"), &report, true));
        assert!(!previous_names_this_report(None, &report, true));
    }

    #[test]
    fn document_and_workspace_entries_publish_one_shared_report_per_file() {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "c".to_string(),
        });
        let uri = "file:///workspace/project/a.ets";
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.open(Document::new(uri, 1, "text"));
        let snapshot = host.snapshot();

        let report =
            target_report(&snapshot, uri, CheckProfile::Full).expect("a single-file report");
        let (document_id, items) = document_diagnostics(&snapshot, uri, None);
        assert_eq!(
            document_id.as_deref(),
            Some(report.document_id.as_str()),
            "the document entry names the report with the document namespace id"
        );
        assert_eq!(
            items, report.items,
            "both entries publish the same items; the resource half's own \
             fixture lives in tests/checker/targets.rs, whose \
             project has resource roots and `$r(...)` calls"
        );
        assert!(
            report
                .document_id
                .starts_with(&format!("{}-r", report.result_id)),
            "the document namespace folds in the resource content identity: {}",
            report.document_id
        );
        assert_eq!(
            workspace_result_id(&report.document_id, true),
            format!("{}-wc", report.document_id),
            "the workspace namespace is the document id plus its completeness \
             marker, so it carries the same resource signal"
        );
        assert!(
            !report.result_id.contains("-r"),
            "the shared analysis identity stays stable across processes: {}",
            report.result_id
        );
    }

    /// A project model over `/workspace/project` with no modules: the shape the
    /// workspace-plan tests below plan over.
    fn workspace_project() -> Arc<ProjectModel> {
        Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/workspace/project"),
            workspace_uri: "file:///workspace/project".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "workspace".to_string(),
        })
    }

    /// A host with `uris` open, each holding its own single-identifier source.
    fn open_host(uris: &[&str]) -> AnalysisHost {
        let mut host = AnalysisHost::new(workspace_project(), Arc::new(SdkModel::empty()));
        for (index, uri) in uris.iter().enumerate() {
            // One identifier per file: DevEco's ASI ends it silently at end of
            // file, so the plan's targets stay diagnostic-free.
            host.open(Document::new(*uri, 1, format!("alpha{index}")));
        }
        host
    }

    /// A sink that records what the pull streamed, so the chunking contract is
    /// observed rather than asserted from the final answer alone.
    #[derive(Default)]
    struct RecordingSink {
        progress: Vec<WorkspaceProgress>,
        chunks: Vec<Vec<lsp_types::WorkspaceDocumentDiagnosticReport>>,
    }

    impl WorkspaceSink for RecordingSink {
        fn progress(&mut self, progress: WorkspaceProgress) {
            self.progress.push(progress);
        }

        fn chunk(&mut self, reports: Vec<lsp_types::WorkspaceDocumentDiagnosticReport>) {
            self.chunks.push(reports);
        }
    }

    fn report_uris(reports: &[lsp_types::WorkspaceDocumentDiagnosticReport]) -> Vec<&str> {
        reports
            .iter()
            .map(|report| match report {
                lsp_types::WorkspaceDocumentDiagnosticReport::Full(report) => report.uri.as_str(),
                lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(report) => {
                    report.uri.as_str()
                }
            })
            .collect()
    }

    /// The plan enumerates the project's check targets, adds the open buffers
    /// outside the enumeration, and is ordered by URI — so two pulls over the
    /// same state report in the same order whatever order the workers finished
    /// in. A target the snapshot cannot project is skipped and counted, never
    /// answered as clean.
    #[test]
    fn workspace_plan_orders_targets_and_counts_unpublished_ones() {
        let uri_a = "file:///workspace/project/a.ets";
        let uri_b = "file:///workspace/project/b.ets";
        let uri_open = "file:///workspace/scratch/scratch.ets";
        let host = open_host(&[uri_b, uri_open, uri_a]);
        let snapshot = host.snapshot();

        // The loader's enumeration named a file the snapshot has no input for
        // (a budget stop, an unreadable file) plus the two project files.
        let enumerated = vec![
            PathBuf::from("/workspace/project/b.ets"),
            PathBuf::from("/workspace/project/missing.ets"),
            PathBuf::from("/workspace/project/a.ets"),
        ];
        let plan = workspace_plan(&snapshot, &enumerated, WorkspaceLimits::default());

        assert_eq!(plan.enumerated, 3);
        assert_eq!(
            plan.targets
                .iter()
                .map(|target| target.uri.as_str())
                .collect::<Vec<_>>(),
            [uri_a, uri_b, uri_open],
            "the plan is ordered by URI and carries the open buffer outside the enumeration"
        );
        assert_eq!(
            plan.unpublished,
            [PathBuf::from("/workspace/project/missing.ets")],
            "a target with no published input is skipped, not answered clean"
        );
        assert!(!plan.truncated);
        assert!(
            !plan.is_complete(&snapshot),
            "an unanswered target makes the plan incomplete"
        );
        assert!(
            plan.targets
                .iter()
                .find(|target| target.uri == uri_open)
                .is_some_and(|target| target.kind == WorkspaceTargetKind::Open),
            "a buffer outside the enumeration is planned as an open target"
        );
    }

    /// The plan bound is a hard cap on the queue: the enumeration is cut at
    /// `max_targets` and the plan says it was truncated.
    #[test]
    fn workspace_plan_caps_the_queue_at_max_targets() {
        let uri_a = "file:///workspace/project/a.ets";
        let uri_b = "file:///workspace/project/b.ets";
        let host = open_host(&[uri_a, uri_b]);
        let snapshot = host.snapshot();
        let limits = WorkspaceLimits {
            max_targets: 1,
            ..WorkspaceLimits::default()
        };
        let enumerated = vec![
            PathBuf::from("/workspace/project/a.ets"),
            PathBuf::from("/workspace/project/b.ets"),
        ];
        let plan = workspace_plan(&snapshot, &enumerated, limits);
        assert!(plan.truncated, "the bound cut the enumeration");
        assert_eq!(
            plan.enumerated, 2,
            "the count still reports what the project has"
        );
        assert_eq!(plan.targets.len(), 1, "the queue is the bounded plan");
    }

    /// `previousResultIds`: a matching id answers `Unchanged`, a missing one a
    /// full report, and the ids are the workspace namespace — a *partial*
    /// report's id differs from a complete one's, so a stale partial report is
    /// never answered `Unchanged` once the project becomes whole.
    #[test]
    fn workspace_report_matches_previous_ids_and_namespaces_them_by_completeness() {
        let uri_a = "file:///workspace/project/a.ets";
        let uri_b = "file:///workspace/project/b.ets";
        let host = open_host(&[uri_a, uri_b]);
        let snapshot = host.snapshot();
        let targets = vec![
            PathBuf::from("/workspace/project/a.ets"),
            PathBuf::from("/workspace/project/b.ets"),
        ];

        let first = workspace_report_once(&snapshot, &targets, &[]);
        assert_eq!(report_uris(&first.reports), [uri_a, uri_b]);
        let ids: Vec<String> = first
            .reports
            .iter()
            .map(|report| match report {
                lsp_types::WorkspaceDocumentDiagnosticReport::Full(report) => report
                    .full_document_diagnostic_report
                    .result_id
                    .clone()
                    .expect("a full report carries its id"),
                other => panic!("expected a full report, got {other:?}"),
            })
            .collect();

        // Both ids are the workspace namespace of the shared single-file
        // identity,
        // marked partial because this snapshot's input table is not a complete
        // project claim (`AnalysisHost::new`'s default).
        for (uri, id) in [uri_a, uri_b].iter().zip(&ids) {
            let document_id = target_report(&snapshot, uri, CheckProfile::Full)
                .expect("a single-file report")
                .document_id;
            assert_eq!(&workspace_result_id(&document_id, false), id);
            assert_ne!(
                &workspace_result_id(&document_id, true),
                id,
                "a complete report must not reuse the partial report's id"
            );
        }

        // The client's ids come back unchanged.
        let previous = vec![
            (uri_b.to_string(), ids[1].clone()),
            (uri_a.to_string(), ids[0].clone()),
        ];
        let second = workspace_report_once(&snapshot, &targets, &previous);
        assert_eq!(report_uris(&second.reports), [uri_a, uri_b]);
        assert!(
            second.reports.iter().all(|report| matches!(
                report,
                lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(_)
            )),
            "a matching previous id answers Unchanged: {:?}",
            second.reports
        );

        // A stale (but well-formed) id is a full report again.
        let stale = vec![(uri_a.to_string(), "stale".to_string())];
        let third = workspace_report_once(&snapshot, &targets, &stale);
        assert!(matches!(
            third.reports[0],
            lsp_types::WorkspaceDocumentDiagnosticReport::Full(_)
        ));
    }

    /// The single response is bounded and the excess is streamed as partial
    /// chunks, in URI order. With no partial-result token the caller keeps the
    /// first bounded chunk and the report says the tail was dropped.
    #[test]
    fn workspace_report_bounds_one_response_and_streams_the_rest() {
        let uris: Vec<String> = (0..5)
            .map(|index| format!("file:///workspace/project/f{index}.ets"))
            .collect();
        let borrowed: Vec<&str> = uris.iter().map(String::as_str).collect();
        let host = open_host(&borrowed);
        let snapshot = host.snapshot();
        let targets: Vec<PathBuf> = (0..5)
            .map(|index| PathBuf::from(format!("/workspace/project/f{index}.ets")))
            .collect();
        let limits = WorkspaceLimits {
            max_report_items: 2,
            ..WorkspaceLimits::default()
        };
        let plan = workspace_plan(&snapshot, &targets, limits);

        // With a partial-result token the tail of the chunks streams and the
        // response is the last bounded chunk.
        let mut sink = RecordingSink::default();
        let streaming = workspace_report(&snapshot, &plan, &[], limits, true, &mut sink, &|| false);
        assert_eq!(streaming.streamed, 4, "two chunks of two streamed");
        assert_eq!(streaming.reports.len(), 1, "the final response is the tail");
        assert_eq!(
            sink.chunks.iter().map(Vec::len).collect::<Vec<_>>(),
            [2, 2],
            "each partial chunk is bounded"
        );
        assert!(matches!(
            sink.progress.first(),
            Some(WorkspaceProgress::Begin { total: 5 })
        ));
        assert!(
            matches!(sink.progress.last(), Some(WorkspaceProgress::End { .. })),
            "the pull ends exactly once"
        );
        assert!(!streaming.completeness.response_truncated);

        // Without one, the response is the first bounded chunk and the report
        // says so instead of pretending to be whole.
        let mut sink = RecordingSink::default();
        let capped = workspace_report(&snapshot, &plan, &[], limits, false, &mut sink, &|| false);
        assert_eq!(capped.streamed, 0);
        assert_eq!(
            report_uris(&capped.reports),
            [uris[0].as_str(), uris[1].as_str()]
        );
        assert!(capped.completeness.response_truncated);
        assert!(
            !capped.completeness.is_complete(),
            "a dropped tail is not a complete report"
        );
        assert!(
            capped
                .completeness
                .summary()
                .contains("exceeded one response"),
            "the statement names the dropped tail: {}",
            capped.completeness.summary()
        );
    }

    /// A cancelled pull streams no chunk, keeps every target unclaimed after
    /// the check, and still ends its progress so a client never waits on a
    /// progress bar that will not close.
    #[test]
    fn a_cancelled_workspace_pull_reports_cancellation_and_ends_progress() {
        let uri = "file:///workspace/project/a.ets";
        let host = open_host(&[uri]);
        let snapshot = host.snapshot();
        let targets = vec![PathBuf::from("/workspace/project/a.ets")];
        let plan = workspace_plan(&snapshot, &targets, WorkspaceLimits::default());
        let mut sink = RecordingSink::default();
        let outcome = workspace_report(
            &snapshot,
            &plan,
            &[],
            WorkspaceLimits::default(),
            true,
            &mut sink,
            &|| true,
        );
        assert!(outcome.cancelled);
        assert!(outcome.reports.is_empty());
        assert!(sink.chunks.is_empty(), "a cancelled pull streams nothing");
        assert!(
            matches!(sink.progress.last(), Some(WorkspaceProgress::End { message }) if message.contains("cancelled")),
            "progress ends with the reason: {:?}",
            sink.progress
        );
    }

    /// boundary: a plan **at** the bound is complete, one past it
    /// is truncated, and an empty project is neither. The target count is the
    /// enumeration's; the plan's own length is what the bound kept.
    #[test]
    fn the_workspace_target_bound_is_exact_at_the_boundary() {
        let uris = [
            "file:///workspace/project/a.ets",
            "file:///workspace/project/b.ets",
            "file:///workspace/project/c.ets",
        ];
        let host = open_host(&uris);
        let snapshot = host.snapshot();
        let paths: Vec<PathBuf> = uris
            .iter()
            .map(|uri| uri_to_path(uri).expect("a file URI"))
            .collect();

        for (max_targets, planned, truncated) in [(4, 3, false), (3, 3, false), (2, 2, true)] {
            let limits = WorkspaceLimits {
                max_targets,
                ..WorkspaceLimits::default()
            };
            let plan = workspace_plan(&snapshot, &paths, limits);
            assert_eq!(plan.enumerated, 3, "max_targets={max_targets}");
            assert_eq!(
                plan.targets.len(),
                planned,
                "max_targets={max_targets}: the bound keeps at most the bound"
            );
            assert_eq!(
                plan.truncated, truncated,
                "max_targets={max_targets}: truncation is decided against the bound, and an \
                 enumeration at or below it is whole"
            );
        }

        // The empty project: no enumeration, no targets, no truncation — and no
        // "truncated = false" claim that came from a bound nothing approached.
        let empty = AnalysisHost::new(workspace_project(), Arc::new(SdkModel::empty()));
        let plan = workspace_plan(&empty.snapshot(), &[], WorkspaceLimits::default());
        assert_eq!((plan.enumerated, plan.targets.len()), (0, 0));
        assert!(!plan.truncated);

        // A single-target plan at a bound of one: the smallest non-empty plan is
        // complete, not "truncated at 1 of 1".
        let one = open_host(&[uris[0]]);
        let one_snapshot = one.snapshot();
        let one_plan = workspace_plan(
            &one_snapshot,
            &[PathBuf::from("/workspace/project/a.ets")],
            WorkspaceLimits {
                max_targets: 1,
                ..WorkspaceLimits::default()
            },
        );
        assert_eq!((one_plan.enumerated, one_plan.targets.len()), (1, 1));
        assert!(!one_plan.truncated);
    }

    /// a truncated pull states **both** numbers — what the project
    /// has and what the plan checked — in the completeness the client is told.
    #[test]
    fn a_truncated_pull_states_the_enumeration_and_the_planned_count() {
        let uris = [
            "file:///workspace/project/a.ets",
            "file:///workspace/project/b.ets",
            "file:///workspace/project/c.ets",
        ];
        let host = open_host(&uris);
        let snapshot = host.snapshot();
        let paths: Vec<PathBuf> = uris
            .iter()
            .map(|uri| uri_to_path(uri).expect("a file URI"))
            .collect();
        let limits = WorkspaceLimits {
            max_targets: 2,
            ..WorkspaceLimits::default()
        };
        let plan = workspace_plan(&snapshot, &paths, limits);
        let mut sink = RecordingSink::default();
        let never_cancelled = || false;
        let outcome = workspace_report(
            &snapshot,
            &plan,
            &[],
            limits,
            false,
            &mut sink,
            &never_cancelled,
        );
        let completeness = outcome.completeness;
        assert_eq!(
            (
                completeness.enumerated,
                completeness.planned,
                completeness.checked,
                completeness.plan_truncated
            ),
            (3, 2, 2, true),
            "the numbers are the project's enumeration and the plan's own length"
        );
        assert!(!completeness.is_complete());
        let message = match sink.progress.last() {
            Some(WorkspaceProgress::End { message }) => message.clone(),
            other => panic!("the pull must end with a message, got {other:?}"),
        };
        assert!(
            message.contains("only the first 2 of 3 check targets were planned"),
            "the client is told both numbers: {message}"
        );

        // The unbounded plan of the same state is not truncated and names no
        // bound in its statement.
        let unbounded = workspace_plan(&snapshot, &paths, WorkspaceLimits::default());
        assert_eq!((unbounded.enumerated, unbounded.targets.len()), (3, 3));
        assert!(!unbounded.truncated);
        let whole = WorkspaceCompleteness {
            enumerated: unbounded.enumerated,
            planned: unbounded.targets.len(),
            checked: unbounded.targets.len(),
            unpublished: 0,
            plan_truncated: unbounded.truncated,
            input_complete: true,
            sdk_ambient_complete: true,
            response_truncated: false,
        };
        assert_eq!(
            whole.summary(),
            "workspace diagnostics: complete, 3 of 3 project files checked"
        );
    }

    /// A synthetic enlargement of the sample project: its 729 check targets
    /// are copied seven more times (plus generated `.ets` files), **not** a
    /// second project — the sample itself stops at 729. That synthetic load
    /// enumerates **6,390** check targets and the default bound plans
    /// **2,048**; the 754-source sample does not reach the bound at all. The
    /// fixture publishes 2,050 files and enumerates 6,390 (the extra rows model
    /// an enumeration far past the bound without paying for 6,390 parses).
    #[test]
    fn the_default_bound_truncates_a_six_thousand_target_enumeration() {
        let uris: Vec<String> = (0..2050)
            .map(|index| format!("file:///workspace/project/f{index}.ets"))
            .collect();
        let refs: Vec<&str> = uris.iter().map(String::as_str).collect();
        let host = open_host(&refs);
        let snapshot = host.snapshot();
        let mut paths: Vec<PathBuf> = uris
            .iter()
            .map(|uri| uri_to_path(uri).expect("a file URI"))
            .collect();
        paths.extend(
            (2050..6390).map(|index| PathBuf::from(format!("/workspace/project/f{index}.ets"))),
        );
        assert_eq!(paths.len(), 6390);

        let plan = workspace_plan(&snapshot, &paths, WorkspaceLimits::default());
        assert_eq!(plan.enumerated, 6390, "the enumeration is the project's");
        assert_eq!(
            plan.targets.len(),
            MAX_WORKSPACE_TARGETS,
            "the plan is exactly the default bound"
        );
        assert!(plan.truncated, "6,390 > 2,048 is a truncation");

        // The one sentence a truncated client hears, with both numbers.
        let completeness = WorkspaceCompleteness {
            enumerated: plan.enumerated,
            planned: plan.targets.len(),
            checked: plan.targets.len(),
            unpublished: plan.unpublished.len(),
            plan_truncated: plan.truncated,
            input_complete: true,
            sdk_ambient_complete: true,
            response_truncated: false,
        };
        assert_eq!(
            completeness.summary(),
            "workspace diagnostics: partial, 2048 of 6390 project files checked \
             (only the first 2048 of 6390 check targets were planned)"
        );

        // The 754-file project does not reach the bound. Its own host has no
        // open buffers, so the plan is exactly the enumeration.
        let small_host = AnalysisHost::new(workspace_project(), Arc::new(SdkModel::empty()));
        let small: Vec<PathBuf> = (0..754)
            .map(|index| PathBuf::from(format!("/workspace/project/s{index}.ets")))
            .collect();
        let small_plan = workspace_plan(&small_host.snapshot(), &small, WorkspaceLimits::default());
        assert_eq!(small_plan.enumerated, 754);
        assert!(
            !small_plan.truncated,
            "754 enumerated targets never reach the 2,048 bound"
        );
    }

    /// The bounds the workspace report advertises are the numbers the
    /// integration tests pin from the protocol side (`ONE_MESSAGE_BOUND` in
    /// `tests/checker/targets.rs`): a silent knock-on edit of one
    /// without the other reddens a test on one side or the other.
    #[test]
    fn the_workspace_bounds_are_the_advertised_numbers() {
        assert_eq!(MAX_WORKSPACE_REPORT_ITEMS, 200);
        assert_eq!(MAX_WORKSPACE_TARGETS, 2048);
        assert_eq!(WORKSPACE_WORKERS, 4);
    }

    /// The one completeness rule names every axis that makes a report partial,
    /// and a whole report says so without caveats.
    #[test]
    fn workspace_completeness_states_every_incomplete_axis() {
        let mut completeness = WorkspaceCompleteness {
            enumerated: 4,
            planned: 4,
            checked: 4,
            unpublished: 0,
            plan_truncated: false,
            input_complete: true,
            sdk_ambient_complete: true,
            response_truncated: false,
        };
        assert!(completeness.is_complete());
        assert!(completeness.summary().contains("complete"));

        for (axis, mutate) in [
            (
                "project input table",
                Box::new(|value: &mut WorkspaceCompleteness| value.input_complete = false)
                    as Box<dyn Fn(&mut WorkspaceCompleteness)>,
            ),
            (
                "ambient declaration surface",
                Box::new(|value: &mut WorkspaceCompleteness| value.sdk_ambient_complete = false),
            ),
            (
                "check targets were planned",
                Box::new(|value: &mut WorkspaceCompleteness| value.plan_truncated = true),
            ),
            (
                "no published input",
                Box::new(|value: &mut WorkspaceCompleteness| value.unpublished = 1),
            ),
            (
                "exceeded one response",
                Box::new(|value: &mut WorkspaceCompleteness| value.response_truncated = true),
            ),
            (
                "could not be answered",
                Box::new(|value: &mut WorkspaceCompleteness| value.checked = 3),
            ),
        ] {
            let mut value = completeness;
            mutate(&mut value);
            assert!(!value.is_complete(), "{axis} must make the report partial");
            let summary = value.summary();
            assert!(
                summary.contains("partial") && summary.contains(axis),
                "{axis} must be named in the statement: {summary}"
            );
        }
        completeness.checked = 4;
        assert!(completeness.is_complete());
    }
}
