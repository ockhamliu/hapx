// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx code`: file-position language queries for terminals and agents.
//!
//! # One query, four layers
//!
//! * [`discover`] reads the target text (or the one-shot stdin overlay), the
//!   HarmonyOS project and the selected backend. It is the only layer that
//!   reads user state.
//! * [`plan`] validates the CLI position against that text and freezes an
//!   immutable [`plan::QueryPlan`]. It performs no IO.
//! * [`native`] and [`deveco`] execute the plan. The native backend queries a
//!   frozen [`arkts_lsp::analysis::AnalysisSnapshot`]; the default backend
//!   starts one bounded DevEco LSP session and stops it again.
//! * [`render`] turns the one versioned [`result::QueryResult`] into stdout
//!   (human or JSON/jq). Diagnostics and external command lines stay on stderr.
//!
//! The command layer is a thin clap adapter in `commands/code.rs`.
//!
//! # Read-only edit plans
//!
//! `completion` and `rename` still write nothing. Each returns the shared
//! [`edit_plan::EditPlan`] (`hapx-code-edit-plan/1`): per-file baselines,
//! non-overlapping sorted edits and an explicit applicability statement for
//! the later `apply` step.
//!
//! # Reuse
//!
//! With `--experimental`, a query the host dispatches is answered by one
//! short-lived standard LSP session on the user-global `hapx serve lsp-host`
//! ([`host`]). The session's overlay is this invocation's text only; it is
//! closed with `shutdown`/`exit` and never stops the host. Reuse requires the
//! host's canonical project root, SDK and (when it reports one) DevEco
//! toolchain root to match this invocation; another analysis configuration
//! falls back to standalone with a diagnosis instead of being adopted. The
//! default DevEco backend never connects (a native host is not a DevEco
//! answer), and `--standalone` never contacts a host at all. The JSON `mode`
//! field says which path produced the document.
//!
//! # Non-goals
//!
//! This release never starts a resident service, never reads or overwrites an
//! editor's unsaved overlay, never writes a project file and never retries a
//! submitted query on another connection.

mod completion;
mod convert;
mod coords;
mod deveco;
mod discover;
mod edit_plan;
mod host;
mod native;
mod plan;
mod render;
mod result;
mod symbol_search;
mod symbol_target;
mod target;

use anyhow::Result;

use crate::{context::Context, interrupt, output::JsonOutput};

pub(crate) use plan::QueryRequest;
pub(crate) use render::Outcome;
pub(crate) use target::{NameQuery, QueryKind, QueryTarget, ScalarPosition};

use result::{ContentReport, ProjectReport, ResultMeta, TargetReport};

/// The declared top-level fields, used by the shared `--jq` diagnostic.
pub(crate) const JSON_FIELDS: &[crate::output::Field] = &[
    crate::output::field("schema", "string", "the versioned document identifier"),
    crate::output::field(
        "query",
        "string",
        "hover, definition, references, symbols, symbol, completion or rename",
    ),
    crate::output::field(
        "mode",
        "string",
        "the actual execution mode: standalone or sharedHost",
    ),
    crate::output::field("backend", "string", "the actual backend"),
    crate::output::field(
        "target",
        "object",
        "the queried file and position, the requested declaration name, and the declaration a \
         --symbol target resolved to",
    ),
    crate::output::field("project", "object", "the project root"),
    crate::output::field(
        "content",
        "object",
        "the target content source and sha256, or the indexed corpus digest for symbol",
    ),
    crate::output::field("positionEncoding", "string", "the wire coordinate encoding"),
    crate::output::field(
        "status",
        "string",
        "ok, empty, incomplete, ambiguous, cancelled, timeout, unsupported or failed",
    ),
    crate::output::field("complete", "boolean", "whether the answer is complete"),
    crate::output::field("warnings", "array", "non-fatal contract notes"),
    crate::output::field(
        "result",
        "object|null",
        "the query-specific payload; hover/locations/symbols/matches/candidates/completion/rename",
    ),
];

