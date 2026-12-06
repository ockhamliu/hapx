// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Completion candidates and their per-candidate edit plans.
//!
//! Both backends produce protocol [`lsp_types::CompletionItem`]s. This module
//! is the one projection into the shared `hapx-code-query/1` document: item
//! details (`label`, `kind`, `detail`, documentation and sort/filter text), the
//! primary caret edit, the additional import edits, and the same
//! `hapx-code-edit-plan/1` plan rename uses. A candidate whose edits cannot be
//! proven (a snippet with no literal edit, a range that no longer fits the
//! baseline, a read-only target) keeps its details and either loses its plan or
//! carries an inapplicable one with a warning; the completion list's
//! `isIncomplete` stays the backend's own verdict.

use lsp_types::{CompletionItem, CompletionItemKind, Documentation};
use serde::Serialize;

use super::{
    coords::{TextCoordinates, WireEncoding},
    edit_plan::{self, EditPlan, PlanEnvironment, PlanMode, PlannedEditReport},
    plan::QueryPlan,
    result::{QueryAnswer, Warning},
};

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LabelDetailsReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CompletionReport {
    pub label: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub documentation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub documentation_format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label_details: Option<LabelDetailsReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sort_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insert_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub insert_text_format: Option<String>,
    /// The edit at the completion caret.
    pub primary_edit: Option<PlannedEditReport>,
    /// The import edits the candidate adds beside the primary edit.
    pub additional_edits: Vec<PlannedEditReport>,
    /// The apply-ready plan for this candidate; absent when its edits could not
    /// be proven.
    pub plan: Option<EditPlan>,
}

/// Project one backend completion list into the query answer.
///
/// `items` are already resolved (`completionItem/resolve` or the in-process
/// resolver). Resolving only fills details; every edit the item carried before
/// resolve is preserved by the caller and therefore still reaches the plan.
pub(crate) struct CompletionAnswerInput<'a> {
    pub plan: &'a QueryPlan,
    pub uri: &'a str,
    pub encoding: WireEncoding,
    pub items: Vec<CompletionItem>,
    pub is_incomplete: bool,
    pub server_view: bool,
    pub session_complete: bool,
    pub project_complete: bool,
    pub sdk_available: bool,
}

pub(crate) fn answer(input: CompletionAnswerInput<'_>, warnings: &mut Vec<Warning>) -> QueryAnswer {
    let CompletionAnswerInput {
        plan,
        uri,
        encoding,
        items,
        is_incomplete,
        server_view,
        session_complete,
        project_complete,
        sdk_available,
    } = input;
    let environment = PlanEnvironment {
        project_root: &plan.project_root,
        sdk_root: plan.sdk_root(),
        target_file: &plan.file,
        target_text: plan.content.text.as_ref(),
        target_source: plan.content.source,
        encoding,
        server_view,
        session_complete,
        project_complete,
        sdk_available,
    };
    let caret = plan
        .position
        .map(|offset| plan.coordinates.wire_position(offset, encoding))
        .map(|position| lsp_types::Position {
            line: position.line,
            character: position.character,
        })
        .unwrap_or_default();
    // A server item without `textEdit` replaces the current word prefix, not
    // the whole caret position. Deriving it from the baseline text keeps the
    // fallback plan honest instead of duplicating the typed prefix.
    let replace = match plan.position {
        Some(offset) => prefix_range(&plan.coordinates, &plan.content.text, offset, encoding),
        None => lsp_types::Range {
            start: caret,
            end: caret,
        },
    };
    let mut reports: Vec<CompletionReport> = items
        .iter()
        .map(|item| report(item, uri, caret, replace, encoding, &environment, warnings))
        .collect();
    if is_incomplete {
        for report in &mut reports {
            if let Some(plan) = &mut report.plan {
                plan.restrict("answer-incomplete");
            }
        }
    }
    QueryAnswer::Completion {
        items: reports,
        is_incomplete,
    }
}

