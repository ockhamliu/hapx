// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The versioned `hapx-code-edit-plan/1` document: a read-only plan a later
//! `apply` can check and execute.
//!
//! A plan is built from a backend `WorkspaceEdit` or from one completion
//! item's edits, and it never touches a project file. Every file entry keeps
//! the text digest the edits were computed against, the wire encoding of the
//! protocol range and the exact `newText`; edits are sorted by file and by
//! position and are proven non-overlapping. The plan states why it is or is not
//! directly applicable to disk:
//!
//! * a `stdin` baseline exists only in the caller's stream;
//! * a DevEco answer whose edits leave the one file whose text the session was
//!   sent cannot be proven to describe the disk copy of the other files;
//! * a read-only file, an SDK declaration and a file outside the project are
//!   refused by rename and marked inapplicable by preview queries.
//!
//! This release does not apply a plan. The digest and version fields are the
//! facts the later `apply` step must re-verify before writing.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use arkts_lsp::text::uri_to_path;
use lsp_types::{DocumentChangeOperation, DocumentChanges, OneOf, TextEdit, WorkspaceEdit};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use super::{
    coords::{ScalarRange, TextCoordinates, WireEncoding, WireRange},
    result::{ContentSource, Status},
};

/// The plan schema identifier.
pub(crate) const SCHEMA: &str = "hapx-code-edit-plan/1";
/// The most files one plan may describe.
pub(crate) const MAX_PLAN_FILES: usize = 4096;
/// The most edits one plan may describe.
pub(crate) const MAX_PLAN_EDITS: usize = 65_536;

/// How strictly a plan is built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlanMode {
    /// A rename plan: a read-only file, an SDK file, a file outside the
    /// project, a stale baseline or overlapping edits refuse the whole answer.
    Strict,
    /// A completion preview: the same conditions leave the candidate and its
    /// details in the answer and mark the candidate's plan inapplicable or
    /// absent.
    Preview,
}

/// Where a file baseline came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum PlanSource {
    Disk,
    Stdin,
}

