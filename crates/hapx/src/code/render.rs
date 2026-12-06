// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Render one [`QueryResult`] to stdout, with diagnostics on stderr.
//!
//! stdout is exactly the requested result: the human lines for the default
//! mode, or the complete JSON document for `--json`/`--jq`. Warnings, the
//! failure reason and every external command line go to stderr, so a caller can
//! always parse stdout without stripping status text. `--quiet` suppresses the
//! human warnings and status text, never the result or the exit code.

use std::path::Path;

use anyhow::Result;

use crate::{context::Context, output::JsonOutput};

use super::{
    edit_plan::EditPlan,
    result::{
        IndexReport, MatchReport, NameQueryReport, QueryAnswer, QueryResult, Status, SymbolReport,
    },
    target::QueryKind,
};

/// What the command layer must write and exit with.
#[derive(Debug)]
pub(crate) struct Outcome {
    pub exit: i32,
    pub stdout: String,
}

/// Render the result, emitting warnings and the failure reason on stderr.
pub(crate) fn outcome(
    result: &QueryResult,
    json: Option<&JsonOutput>,
    context: &Context,
) -> Result<Outcome> {
    match result.status {
        Status::Ok | Status::Empty | Status::Incomplete | Status::Ambiguous => {}
        Status::Unsupported | Status::Timeout | Status::Cancelled | Status::Failed => {
            let message = result
                .warnings
                .first()
                .map(|warning| warning.message.as_str())
                .unwrap_or("the query did not produce an answer");
            crate::output::error(format_args!(
                "hapx code {}: {}",
                result.query.as_str(),
                message
            ));
        }
    }
    if !context.quiet {
        for warning in &result.warnings {
            crate::output::warning(context, format!("{}: {}", warning.code, warning.message));
        }
    }
    let stdout = match json {
        Some(json) => {
            let value = serde_json::to_value(result)?;
            json.format(&value)?
        }
        None => human(result),
    };
    Ok(Outcome {
        exit: result.status.exit_code(),
        stdout,
    })
}

fn human(result: &QueryResult) -> String {
    let project_root = Path::new(&result.project.root);
    let target = target_label(result, project_root);
    match (&result.status, &result.result) {
        (Status::Unsupported | Status::Timeout | Status::Cancelled | Status::Failed, _) => {
            String::new()
        }
        (_, None) if result.query == QueryKind::Hover => {
            format!("No hover information at {target}\n")
        }
        (_, Some(QueryAnswer::Hover { contents, .. })) => {
            if contents.value.is_empty() {
                format!("No hover information at {target}\n")
            } else {
                let mut text = contents.value.clone();
                text.push('\n');
                text
            }
        }
        (_, Some(QueryAnswer::Locations { locations })) => {
            if locations.is_empty() {
                format!(
                    "No {} at {target}\n",
                    if result.query == QueryKind::Definition {
                        "definitions"
                    } else {
                        "references"
                    }
                )
            } else {
                let mut text = String::new();
                for location in locations {
                    text.push_str(&location_label(location, project_root));
                    text.push('\n');
                }
                text
            }
        }
        (_, Some(QueryAnswer::Symbols { symbols })) => {
            if symbols.is_empty() {
                format!("No symbols in {target}\n")
            } else {
                let mut text = String::new();
                for symbol in symbols {
                    render_symbol(symbol, 0, &mut text);
                }
                text
            }
        }
        (_, Some(QueryAnswer::Matches { matches, .. })) => {
            if matches.is_empty() {
                format!("No declarations matching {target}\n")
            } else {
                let mut text = String::new();
                for entry in matches {
                    text.push_str(&match_label(entry, project_root));
                    text.push('\n');
                }
                text
            }
        }
        (
            _,
            Some(QueryAnswer::Candidates {
                query,
                candidates,
                index,
            }),
        ) => candidates_text(result.status, query, candidates, index, project_root),
        (
            _,
            Some(QueryAnswer::Completion {
                items,
                is_incomplete,
            }),
        ) => {
            if items.is_empty() {
                format!("No completions at {target}\n")
            } else {
                let mut text = String::new();
                for item in items {
                    text.push_str(&item.label);
                    if let Some(kind) = &item.kind {
                        text.push_str("  ");
                        text.push_str(kind);
                    }
                    if let Some(detail) = &item.detail {
                        text.push_str("  ");
                        text.push_str(detail);
                    }
                    if let Some(plan) = &item.plan {
                        text.push_str("  [");
                        text.push_str(&plan_summary(plan));
                        text.push(']');
                    }
                    text.push('\n');
                }
                if *is_incomplete {
                    text.push_str("(the backend reported the candidate list incomplete)\n");
                }
                text
            }
        }
        (_, Some(QueryAnswer::Rename { new_name, plan })) => {
            rename_text(new_name, plan, project_root)
        }
        (_, None) if result.query == QueryKind::Rename => {
            format!("No rename edits at {target}\n")
        }
        (_, None) => String::new(),
    }
}