fn report(
    item: &CompletionItem,
    uri: &str,
    caret: lsp_types::Position,
    replace: lsp_types::Range,
    encoding: WireEncoding,
    environment: &PlanEnvironment<'_>,
    warnings: &mut Vec<Warning>,
) -> CompletionReport {
    let primary = edit_plan::completion_edit(item, caret, replace);
    let mut additional = item.additional_text_edits.clone().unwrap_or_default();
    let mut planned: Vec<(lsp_types::TextEdit, &'static str)> = Vec::new();
    let mut primary_report = match &primary {
        Some((edit, role)) => {
            planned.push((edit.clone(), role));
            match edit_plan::edit_report(environment.target_text, encoding, edit, role) {
                Ok(report) => Some(report),
                Err(error) => {
                    warn(
                        warnings,
                        "completion-edit-unusable",
                        format!("completion item {}: {}", item.label, error.message()),
                    );
                    None
                }
            }
        }
        None => None,
    };
    let additional_reports: Vec<PlannedEditReport> = additional
        .drain(..)
        .filter_map(|edit| {
            planned.push((edit.clone(), "import"));
            match edit_plan::edit_report(environment.target_text, encoding, &edit, "import") {
                Ok(report) => Some(report),
                Err(error) => {
                    warn(
                        warnings,
                        "completion-edit-unusable",
                        format!("completion item {}: {}", item.label, error.message()),
                    );
                    None
                }
            }
        })
        .collect();
    // A snippet's placeholders are not literal text. Only a protocol text edit
    // (whose newText is literal) can become a plan.
    let snippet_without_edit = item.text_edit.is_none()
        && item.insert_text_format == Some(lsp_types::InsertTextFormat::SNIPPET);
    if snippet_without_edit {
        planned.clear();
        primary_report = None;
        warn(
            warnings,
            "completion-snippet-plan",
            format!(
                "completion item {} is a snippet without a literal text edit; it has details but \
                 no edit plan",
                item.label
            ),
        );
    }
    let plan = if planned.is_empty() {
        None
    } else {
        match edit_plan::build_text_edits(uri, planned, environment, PlanMode::Preview) {
            Ok(plan) => Some(plan),
            Err(error) => {
                warn(
                    warnings,
                    "completion-plan-skipped",
                    format!(
                        "completion item {} has no plan: {}",
                        item.label,
                        error.message()
                    ),
                );
                None
            }
        }
    };
    let (documentation, documentation_format) = documentation(item);
    let (insert_text_format, insert_text, sort_text, filter_text, label_details, kind, detail) = (
        item.insert_text_format.map(insert_text_format_name),
        item.insert_text.clone(),
        item.sort_text.clone(),
        item.filter_text.clone(),
        item.label_details
            .as_ref()
            .map(|details| LabelDetailsReport {
                detail: details.detail.clone(),
                description: details.description.clone(),
            }),
        item.kind.map(completion_kind_name),
        item.detail.clone(),
    );
    CompletionReport {
        label: item.label.clone(),
        kind,
        detail,
        documentation,
        documentation_format,
        label_details,
        sort_text,
        filter_text,
        insert_text,
        insert_text_format,
        primary_edit: primary_report,
        additional_edits: additional_reports,
        plan,
    }
}

/// The word prefix the caret is completing over, as a wire range.
fn prefix_range(
    coordinates: &TextCoordinates,
    text: &str,
    offset: usize,
    encoding: WireEncoding,
) -> lsp_types::Range {
    let start = text[..offset]
        .char_indices()
        .rev()
        .take_while(|(_, ch)| ch.is_alphanumeric() || *ch == '_' || *ch == '$')
        .last()
        .map(|(index, _)| index)
        .unwrap_or(offset);
    let start = coordinates.wire_position(start, encoding);
    let end = coordinates.wire_position(offset, encoding);
    lsp_types::Range {
        start: lsp_types::Position {
            line: start.line,
            character: start.character,
        },
        end: lsp_types::Position {
            line: end.line,
            character: end.character,
        },
    }
}

fn documentation(item: &CompletionItem) -> (Option<String>, Option<String>) {
    match &item.documentation {
        Some(Documentation::String(value)) => (Some(value.clone()), Some("plaintext".to_owned())),
        Some(Documentation::MarkupContent(markup)) => (
            Some(markup.value.clone()),
            Some(
                match markup.kind {
                    lsp_types::MarkupKind::PlainText => "plaintext",
                    lsp_types::MarkupKind::Markdown => "markdown",
                }
                .to_owned(),
            ),
        ),
        None => (None, None),
    }
}

fn insert_text_format_name(format: lsp_types::InsertTextFormat) -> String {
    match format {
        lsp_types::InsertTextFormat::PLAIN_TEXT => "plainText",
        lsp_types::InsertTextFormat::SNIPPET => "snippet",
        _ => "unknown",
    }
    .to_owned()
}

/// The LSP `CompletionItemKind` names, lowercase first letter.
fn completion_kind_name(kind: CompletionItemKind) -> String {
    match kind {
        CompletionItemKind::TEXT => "text",
        CompletionItemKind::METHOD => "method",
        CompletionItemKind::FUNCTION => "function",
        CompletionItemKind::CONSTRUCTOR => "constructor",
        CompletionItemKind::FIELD => "field",
        CompletionItemKind::VARIABLE => "variable",
        CompletionItemKind::CLASS => "class",
        CompletionItemKind::INTERFACE => "interface",
        CompletionItemKind::MODULE => "module",
        CompletionItemKind::PROPERTY => "property",
        CompletionItemKind::UNIT => "unit",
        CompletionItemKind::VALUE => "value",
        CompletionItemKind::ENUM => "enum",
        CompletionItemKind::KEYWORD => "keyword",
        CompletionItemKind::SNIPPET => "snippet",
        CompletionItemKind::COLOR => "color",
        CompletionItemKind::FILE => "file",
        CompletionItemKind::REFERENCE => "reference",
        CompletionItemKind::FOLDER => "folder",
        CompletionItemKind::ENUM_MEMBER => "enumMember",
        CompletionItemKind::CONSTANT => "constant",
        CompletionItemKind::STRUCT => "struct",
        CompletionItemKind::EVENT => "event",
        CompletionItemKind::OPERATOR => "operator",
        CompletionItemKind::TYPE_PARAMETER => "typeParameter",
        _ => {
            let number = serde_json::to_value(kind)
                .ok()
                .and_then(|value| value.as_i64())
                .unwrap_or(0);
            return format!("unknown({number})");
        }
    }
    .to_owned()
}

fn warn(warnings: &mut Vec<Warning>, code: &str, message: String) {
    super::convert::push_warning(warnings, code, message);
}