/// The facts a plan is built from.
pub(crate) struct PlanEnvironment<'a> {
    pub project_root: &'a Path,
    pub sdk_root: Option<&'a Path>,
    pub target_file: &'a Path,
    pub target_text: &'a str,
    pub target_source: ContentSource,
    pub encoding: WireEncoding,
    /// The edits came from a DevEco session rather than the in-process space.
    pub server_view: bool,
    /// Whether the session reported a completed project load. A DevEco
    /// readiness timeout leaves the server's project view unproven even when
    /// it answered; no plan from that session may claim applicability.
    pub session_complete: bool,
    pub project_complete: bool,
    pub sdk_available: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Baseline {
    pub source: PlanSource,
    pub sha256: String,
    pub bytes: usize,
    /// The session's document version, when the baseline came from a DevEco
    /// `didOpen`; a disk baseline has no version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlannedEditReport {
    /// `primary` (the completion caret edit), `import` (the auto-import
    /// addition) or `rename`.
    pub role: String,
    /// The CLI/JSON 1-based scalar range.
    pub range: ScalarRange,
    /// The protocol's own 0-based range in `columnEncoding` units.
    pub protocol_range: WireRange,
    pub column_encoding: String,
    pub new_text: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FilePlan {
    pub file: String,
    pub uri: String,
    pub baseline: Baseline,
    pub edits: Vec<PlannedEditReport>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlanBase {
    /// The source of the queried text: `disk` or `stdin`.
    pub target: ContentSource,
    /// Whether a server-computed answer was proven to describe the same text
    /// as the disk baseline for every edited file.
    pub server_content_verified: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlanCoverage {
    pub project_complete: bool,
    pub sdk_available: bool,
    pub baselines_verified: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlanLimits {
    pub files: usize,
    pub edits: usize,
    pub max_files: usize,
    pub max_edits: usize,
    pub truncated: bool,
}

/// One read-only modification plan.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EditPlan {
    pub schema: &'static str,
    /// Whether the plan may be written to disk once a later `apply` re-verifies
    /// every baseline. This release never writes.
    pub applicable: bool,
    /// Whether at least one edit changes the file text (`false` is a no-op
    /// plan, which the caller reports as an empty answer).
    pub changed: bool,
    /// Why the plan is not applicable. Empty when it is.
    pub reasons: Vec<String>,
    pub base: PlanBase,
    pub coverage: PlanCoverage,
    pub limits: PlanLimits,
    /// Files sorted by path; edits sorted by position and kind.
    pub files: Vec<FilePlan>,
}

impl EditPlan {
    /// Mark a plan inapplicable for a reason the plan builder could not know:
    /// an incomplete backend list makes every candidate's concrete edits a
    /// preview, never an apply-ready result.
    pub(crate) fn restrict(&mut self, reason: &str) {
        if !self.reasons.iter().any(|existing| existing == reason) {
            self.reasons.push(reason.to_owned());
            self.reasons.sort();
        }
        self.applicable = false;
    }
}

/// Why a plan could not be built.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlanError {
    /// The backend proposed a resource operation or a non-file URI.
    UnsupportedChange(String),
    /// A file the plan edits cannot be read.
    UnreadableFile(String),
    /// An edit range does not fit the baseline text.
    StaleRange(String),
    /// Two edits conflict, or the same span is edited twice.
    Overlap(String),
    /// The plan exceeds the file/edit bound.
    Budget(String),
    /// A rename would leave the project.
    OutsideProject(String),
    /// A rename would edit an SDK declaration file.
    SdkReadOnly(String),
    /// A rename would edit a file that is not writable.
    ReadOnlyFile(String),
    /// A multi-file rename on a project table that is not proven complete.
    ProjectIncomplete(String),
}

impl PlanError {
    pub(crate) fn status(&self) -> Status {
        match self {
            Self::UnsupportedChange(_) => Status::Unsupported,
            _ => Status::Failed,
        }
    }

    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::UnsupportedChange(_) => "edit-plan-unsupported",
            Self::UnreadableFile(_) => "edit-plan-unreadable",
            Self::StaleRange(_) => "edit-plan-stale",
            Self::Overlap(_) => "edit-plan-overlap",
            Self::Budget(_) => "edit-plan-budget",
            Self::OutsideProject(_) => "rename-outside-project",
            Self::SdkReadOnly(_) => "rename-sdk-readonly",
            Self::ReadOnlyFile(_) => "rename-readonly-file",
            Self::ProjectIncomplete(_) => "rename-project-incomplete",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::UnsupportedChange(message)
            | Self::UnreadableFile(message)
            | Self::StaleRange(message)
            | Self::Overlap(message)
            | Self::Budget(message)
            | Self::OutsideProject(message)
            | Self::SdkReadOnly(message)
            | Self::ReadOnlyFile(message)
            | Self::ProjectIncomplete(message) => message.clone(),
        }
    }
}