/// The human form of a name target that did not resolve. The candidates are
/// printed with the same fields as a `symbol` match, so a caller can add the
/// constraint that picks one.
fn candidates_text(
    status: Status,
    query: &NameQueryReport,
    candidates: &[MatchReport],
    index: &IndexReport,
    project_root: &Path,
) -> String {
    match status {
        Status::Empty => format!("No declarations matching {}\n", query.name),
        Status::Ambiguous => {
            let mut text = format!(
                "Multiple declarations match {}; add --file, --module, --kind, --owner or an \
                 owner-qualified name:\n",
                query.name
            );
            for candidate in candidates {
                text.push_str(&match_label(candidate, project_root));
                text.push('\n');
            }
            text
        }
        Status::Incomplete => {
            let mut text = format!(
                "The declaration index is incomplete; {} was not resolved to one declaration:\n",
                query.name
            );
            for candidate in candidates {
                text.push_str(&match_label(candidate, project_root));
                text.push('\n');
            }
            for reason in &index.reasons {
                text.push_str(&format!("  {}: {}\n", reason.code, reason.message));
            }
            text
        }
        _ => String::new(),
    }
}

fn plan_summary(plan: &EditPlan) -> String {
    let mut text = format!(
        "{} file(s), {} edit(s)",
        plan.limits.files, plan.limits.edits
    );
    if plan.applicable {
        text.push_str(", applicable");
    } else {
        text.push_str(", preview only: ");
        text.push_str(&plan.reasons.join(", "));
    }
    text
}

fn rename_text(new_name: &str, plan: &EditPlan, project_root: &Path) -> String {
    let mut text = format!("rename to {new_name}: {}\n", plan_summary(plan));
    for file in &plan.files {
        let path = display_path(&file.file, project_root);
        for edit in &file.edits {
            text.push_str(&format!(
                "{}:{}:{} -> {}\n",
                path,
                edit.range.start.line,
                edit.range.start.column,
                edit.new_text.replace('\n', "\\n")
            ));
        }
    }
    text
}

fn target_label(result: &QueryResult, project_root: &Path) -> String {
    if let Some(name) = &result.target.name {
        return name.clone();
    }
    let file = result
        .target
        .file
        .as_deref()
        .map(|file| display_path(file, project_root))
        .unwrap_or_default();
    match result.target.at {
        Some(at) => format!("{file}:{}:{}", at.line, at.column),
        None => file,
    }
}

/// One stable result line: kind, qualified name, location, source, module and
/// content version. The same order the JSON array uses.
fn match_label(entry: &MatchReport, project_root: &Path) -> String {
    let path = display_path(&entry.file, project_root);
    let mut text = format!(
        "{} {}  {}:{}:{}  {}  {}",
        entry.kind,
        entry.qualified_name,
        path,
        entry.range.start.line,
        entry.range.start.column,
        entry.source,
        entry.content_version
    );
    if let Some(module) = &entry.module {
        text.push_str("  module=");
        text.push_str(module);
    }
    if let Some(owner) = &entry.owner {
        text.push_str("  owner=");
        text.push_str(owner);
    }
    text
}

fn display_path(path: &str, project_root: &Path) -> String {
    Path::new(path)
        .strip_prefix(project_root)
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| path.to_owned())
}

fn location_label(location: &super::result::LocationReport, project_root: &Path) -> String {
    let path = location
        .file
        .as_deref()
        .map(|file| display_path(file, project_root))
        .unwrap_or_else(|| location.uri.clone());
    match location.range {
        Some(range) => format!("{path}:{}:{}", range.start.line, range.start.column),
        None => path,
    }
}

fn render_symbol(symbol: &SymbolReport, depth: usize, text: &mut String) {
    for _ in 0..depth {
        text.push_str("  ");
    }
    text.push_str(&symbol.kind);
    text.push(' ');
    text.push_str(&symbol.name);
    if let Some(range) = symbol.selection_range.or(symbol.range) {
        text.push_str(&format!("  {}:{}", range.start.line, range.start.column));
    }
    if let Some(detail) = &symbol.detail {
        text.push_str("  ");
        text.push_str(detail);
    }
    text.push('\n');
    for child in &symbol.children {
        render_symbol(child, depth + 1, text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_relative_paths_strip_the_root() {
        assert_eq!(
            display_path("/work/app/entry/Index.ets", Path::new("/work/app")),
            "entry/Index.ets"
        );
        assert_eq!(
            display_path("/other/Index.ets", Path::new("/work/app")),
            "/other/Index.ets"
        );
    }
}