/// Run one parsed request through discovery, plan, execution and rendering.
pub(crate) fn run(
    request: QueryRequest,
    context: &Context,
    json: Option<&JsonOutput>,
) -> Result<Outcome> {
    if request.target.name().is_some() {
        return match request.kind {
            QueryKind::Symbol => symbol_search::run(&request, context, json),
            _ => symbol_target::run(&request, context, json),
        };
    }
    let discovery = discover::discover(
        &request,
        &context.cwd,
        context.requested_toolchain.as_deref(),
    )?;
    let plan = plan::QueryPlan::build(&request, discovery)?;
    let shared = !request.standalone
        && request.experimental
        && request.sdk_root.is_none()
        && matches!(plan.backend, plan::BackendPlan::Native { .. })
        && host::serves(plan.kind);
    let mut diagnostics = Vec::new();
    let mut result = if shared {
        match host::execute(&plan, &interrupt::token(), context) {
            host::HostOutcome::Answered(result) => *result,
            host::HostOutcome::Fallback(warnings) => {
                diagnostics = warnings;
                standalone(
                    &plan,
                    request.standalone,
                    request.sdk_root.is_some(),
                    true,
                    context,
                )
            }
        }
    } else {
        standalone(
            &plan,
            request.standalone,
            request.sdk_root.is_some(),
            false,
            context,
        )
    };
    // A host diagnostic explains why this answer came from the standalone
    // backend; it belongs after the backend's own warnings so a failure reason
    // stays the primary message.
    result.warnings.extend(diagnostics);
    render::outcome(&result, json, context)
}

/// Execute the documented independent path.
fn standalone(
    plan: &plan::QueryPlan,
    standalone: bool,
    explicit_sdk: bool,
    host_attempted: bool,
    context: &Context,
) -> result::QueryResult {
    if context.verbose {
        crate::output::detail(context, "execution mode: standalone");
        if standalone {
            crate::output::detail(
                context,
                "--standalone was requested; the shared lsp-host is not contacted",
            );
        } else if host_attempted {
            crate::output::detail(
                context,
                "the shared lsp-host did not produce an answer; the run is independent",
            );
        } else if !matches!(plan.backend, plan::BackendPlan::Native { .. }) {
            crate::output::detail(
                context,
                "the shared lsp-host is a native preview; the default DevEco backend runs \
                 independently",
            );
        } else if explicit_sdk {
            crate::output::detail(
                context,
                "an explicit --sdk-root selects the standalone SDK; the shared lsp-host is not \
                 contacted",
            );
        } else {
            crate::output::detail(
                context,
                "the shared lsp-host does not serve this query; the run is independent",
            );
        }
        if let plan::BackendPlan::Deveco {
            node,
            entry,
            sdk_root,
            ..
        } = &plan.backend
        {
            crate::output::command(
                context,
                format!(
                    "{} {} --stdio (cwd {}, sdk {})",
                    node.display(),
                    entry.display(),
                    plan.project_root.display(),
                    sdk_root.display()
                ),
            );
        }
    }
    match &plan.backend {
        plan::BackendPlan::Native { .. } => native::execute(plan, interrupt::token()),
        plan::BackendPlan::Deveco { .. } => deveco::execute(plan, interrupt::token()),
    }
}

/// The facts every result document shares.
fn result_meta(
    plan: &plan::QueryPlan,
    backend: result::Backend,
    position_encoding: coords::WireEncoding,
    mode: result::Mode,
) -> ResultMeta {
    ResultMeta {
        query: plan.kind,
        mode,
        backend,
        target: TargetReport {
            file: Some(
                arkts_lsp::text::normalize_path_spelling(&plan.file)
                    .display()
                    .to_string(),
            ),
            at: plan.at(),
            name: None,
            resolved: None,
        },
        project: ProjectReport {
            root: arkts_lsp::text::normalize_path_spelling(&plan.project_root)
                .display()
                .to_string(),
        },
        content: ContentReport {
            source: plan.content.source,
            sha256: plan.content.sha256.clone(),
            bytes: plan.content.text.len(),
        },
        position_encoding,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_identifier_is_stable() {
        assert_eq!(result::SCHEMA, "hapx-code-query/1");
    }
}
