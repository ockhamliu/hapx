// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx code symbol`: project-wide declaration search by name.
//!
//! Unlike the four file-position queries, this query has no target file and no
//! protocol backend. It loads the project into the analysis crate's frozen
//! snapshot and reads the **analysis-owned** declaration index
//! ([`arkts_lsp::analysis::SymbolIndex`]) — the same generation a service
//! snapshot answers from — so the standalone build cannot drift from a reused
//! one. The DevEco backend is deliberately never started: its `workspace/symbol`
//! is a server-defined substring query and cannot prove exact declarations, the
//! `const`-by-declaration rule, or the scope/kind filters this command
//! documents.
//!
//! Discovery reads the project root (and an optional SDK root); plan slicing is
//! the index build itself, which the analysis crate owns. This module only
//! converts the index's scalar ranges into the shared `hapx-code-query/1`
//! document and maps the index's completeness account onto the existing status
//! contract.

use std::{path::PathBuf, sync::Arc, time::Instant};

use anyhow::Result;
use arkts_lsp::{
    analysis::{
        SymbolIndex, SymbolIndexStop, SymbolMatchMode, SymbolQuery, SymbolScalarRange,
        SymbolScopeSet,
    },
    base_db::FsLoaderIo,
    project::model::ProjectModel,
    resolution::sdk::SdkModel,
};

use crate::{
    context::Context,
    interrupt,
    output::{JsonOutput, UsageError},
    toolchain::ToolchainStore,
};

use super::{
    QueryRequest,
    convert::push_warning,
    coords::{ScalarRange, WireEncoding},
    render::Outcome,
    result::{
        Backend, ContentReport, ContentSource, IndexInputsReport, IndexReport, MatchReport, Mode,
        NameQueryReport, ProjectReport, QueryAnswer, QueryResult, ResultMeta, Status, TargetReport,
        Warning,
    },
    target::QueryKind,
};

/// Run one name query through discovery, the analysis index and rendering.
pub(crate) fn run(
    request: &QueryRequest,
    context: &Context,
    json: Option<&JsonOutput>,
) -> Result<Outcome> {
    let Some(name) = request.target.name() else {
        return Err(UsageError("`hapx code symbol` requires a declaration name".to_owned()).into());
    };
    let project = discover_project(request, context)?;
    let project_root = project.root.clone();
    // An explicit root is validated whenever given; the SDK is only loaded
    // when the caller asked for its declarations, because a project/dependency
    // search must not scan an installation it never reads.
    if let Some(root) = &request.sdk_root
        && !root.is_dir()
    {
        return Err(UsageError(format!(
            "--sdk-root {} is not an existing directory",
            root.display()
        ))
        .into());
    }
    let sdk_root = if name.scopes.sdk {
        discover_sdk_root(request, &project_root)?
    } else {
        None
    };
    if context.verbose {
        crate::output::detail(context, "execution mode: standalone");
        crate::output::detail(
            context,
            format!(
                "declaration index over {} (scopes: {})",
                project_root.display(),
                scope_names(name.scopes).join(", ")
            ),
        );
    }
    let cancel = interrupt::token();
    let project = ProjectModel::discover_with_error(&project_root)
        .map_err(|error| UsageError(format!("{error:#}")))?
        .with_language_mode_override(request.language_mode);
    let sdk = match &sdk_root {
        Some(root) => SdkModel::load(&FsLoaderIo, root.clone()),
        None => SdkModel::empty(),
    };
    let mut host = arkts_lsp::analysis::AnalysisHost::new(Arc::new(project), Arc::new(sdk))
        .with_load_budget(arkts_lsp::analysis::loader::LoadBudget::default());
    let load_cancel = cancel.clone();
    host.begin_project_build_with_cancellation(move || load_cancel.is_cancelled());
    let load = host.run_project_build();
    let snapshot = host.snapshot().with_cancellation(cancel.clone());
    let deadline = Instant::now().checked_add(request.timeout);
    let index = snapshot.symbol_index_with(name.scopes, name.limits, deadline);

    let mut warnings = Vec::new();
    if load.report.truncated {
        push_warning(
            &mut warnings,
            "project-truncated",
            "the project load budget cut the input closure; the index is bounded by the files \
             that loaded",
        );
    }
    if !load.report.failures.is_empty() {
        push_warning(
            &mut warnings,
            "project-input-failures",
            format!(
                "{} project input(s) could not be read or listed; declarations may be missing",
                load.report.failures.len()
            ),
        );
    }
    for gap in &index.gaps {
        push_warning(&mut warnings, gap.code.clone(), gap.message.clone());
    }

    let search = SymbolQuery {
        requested: name.name.clone(),
        mode: if name.fuzzy {
            SymbolMatchMode::Fuzzy
        } else {
            SymbolMatchMode::Exact
        },
        kinds: name.kinds.clone(),
        file: name
            .file
            .as_ref()
            .map(|file| resolve_file(file, &context.cwd)),
        module: name.module.clone(),
        owner: name.owner.clone(),
        scopes: name.scopes,
        include_locals: name.file.is_some(),
    };
    let matches = index.search(&search);
    let stopped = index.stop;
    let cancelled = cancel.is_cancelled();
    let status = if stopped == Some(SymbolIndexStop::Timeout) {
        Status::Timeout
    } else if stopped == Some(SymbolIndexStop::Cancelled) || cancelled {
        Status::Cancelled
    } else if !index.complete() {
        Status::Incomplete
    } else if matches.is_empty() {
        Status::Empty
    } else {
        Status::Ok
    };
    let metadata = ResultMeta {
        query: QueryKind::Symbol,
        mode: Mode::Standalone,
        backend: Backend::Native,
        target: TargetReport {
            file: None,
            at: None,
            name: Some(name.name.clone()),
            resolved: None,
        },
        project: ProjectReport {
            root: arkts_lsp::text::normalize_path_spelling(&project_root)
                .display()
                .to_string(),
        },
        // The indexed corpus, not one target file: its digest is what a caller
        // compares to detect a stale answer.
        content: ContentReport {
            source: ContentSource::Disk,
            sha256: index.corpus_digest.clone(),
            bytes: index.corpus_bytes,
        },
        position_encoding: WireEncoding::Utf16,
    };
    let answer = QueryAnswer::Matches {
        query: Box::new(name_query_report(name, &context.cwd)),
        matches: matches.into_iter().map(match_report).collect(),
        index: Box::new(index_report(&index)),
    };
    super::render::outcome(
        &QueryResult::new(metadata, status, warnings, Some(answer)),
        json,
        context,
    )
}