/// Build a plan from a backend `WorkspaceEdit`.
pub(crate) fn build_workspace_edit(
    edit: &WorkspaceEdit,
    environment: &PlanEnvironment<'_>,
    mode: PlanMode,
) -> Result<EditPlan, PlanError> {
    if edit.changes.is_some() && edit.document_changes.is_some() {
        return Err(PlanError::UnsupportedChange(
            "the backend answered both `changes` and `documentChanges`; the protocol allows one"
                .to_owned(),
        ));
    }
    let mut by_uri: BTreeMap<String, Vec<(TextEdit, &'static str)>> = BTreeMap::new();
    if let Some(changes) = &edit.changes {
        for (uri, edits) in changes {
            let entries = by_uri.entry(uri.as_str().to_owned()).or_default();
            for text_edit in edits {
                entries.push((text_edit.clone(), "rename"));
            }
        }
    }
    if let Some(document_changes) = &edit.document_changes {
        match document_changes {
            DocumentChanges::Edits(edits) => {
                for document_edit in edits {
                    flatten_document_edit(document_edit, &mut by_uri)?;
                }
            }
            DocumentChanges::Operations(operations) => {
                for operation in operations {
                    match operation {
                        DocumentChangeOperation::Edit(document_edit) => {
                            flatten_document_edit(document_edit, &mut by_uri)?;
                        }
                        DocumentChangeOperation::Op(operation) => {
                            return Err(PlanError::UnsupportedChange(format!(
                                "the backend proposed a resource operation ({operation:?}); an \
                                 edit plan contains text edits only"
                            )));
                        }
                    }
                }
            }
        }
    }
    finish(by_uri, environment, mode)
}

/// Build a plan from one completion item's edits.
pub(crate) fn build_text_edits(
    uri: &str,
    edits: Vec<(TextEdit, &'static str)>,
    environment: &PlanEnvironment<'_>,
    mode: PlanMode,
) -> Result<EditPlan, PlanError> {
    let mut by_uri = BTreeMap::new();
    if !edits.is_empty() {
        by_uri.insert(uri.to_owned(), edits);
    }
    finish(by_uri, environment, mode)
}

fn flatten_document_edit(
    edit: &lsp_types::TextDocumentEdit,
    by_uri: &mut BTreeMap<String, Vec<(TextEdit, &'static str)>>,
) -> Result<(), PlanError> {
    let entries = by_uri
        .entry(edit.text_document.uri.as_str().to_owned())
        .or_default();
    for one in &edit.edits {
        let text_edit = match one {
            OneOf::Left(text_edit) => text_edit.clone(),
            OneOf::Right(annotated) => annotated.text_edit.clone(),
        };
        entries.push((text_edit, "rename"));
    }
    Ok(())
}

/// The protocol edit of a completion item and the role it plays.
pub(crate) fn completion_edit(
    item: &lsp_types::CompletionItem,
    caret: lsp_types::Position,
    replace: lsp_types::Range,
) -> Option<(TextEdit, &'static str)> {
    match &item.text_edit {
        Some(lsp_types::CompletionTextEdit::Edit(edit)) => Some((edit.clone(), "primary")),
        Some(lsp_types::CompletionTextEdit::InsertAndReplace(edit)) => {
            let range = if position_in_range(caret, edit.replace) {
                edit.replace
            } else {
                edit.insert
            };
            Some((
                TextEdit {
                    range,
                    new_text: edit.new_text.clone(),
                },
                "primary",
            ))
        }
        // A server that omits `textEdit` means "insert this label/text at the
        // request position". The caret is a validated scalar boundary, so the
        // zero-length edit is exact.
        None => {
            let new_text = item
                .insert_text
                .clone()
                .unwrap_or_else(|| item.label.clone());
            let range = if item.insert_text_format == Some(lsp_types::InsertTextFormat::SNIPPET) {
                lsp_types::Range {
                    start: caret,
                    end: caret,
                }
            } else {
                replace
            };
            Some((TextEdit { range, new_text }, "primary"))
        }
    }
}

fn position_in_range(position: lsp_types::Position, range: lsp_types::Range) -> bool {
    (range.start.line < position.line
        || (range.start.line == position.line && range.start.character <= position.character))
        && (position.line < range.end.line
            || (position.line == range.end.line && position.character <= range.end.character))
}

/// Project one protocol edit into the shared report shape.
pub(crate) fn edit_report(
    text: &str,
    encoding: WireEncoding,
    edit: &TextEdit,
    role: &str,
) -> Result<PlannedEditReport, PlanError> {
    let coordinates = TextCoordinates::new(text);
    let protocol_range = WireRange {
        start: super::coords::WirePosition {
            line: edit.range.start.line,
            character: edit.range.start.character,
        },
        end: super::coords::WirePosition {
            line: edit.range.end.line,
            character: edit.range.end.character,
        },
    };
    let start = coordinates
        .wire_byte_offset(protocol_range.start, encoding)
        .ok_or_else(|| {
            PlanError::StaleRange(format!(
                "an edit starts at {}:{} {}, which is not a scalar boundary in the baseline",
                edit.range.start.line + 1,
                edit.range.start.character + 1,
                encoding.as_str()
            ))
        })?;
    let end = coordinates
        .wire_byte_offset(protocol_range.end, encoding)
        .ok_or_else(|| {
            PlanError::StaleRange(format!(
                "an edit ends at {}:{} {}, which is not a scalar boundary in the baseline",
                edit.range.end.line + 1,
                edit.range.end.character + 1,
                encoding.as_str()
            ))
        })?;
    if start > end {
        return Err(PlanError::StaleRange(
            "an edit range ends before it starts".to_owned(),
        ));
    }
    Ok(PlannedEditReport {
        role: role.to_owned(),
        range: coordinates.scalar_range(protocol_range, encoding),
        protocol_range,
        column_encoding: encoding.as_str().to_owned(),
        new_text: edit.new_text.clone(),
    })
}

struct FileFacts {
    path: PathBuf,
    uri: String,
    baseline: Baseline,
    edits: Vec<(PlannedEditReport, usize, usize)>,
    restrictions: Vec<String>,
    changed: bool,
}

fn finish(
    by_uri: BTreeMap<String, Vec<(TextEdit, &'static str)>>,
    environment: &PlanEnvironment<'_>,
    mode: PlanMode,
) -> Result<EditPlan, PlanError> {
    let total_edits: usize = by_uri.values().map(Vec::len).sum();
    if by_uri.len() > MAX_PLAN_FILES || total_edits > MAX_PLAN_EDITS {
        return Err(PlanError::Budget(format!(
            "the plan describes {} file(s) and {} edit(s); this release bounds a plan at {} \
             files and {} edits",
            by_uri.len(),
            total_edits,
            MAX_PLAN_FILES,
            MAX_PLAN_EDITS
        )));
    }
    let mut files = Vec::with_capacity(by_uri.len());
    for (uri, edits) in by_uri {
        files.push(build_file(uri, edits, environment, mode)?);
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));

    let mut reasons = Vec::new();
    for file in &files {
        reasons.extend(file.restrictions.iter().cloned());
    }
    // The rename owner's fail-closed rule already refuses a cross-file edit on
    // an incomplete table. Keep the plan honest if a backend ever answers one:
    // a local edit is complete by construction, a cross-file edit is not.
    if !environment.project_complete && files.len() > 1 {
        let message = format!(
            "the project file table is not proven complete, so a {}-file rename cannot be \
             proven to cover every importer",
            files.len()
        );
        if mode == PlanMode::Strict && environment.session_complete {
            return Err(PlanError::ProjectIncomplete(message));
        }
        reasons.push("project-incomplete".to_owned());
    }
    if !environment.session_complete {
        reasons.push("server-incomplete".to_owned());
    }
    let server_content_verified = !environment.server_view
        || (files.len() == 1
            && same_file(&files[0].path, environment.target_file)
            && environment.target_source == ContentSource::Disk);
    if environment.server_view && !server_content_verified {
        reasons.push("server-view-unverified".to_owned());
    }
    if environment.target_source == ContentSource::Stdin {
        reasons.push("stdin-baseline".to_owned());
    }
    reasons.sort();
    reasons.dedup();
    let applicable = reasons.is_empty();
    let changed = files.iter().any(|file| file.changed);
    let edits = files.iter().map(|file| file.edits.len()).sum();
    Ok(EditPlan {
        schema: SCHEMA,
        applicable,
        changed,
        reasons,
        base: PlanBase {
            target: environment.target_source,
            server_content_verified,
        },
        coverage: PlanCoverage {
            project_complete: environment.project_complete,
            sdk_available: environment.sdk_available,
            baselines_verified: true,
        },
        limits: PlanLimits {
            files: files.len(),
            edits,
            max_files: MAX_PLAN_FILES,
            max_edits: MAX_PLAN_EDITS,
            truncated: false,
        },
        files: files.into_iter().map(|file| file.plan()).collect(),
    })
}

fn build_file(
    uri: String,
    edits: Vec<(TextEdit, &'static str)>,
    environment: &PlanEnvironment<'_>,
    mode: PlanMode,
) -> Result<FileFacts, PlanError> {
    let path = uri_to_path(&uri).ok_or_else(|| {
        PlanError::UnsupportedChange(format!(
            "the backend edited {uri}, which is not a file URI; only file edits can be planned"
        ))
    })?;
    // A server URI and the project/SDK roots can disagree on symlink spelling
    // (`/var` vs `/private/var`); canonicalize what exists before the boundary
    // checks.
    let path = path.canonicalize().unwrap_or(path);
    let target = same_file(&path, environment.target_file);
    let (text, source) = if target {
        (
            environment.target_text.to_owned(),
            environment.target_source,
        )
    } else {
        let text = std::fs::read_to_string(&path).map_err(|error| {
            PlanError::UnreadableFile(format!(
                "cannot read {} for the plan baseline: {error}",
                path.display()
            ))
        })?;
        (text, ContentSource::Disk)
    };
    let baseline_source = match source {
        ContentSource::Disk => PlanSource::Disk,
        ContentSource::Stdin => PlanSource::Stdin,
    };
    let coordinates = TextCoordinates::new(text.as_str());
    let mut planned = Vec::with_capacity(edits.len());
    let mut restrictions = Vec::new();
    let mut changed = false;
    for (edit, role) in edits {
        let report = edit_report(&text, environment.encoding, &edit, role)?;
        let start = coordinates
            .wire_byte_offset(report.protocol_range.start, environment.encoding)
            .ok_or_else(|| stale(&path))?;
        let end = coordinates
            .wire_byte_offset(report.protocol_range.end, environment.encoding)
            .ok_or_else(|| stale(&path))?;
        if let Some(current) = text.get(start..end)
            && current != edit.new_text
        {
            changed = true;
        }
        planned.push((report, start, end));
    }
    planned.sort_by(|left, right| {
        left.1
            .cmp(&right.1)
            .then_with(|| left.2.cmp(&right.2))
            .then_with(|| left.0.new_text.cmp(&right.0.new_text))
            .then_with(|| left.0.role.cmp(&right.0.role))
    });
    validate_non_overlapping(&planned, &path)?;
    if !is_under(&path, environment.project_root) {
        restrictions.push(format!("outside-project:{}", path.display()));
    }
    if environment
        .sdk_root
        .is_some_and(|root| is_under(&path, root))
    {
        restrictions.push(format!("sdk-readonly:{}", path.display()));
    }
    if path.exists() && is_read_only(&path) {
        restrictions.push(format!("read-only:{}", path.display()));
    }
    if target && source == ContentSource::Disk {
        match std::fs::read_to_string(&path) {
            Ok(current) if current != text => {
                restrictions.push(format!("disk-changed:{}", path.display()));
            }
            _ => {}
        }
    }
    if mode == PlanMode::Strict
        && let Some(restriction) = restrictions.first()
    {
        return Err(strict_error(restriction, &path));
    }
    Ok(FileFacts {
        path,
        uri,
        baseline: Baseline {
            source: baseline_source,
            sha256: digest(&text),
            bytes: text.len(),
            version: (environment.server_view && target).then_some(1),
        },
        edits: planned,
        restrictions,
        changed,
    })
}

fn validate_non_overlapping(
    edits: &[(PlannedEditReport, usize, usize)],
    path: &Path,
) -> Result<(), PlanError> {
    for pair in edits.windows(2) {
        let (left, left_start, left_end) = &pair[0];
        let (right, right_start, right_end) = &pair[1];
        let left_empty = left_start == left_end;
        let right_empty = right_start == right_end;
        let conflict = if left_empty && right_empty {
            left_start == right_start
        } else if left_empty {
            left_start >= right_start && left_start <= right_end
        } else if right_empty {
            right_start >= left_start && right_start <= left_end
        } else {
            left_start < right_end && right_start < left_end
        };
        if conflict {
            return Err(PlanError::Overlap(format!(
                "two edits for {} conflict at {}:{} and {}:{}; a plan never applies two edits to \
                 one span",
                path.display(),
                left.range.start.line,
                left.range.start.column,
                right.range.start.line,
                right.range.start.column
            )));
        }
    }
    Ok(())
}

fn stale(path: &Path) -> PlanError {
    PlanError::StaleRange(format!(
        "an edit for {} does not fit the text its baseline was computed from; the answer is \
         older than the file",
        path.display()
    ))
}

fn strict_error(restriction: &str, path: &Path) -> PlanError {
    let (kind, _) = restriction.split_once(':').unwrap_or((restriction, ""));
    match kind {
        "outside-project" => PlanError::OutsideProject(format!(
            "cannot rename: {} is outside the selected project",
            path.display()
        )),
        "sdk-readonly" => PlanError::SdkReadOnly(format!(
            "cannot rename: {} is an SDK declaration file, which is read-only input",
            path.display()
        )),
        "read-only" => {
            PlanError::ReadOnlyFile(format!("cannot rename: {} is not writable", path.display()))
        }
        "disk-changed" => PlanError::StaleRange(format!(
            "cannot rename: {} changed on disk after the query read it; re-run the query",
            path.display()
        )),
        _ => PlanError::StaleRange(format!(
            "cannot rename: {} failed a plan restriction ({restriction})",
            path.display()
        )),
    }
}

fn digest(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}

fn is_under(path: &Path, root: &Path) -> bool {
    path.starts_with(root)
        || path.canonicalize().ok().is_some_and(|path| {
            root.canonicalize()
                .ok()
                .is_some_and(|root| path.starts_with(root))
        })
}

fn same_file(left: &Path, right: &Path) -> bool {
    left == right
        || left.canonicalize().ok().as_deref() == Some(right)
        || right.canonicalize().ok().as_deref() == Some(left)
}

fn is_read_only(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o222 == 0
    }
    #[cfg(not(unix))]
    {
        metadata.permissions().readonly()
    }
}

impl FileFacts {
    fn plan(self) -> FilePlan {
        FilePlan {
            file: arkts_lsp::text::normalize_path_spelling(&self.path)
                .display()
                .to_string(),
            uri: self.uri,
            baseline: self.baseline,
            edits: self.edits.into_iter().map(|(edit, _, _)| edit).collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr as _;

    use super::*;

    fn workspace_edit(path: &Path, edit: TextEdit) -> WorkspaceEdit {
        let uri = lsp_types::Uri::from_str(&arkts_lsp::text::path_to_uri(path)).unwrap();
        WorkspaceEdit {
            changes: Some(std::collections::HashMap::from([(uri, vec![edit])])),
            document_changes: None,
            change_annotations: None,
        }
    }

    fn environment<'a>(
        project: &'a Path,
        sdk: &'a Path,
        target: &'a Path,
        text: &'a str,
    ) -> PlanEnvironment<'a> {
        PlanEnvironment {
            project_root: project,
            sdk_root: Some(sdk),
            target_file: target,
            target_text: text,
            target_source: ContentSource::Disk,
            encoding: WireEncoding::Utf16,
            server_view: false,
            session_complete: true,
            project_complete: true,
            sdk_available: true,
        }
    }

    fn edit(range: lsp_types::Range, new_text: &str) -> TextEdit {
        TextEdit {
            range,
            new_text: new_text.to_owned(),
        }
    }

    fn zero_range(line: u32, character: u32) -> lsp_types::Range {
        lsp_types::Range {
            start: lsp_types::Position { line, character },
            end: lsp_types::Position { line, character },
        }
    }

    #[test]
    fn an_sdk_file_is_refused_by_rename_and_marked_in_a_preview() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let project = root.join("project");
        let sdk = project.join("sdk");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&sdk).unwrap();
        let target = project.join("Index.ets");
        std::fs::write(&target, "const total = 1;\n").unwrap();
        let sdk_file = sdk.join("text.d.ts");
        std::fs::write(&sdk_file, "declare const x: number;\n").unwrap();
        let edit = workspace_edit(&sdk_file, edit(zero_range(0, 0), "renamed"));
        let environment = environment(&project, &sdk, &target, "const total = 1;\n");
        assert!(matches!(
            build_workspace_edit(&edit, &environment, PlanMode::Strict),
            Err(PlanError::SdkReadOnly(_))
        ));
        let preview = build_workspace_edit(&edit, &environment, PlanMode::Preview).unwrap();
        assert!(!preview.applicable);
        assert!(
            preview
                .reasons
                .iter()
                .any(|reason| reason.starts_with("sdk-readonly:")),
            "{preview:?}"
        );
    }

    #[test]
    fn a_readiness_timeout_is_a_preview_even_for_a_multi_file_rename() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let project = root.join("project");
        let sdk = root.join("sdk");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&sdk).unwrap();
        let target = project.join("Index.ets");
        let other = project.join("Util.ets");
        std::fs::write(&target, "const a = 1;\n").unwrap();
        std::fs::write(&other, "export const a = 1;\n").unwrap();
        let target_uri = lsp_types::Uri::from_str(&arkts_lsp::text::path_to_uri(&target)).unwrap();
        let other_uri = lsp_types::Uri::from_str(&arkts_lsp::text::path_to_uri(&other)).unwrap();
        let edit = WorkspaceEdit {
            changes: Some(std::collections::HashMap::from([
                (target_uri, vec![edit(zero_range(0, 0), "renamed")]),
                (other_uri, vec![edit(zero_range(0, 0), "renamed")]),
            ])),
            document_changes: None,
            change_annotations: None,
        };
        let mut environment = environment(&project, &sdk, &target, "const a = 1;\n");
        environment.project_complete = false;
        environment.session_complete = false;
        let plan = build_workspace_edit(&edit, &environment, PlanMode::Strict).unwrap();
        assert!(!plan.applicable);
        assert!(!plan.coverage.project_complete);
        assert!(
            plan.reasons
                .iter()
                .any(|reason| reason == "server-incomplete"),
            "{plan:?}"
        );
        assert!(
            plan.reasons
                .iter()
                .any(|reason| reason == "project-incomplete"),
            "{plan:?}"
        );
    }

    #[test]
    fn a_file_outside_the_project_is_refused_by_rename() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let project = root.join("project");
        let sdk = root.join("sdk");
        let outside = root.join("other");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&sdk).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let target = project.join("Index.ets");
        std::fs::write(&target, "const total = 1;\n").unwrap();
        let outside_file = outside.join("Other.ets");
        std::fs::write(&outside_file, "const other = 1;\n").unwrap();
        let edit = workspace_edit(&outside_file, edit(zero_range(0, 0), "renamed"));
        let environment = environment(&project, &sdk, &target, "const total = 1;\n");
        assert!(matches!(
            build_workspace_edit(&edit, &environment, PlanMode::Strict),
            Err(PlanError::OutsideProject(_))
        ));
    }

    #[test]
    fn a_wire_position_inside_a_multi_unit_scalar_is_stale() {
        let text = "a😀b";
        let inside = TextEdit {
            range: lsp_types::Range {
                start: lsp_types::Position {
                    line: 0,
                    character: 2,
                },
                end: lsp_types::Position {
                    line: 0,
                    character: 3,
                },
            },
            new_text: "x".to_owned(),
        };
        // UTF-16: character 2 is the second surrogate of the emoji.
        assert!(matches!(
            edit_report(text, WireEncoding::Utf16, &inside, "rename"),
            Err(PlanError::StaleRange(_))
        ));
        // UTF-8: character 2 is inside the emoji's four bytes.
        assert!(matches!(
            edit_report(text, WireEncoding::Utf8, &inside, "rename"),
            Err(PlanError::StaleRange(_))
        ));
        // UTF-32 addresses the emoji as one unit; character 2 is `b`.
        assert!(edit_report(text, WireEncoding::Utf32, &inside, "rename").is_ok());
    }

    #[test]
    fn a_disk_change_after_the_query_is_a_stale_baseline() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let project = root.join("project");
        let sdk = root.join("sdk");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&sdk).unwrap();
        let target = project.join("Index.ets");
        std::fs::write(&target, "const changed = 1;\n").unwrap();
        let edit = workspace_edit(&target, edit(zero_range(0, 0), "renamed"));
        let environment = environment(&project, &sdk, &target, "const total = 1;\n");
        assert!(matches!(
            build_workspace_edit(&edit, &environment, PlanMode::Strict),
            Err(PlanError::StaleRange(_))
        ));
    }

    #[test]
    fn edits_at_the_same_span_conflict_even_when_empty() {
        let report = PlannedEditReport {
            role: "rename".to_owned(),
            range: ScalarRange {
                start: super::super::target::ScalarPosition { line: 1, column: 1 },
                end: super::super::target::ScalarPosition { line: 1, column: 1 },
            },
            protocol_range: WireRange {
                start: super::super::coords::WirePosition {
                    line: 0,
                    character: 0,
                },
                end: super::super::coords::WirePosition {
                    line: 0,
                    character: 0,
                },
            },
            column_encoding: "utf-16".to_owned(),
            new_text: "a".to_owned(),
        };
        let edits = vec![(report.clone(), 0, 0), (report, 0, 0)];
        assert!(matches!(
            validate_non_overlapping(&edits, Path::new("/a.ets")),
            Err(PlanError::Overlap(_))
        ));
    }

    #[test]
    fn an_insertion_at_a_replacement_boundary_conflicts() {
        let report = || PlannedEditReport {
            role: "rename".to_owned(),
            range: ScalarRange {
                start: super::super::target::ScalarPosition { line: 1, column: 1 },
                end: super::super::target::ScalarPosition { line: 1, column: 1 },
            },
            protocol_range: WireRange {
                start: super::super::coords::WirePosition {
                    line: 0,
                    character: 0,
                },
                end: super::super::coords::WirePosition {
                    line: 0,
                    character: 0,
                },
            },
            column_encoding: "utf-16".to_owned(),
            new_text: "x".to_owned(),
        };
        let edits = vec![(report(), 0, 0), (report(), 0, 5)];
        assert!(validate_non_overlapping(&edits, Path::new("/a.ets")).is_err());
    }
}