/// The requested name and the filters it was interpreted with, shared by the
/// `symbol` search and the name-target navigation documents.
pub(super) fn name_query_report(
    name: &super::target::NameQuery,
    cwd: &std::path::Path,
) -> NameQueryReport {
    NameQueryReport {
        name: name.name.clone(),
        match_mode: if name.fuzzy { "fuzzy" } else { "exact" }.to_owned(),
        kinds: name
            .kinds
            .iter()
            .map(|kind| kind.as_str().to_owned())
            .collect(),
        file: name
            .file
            .as_ref()
            .map(|file| resolve_file(file, cwd).display().to_string()),
        module: name.module.clone(),
        owner: name.owner.clone(),
        scopes: scope_names(name.scopes),
        include_locals: name.file.is_some(),
    }
}

/// The searched corpus and the reasons it may not be the whole answer.
pub(super) fn index_report(index: &SymbolIndex) -> IndexReport {
    IndexReport {
        scopes: scope_names(index.scopes),
        files: index.files.len(),
        symbols: index.entries.len(),
        complete: index.complete(),
        truncated: index.truncated,
        stopped: index.stop.map(|stop| match stop {
            SymbolIndexStop::Cancelled => "cancelled".to_owned(),
            SymbolIndexStop::Timeout => "timeout".to_owned(),
        }),
        reasons: index
            .gaps
            .iter()
            .map(|gap| Warning::new(gap.code.clone(), gap.message.clone()))
            .collect(),
        inputs: IndexInputsReport {
            targets: index.inputs.targets,
            loaded: index.inputs.loaded,
            truncated: index.inputs.truncated,
            failures: index.inputs.failures,
            complete: index.inputs.complete,
        },
    }
}

pub(super) fn scope_names(scopes: SymbolScopeSet) -> Vec<String> {
    scopes
        .iter()
        .map(|scope| scope.as_str().to_owned())
        .collect()
}

pub(super) fn match_report(entry: arkts_lsp::analysis::SymbolIndexEntry) -> MatchReport {
    MatchReport {
        name: entry.name,
        qualified_name: entry.qualified_name,
        kind: entry.kind.as_str().to_owned(),
        module: entry.module,
        file: arkts_lsp::text::normalize_path_spelling(&entry.file)
            .display()
            .to_string(),
        source: entry.scope.as_str().to_owned(),
        range: scalar_range(entry.range),
        selection_range: scalar_range(entry.selection_range),
        content_version: entry.content_version,
        owner: entry.owner,
        local: entry.local,
    }
}

fn scalar_range(range: SymbolScalarRange) -> ScalarRange {
    ScalarRange {
        start: super::target::ScalarPosition {
            line: range.start.line,
            column: range.start.column,
        },
        end: super::target::ScalarPosition {
            line: range.end.line,
            column: range.end.column,
        },
    }
}

/// The project a name query reads: `--project-path` when given, else discovery
/// upward from the working directory.
pub(super) fn discover_project(
    request: &QueryRequest,
    context: &Context,
) -> Result<crate::project::Project> {
    match &request.project_path {
        Some(root) => {
            if !root.is_dir() {
                return Err(UsageError(format!(
                    "--project-path {} is not an existing directory",
                    root.display()
                ))
                .into());
            }
            crate::project::Project::discover(root)
                .map_err(|error| UsageError(format!("{error:#}")).into())
        }
        None => crate::project::Project::discover(&context.cwd)
            .map_err(|error| UsageError(format!("{error:#}")).into()),
    }
}

/// The SDK declaration root the native analysis should load; absent when no
/// toolchain SDK is available. The index reports that absence as a gap when the
/// `sdk` scope was requested.
fn discover_sdk_root(
    request: &QueryRequest,
    project_root: &std::path::Path,
) -> Result<Option<PathBuf>> {
    if let Some(root) = &request.sdk_root {
        if !root.is_dir() {
            return Err(UsageError(format!(
                "--sdk-root {} is not an existing directory",
                root.display()
            ))
            .into());
        }
        return Ok(Some(root.clone()));
    }
    let store = ToolchainStore::open()?;
    let Some(toolchain) = store.resolve_available(None, project_root)? else {
        return Ok(None);
    };
    match toolchain.sdk_root() {
        Ok(root) => Ok(Some(root)),
        Err(_) => Ok(None),
    }
}

pub(super) fn resolve_file(file: &std::path::Path, cwd: &std::path::Path) -> PathBuf {
    let absolute = if file.is_absolute() {
        file.to_path_buf()
    } else {
        cwd.join(file)
    };
    absolute.canonicalize().unwrap_or(absolute)
}
