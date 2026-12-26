// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! `hapx code hover|definition|references --symbol NAME`: one declaration
//! resolved by name, then the existing position query at that declaration.
//!
//! Resolution is the analysis-owned [`ResolvedSymbolTarget`] over the same
//! frozen snapshot the query reads, so the declaration located by name and the
//! declaration the query answers are one snapshot generation. The DevEco
//! backend is not asked: it has no declaration index and cannot prove the
//! same-snapshot identity, so a name target without `--experimental` is
//! `unsupported` instead of silently switching backends.
//!
//! Zero matches, several matches and an incomplete index never pick a
//! declaration: they return the candidate set with the index's completeness
//! account, so the caller can add `--file`, `--module`, `--kind`, `--owner` or
//! an owner-qualified name. A resolved declaration outside the snapshot's
//! published file table is `unsupported` rather than queried against a file the
//! snapshot cannot see.

use std::{path::Path, sync::Arc, time::Instant};

use anyhow::Result;
use arkts_lsp::{
    analysis::{
        ResolvedSymbolTarget, SymbolIndex, SymbolIndexStop, SymbolMatchMode, SymbolQuery,
        SymbolScalarPosition,
    },
    features,
};
use sha2::{Digest as _, Sha256};

use crate::{
    context::Context,
    interrupt,
    output::{JsonOutput, UsageError},
};

use super::{
    QueryRequest,
    convert::{self, TextStore},
    coords::{TextCoordinates, WireEncoding},
    discover::{self, BackendDiscovery},
    edit_plan::{self, PlanEnvironment, PlanMode},
    native::{self, LoadedSnapshot},
    render::{self, Outcome},
    result::{
        Backend, ContentReport, ContentSource, ProjectReport, QueryAnswer, QueryResult, ResultMeta,
        Status, TargetReport, Warning,
    },
    symbol_search,
    target::{NameQuery, QueryKind, ScalarPosition},
};

/// Run one name-targeted navigation query.
pub(crate) fn run(
    request: &QueryRequest,
    context: &Context,
    json: Option<&JsonOutput>,
) -> Result<Outcome> {
    let Some(name) = request.target.name() else {
        return Err(UsageError("a name target requires --symbol NAME".to_owned()).into());
    };
    if !request.kind.needs_position() || request.kind == QueryKind::Completion {
        return Err(UsageError(format!(
            "`hapx code {}` does not take a name target",
            request.kind
        ))
        .into());
    }
    let project = symbol_search::discover_project(request, context)?;
    let project_root = project.root.clone();
    let document = TargetDocument {
        request,
        name,
        project_root: &project_root,
        json,
        context,
    };
    if !request.experimental {
        return document.unsupported_backend();
    }
    let backend =
        discover::discover_native(request, context.requested_toolchain.as_deref(), &project)?;
    let (sdk_root, sdk_warning) = match backend {
        BackendDiscovery::Native {
            sdk_root,
            sdk_warning,
            ..
        } => (sdk_root, sdk_warning),
        BackendDiscovery::Deveco { .. } => {
            return Err(
                UsageError("the native name target resolved a DevEco backend".to_owned()).into(),
            );
        }
    };
    let plan_sdk_root = sdk_root.clone();
    let cancel = interrupt::token();
    if cancel.is_cancelled() {
        return document.status(
            Status::Cancelled,
            "symbol-target-cancelled",
            "the run was cancelled before the project snapshot loaded",
        );
    }
    let loaded = match native::load_snapshot(
        &project_root,
        sdk_root,
        sdk_warning,
        None,
        request.language_mode,
        &cancel,
    ) {
        Ok(loaded) => loaded,
        Err((mut warnings, message)) => {
            warnings.push(Warning::new("project-load", message));
            return document.failed(Status::Failed, warnings);
        }
    };
    let LoadedSnapshot {
        snapshot,
        warnings: mut load_warnings,
        sdk_available,
    } = loaded;
    let mut warnings = Vec::new();
    warnings.append(&mut load_warnings);

    let deadline = Instant::now().checked_add(request.timeout);
    let query = SymbolQuery {
        requested: name.name.clone(),
        mode: SymbolMatchMode::Exact,
        kinds: name.kinds.clone(),
        file: name
            .file
            .as_ref()
            .map(|file| symbol_search::resolve_file(file, &context.cwd)),
        module: name.module.clone(),
        owner: name.owner.clone(),
        scopes: name.scopes,
        include_locals: name.file.is_some(),
    };
    let target = ResolvedSymbolTarget::resolve(&snapshot, &query, name.limits, deadline);
    for gap in &target.index.gaps {
        convert::push_warning(&mut warnings, gap.code.clone(), gap.message.clone());
    }
    // The entries and the query must describe one snapshot generation. A
    // consumer that holds a stale resolution re-resolves instead of answering
    // from an identity the snapshot no longer has.
    if target.revision != snapshot.revision {
        return document.status(
            Status::Failed,
            "stale-target",
            "the declaration resolution and the query snapshot differ; re-run the query",
        );
    }

    let stopped = target.index.stop;
    // The one production "unique and complete" decision. The status branches
    // below only label why a non-unique target cannot run the query; the
    // declaration itself always comes from `unique()`.
    let unique = target.unique();
    let status = if stopped == Some(SymbolIndexStop::Timeout) {
        warnings.insert(
            0,
            Warning::new(
                "index-timeout",
                "the declaration index build did not finish within the query bound; the target was \
                 not resolved",
            ),
        );
        Some(Status::Timeout)
    } else if stopped == Some(SymbolIndexStop::Cancelled) || cancel.is_cancelled() {
        warnings.insert(
            0,
            Warning::new(
                "index-cancelled",
                "the declaration index build was cancelled; the target was not resolved",
            ),
        );
        Some(Status::Cancelled)
    } else if !target.index.complete() {
        Some(Status::Incomplete)
    } else if target.matches.is_empty() {
        Some(Status::Empty)
    } else if unique.is_none() {
        Some(Status::Ambiguous)
    } else {
        None
    };
    if let Some(status) = status {
        return document.candidates(status, &target, warnings);
    }

    let entry = unique
        .expect("a complete index with one match resolves to a unique declaration")
        .clone();
    let index = target.index;
    let Some(file_id) = entry.file_id else {
        return document.unsupported_declaration(&entry, &index, warnings);
    };
    let Some(uri) = snapshot.uri(file_id).map(str::to_owned) else {
        return document.unsupported_declaration(&entry, &index, warnings);
    };
    let Some(parsed) = snapshot.parse_uri(&uri) else {
        return document.unsupported_declaration(&entry, &index, warnings);
    };
    let text = parsed.text.text();
    let start = u32::from(entry.selection.start()) as usize;
    let end = u32::from(entry.selection.end()) as usize;
    let Some(token) = text.get(start..end) else {
        return document.stale_declaration();
    };
    if token != entry.name.as_str() {
        return document.stale_declaration();
    }
    if sha256_hex(text) != entry.content_version {
        return document.stale_declaration();
    }
    let coordinates = TextCoordinates::new(text);
    let wire = coordinates.wire_position(start, WireEncoding::Utf16);
    let position = lsp_types::Position {
        line: wire.line,
        character: wire.character,
    };
    let mut store = TextStore::new(entry.file.clone(), Arc::from(text));
    if request.kind == QueryKind::Rename {
        let Some(new_name) = request.new_name.as_deref() else {
            return document.status(
                Status::Failed,
                "rename-name-missing",
                "rename needs --new-name NAME",
            );
        };
        let inputs_complete = snapshot.project_inputs_complete();
        if !inputs_complete {
            convert::push_warning(
                &mut warnings,
                "snapshot-incomplete",
                "the snapshot does not hold every project target; the plan's coverage records it",
            );
        }
        if !sdk_available {
            convert::push_warning(
                &mut warnings,
                "sdk-incomplete",
                "no SDK declarations were loaded; the plan's coverage records it",
            );
        }
        let target = TargetReport {
            file: Some(
                arkts_lsp::text::normalize_path_spelling(&entry.file)
                    .display()
                    .to_string(),
            ),
            at: Some(scalar_position(entry.selection_range.start)),
            name: Some(name.name.clone()),
            resolved: Some(Box::new(symbol_search::match_report(entry.clone()))),
        };
        let content = ContentReport {
            source: ContentSource::Disk,
            sha256: entry.content_version.clone(),
            bytes: text.len(),
        };
        let edit = match features::rename::rename(&snapshot, &uri, position, new_name) {
            Ok(Some(edit)) => edit,
            Ok(None) => {
                return document.render(
                    Backend::Native,
                    target,
                    content,
                    Status::Empty,
                    warnings,
                    None,
                );
            }
            Err(features::rename::RenameError::Invalid(error)) => {
                warnings.insert(0, Warning::new("rename-invalid-target", error.0));
                return document.render(
                    Backend::Native,
                    target,
                    content,
                    Status::Failed,
                    warnings,
                    None,
                );
            }
            Err(features::rename::RenameError::IncompleteProject(error)) => {
                warnings.insert(0, Warning::new("rename-refused", error.0));
                return document.render(
                    Backend::Native,
                    target,
                    content,
                    Status::Failed,
                    warnings,
                    None,
                );
            }
        };
        let environment = PlanEnvironment {
            project_root: &project_root,
            sdk_root: plan_sdk_root.as_deref(),
            target_file: &entry.file,
            target_text: text,
            target_source: ContentSource::Disk,
            encoding: WireEncoding::Utf16,
            server_view: false,
            session_complete: true,
            project_complete: inputs_complete,
            sdk_available,
        };
        let planned = match edit_plan::build_workspace_edit(&edit, &environment, PlanMode::Strict) {
            Ok(planned) => planned,
            Err(error) => {
                warnings.insert(0, Warning::new(error.code(), error.message()));
                return document.render(
                    Backend::Native,
                    target,
                    content,
                    error.status(),
                    warnings,
                    None,
                );
            }
        };
        if cancel.is_cancelled() {
            return document.render(
                Backend::Native,
                target,
                content,
                Status::Cancelled,
                warnings,
                None,
            );
        }
        if !planned.changed {
            convert::push_warning(
                &mut warnings,
                "rename-noop",
                format!("renaming to {new_name:?} would not change any file"),
            );
            return document.render(
                Backend::Native,
                target,
                content,
                Status::Empty,
                warnings,
                None,
            );
        }
        return document.render(
            Backend::Native,
            target,
            content,
            Status::Ok,
            warnings,
            Some(QueryAnswer::Rename {
                new_name: new_name.to_owned(),
                plan: planned,
            }),
        );
    }
    let answer = match request.kind {
        QueryKind::Hover => {
            features::hover::hover_as(&snapshot, &uri, position, lsp_types::MarkupKind::Markdown)
                .map(|hover| {
                    let protocol_range = hover.range.map(convert::lsp_range);
                    let range = protocol_range.and_then(|range| {
                        store.range(&uri, range, WireEncoding::Utf16, &mut warnings)
                    });
                    QueryAnswer::Hover {
                        contents: convert::hover_contents(hover.contents),
                        range,
                        protocol_range,
                    }
                })
        }
        QueryKind::Definition => {
            let locations = features::definition::definitions(&snapshot, &uri, position);
            Some(locations_answer(&mut store, &locations, &mut warnings))
        }
        QueryKind::References => {
            let locations = features::references::references(
                &snapshot,
                &uri,
                position,
                request.include_declaration,
            );
            Some(locations_answer(&mut store, &locations, &mut warnings))
        }
        _ => unreachable!("a name target only serves the three navigation queries"),
    };

    let inputs_complete = snapshot.project_inputs_complete();
    let complete = inputs_complete && sdk_available;
    if !inputs_complete {
        let counts = snapshot.input_completeness();
        convert::push_warning(
            &mut warnings,
            "snapshot-incomplete",
            format!(
                "the snapshot holds {} of {} project target(s){}; a whole-project answer is not \
                 proven",
                counts.loaded,
                counts.targets,
                if counts.truncated {
                    " (load truncated)"
                } else {
                    ""
                }
            ),
        );
    }
    if !sdk_available {
        convert::push_warning(
            &mut warnings,
            "sdk-incomplete",
            "no SDK declarations were loaded; answers that cross into an SDK declaration are \
             incomplete",
        );
    }
    let empty = match &answer {
        None => true,
        Some(QueryAnswer::Hover { contents, .. }) => contents.value.is_empty(),
        Some(QueryAnswer::Locations { locations }) => locations.is_empty(),
        Some(_) => false,
    };
    let status = if cancel.is_cancelled() {
        Status::Cancelled
    } else if !complete {
        Status::Incomplete
    } else if empty {
        Status::Empty
    } else {
        Status::Ok
    };
    let target_report = TargetReport {
        file: Some(
            arkts_lsp::text::normalize_path_spelling(&entry.file)
                .display()
                .to_string(),
        ),
        at: Some(scalar_position(entry.selection_range.start)),
        name: Some(name.name.clone()),
        resolved: Some(Box::new(symbol_search::match_report(entry.clone()))),
    };
    let content = ContentReport {
        source: ContentSource::Disk,
        sha256: entry.content_version.clone(),
        bytes: text.len(),
    };
    document.render(
        Backend::Native,
        target_report,
        content,
        status,
        warnings,
        answer,
    )
}

fn locations_answer(
    store: &mut TextStore,
    locations: &[lsp_types::Location],
    warnings: &mut Vec<Warning>,
) -> QueryAnswer {
    QueryAnswer::Locations {
        locations: locations
            .iter()
            .map(|location| {
                convert::location_report(
                    location.uri.as_str(),
                    convert::lsp_range(location.range),
                    WireEncoding::Utf16,
                    store,
                    warnings,
                )
            })
            .collect(),
    }
}

/// The rendering facts every name-target document shares. Bundling them keeps
/// the candidate/unsupported/status helpers at a readable arity.
struct TargetDocument<'a> {
    request: &'a QueryRequest,
    name: &'a NameQuery,
    project_root: &'a Path,
    json: Option<&'a JsonOutput>,
    context: &'a Context,
}

impl TargetDocument<'_> {
    /// The target report for a name that did not resolve to a queryable
    /// declaration.
    fn unresolved_target(&self) -> TargetReport {
        TargetReport {
            file: None,
            at: None,
            name: Some(self.name.name.clone()),
            resolved: None,
        }
    }

    fn render(
        &self,
        backend: Backend,
        target: TargetReport,
        content: ContentReport,
        status: Status,
        warnings: Vec<Warning>,
        answer: Option<QueryAnswer>,
    ) -> Result<Outcome> {
        let meta = ResultMeta {
            query: self.request.kind,
            mode: super::result::Mode::Standalone,
            backend,
            target,
            project: ProjectReport {
                root: arkts_lsp::text::normalize_path_spelling(self.project_root)
                    .display()
                    .to_string(),
            },
            content,
            position_encoding: WireEncoding::Utf16,
        };
        render::outcome(
            &QueryResult::new(meta, status, warnings, answer),
            self.json,
            self.context,
        )
    }

    /// The selected backend cannot resolve a name against the analysis
    /// snapshot.
    fn unsupported_backend(&self) -> Result<Outcome> {
        self.render(
            Backend::Deveco,
            self.unresolved_target(),
            ContentReport {
                source: ContentSource::Disk,
                sha256: String::new(),
                bytes: 0,
            },
            Status::Unsupported,
            vec![Warning::new(
                "symbol-target-backend",
                "a name target resolves and queries one in-process analysis snapshot; the DevEco \
                 backend has no declaration index. Pass --experimental.",
            )],
            None,
        )
    }

    /// A zero, multiple or incomplete match set: the candidates are the answer
    /// and no declaration is chosen.
    fn candidates(
        &self,
        status: Status,
        target: &ResolvedSymbolTarget,
        warnings: Vec<Warning>,
    ) -> Result<Outcome> {
        let answer = QueryAnswer::Candidates {
            query: Box::new(symbol_search::name_query_report(
                self.name,
                &self.context.cwd,
            )),
            candidates: target
                .matches
                .iter()
                .cloned()
                .map(symbol_search::match_report)
                .collect(),
            index: Box::new(symbol_search::index_report(&target.index)),
        };
        self.render(
            Backend::Native,
            self.unresolved_target(),
            ContentReport {
                source: ContentSource::Disk,
                sha256: target.index.corpus_digest.clone(),
                bytes: target.index.corpus_bytes,
            },
            status,
            warnings,
            Some(answer),
        )
    }

    /// The declaration resolved, but the snapshot cannot open the file that
    /// holds it (a dependency or SDK file the project load did not publish).
    fn unsupported_declaration(
        &self,
        entry: &arkts_lsp::analysis::SymbolIndexEntry,
        index: &SymbolIndex,
        warnings: Vec<Warning>,
    ) -> Result<Outcome> {
        let mut warnings = warnings;
        warnings.insert(
            0,
            Warning::new(
                "symbol-target-unpublished",
                format!(
                    "{} is not in the snapshot's published file table, so the native backend \
                     cannot open it without changing the snapshot; search with --scope project or \
                     open the file in a project that publishes it",
                    entry.file.display()
                ),
            ),
        );
        let target = TargetReport {
            file: Some(entry.file.display().to_string()),
            at: Some(scalar_position(entry.selection_range.start)),
            name: Some(self.name.name.clone()),
            resolved: Some(Box::new(symbol_search::match_report(entry.clone()))),
        };
        self.render(
            Backend::Native,
            target,
            ContentReport {
                source: ContentSource::Disk,
                sha256: index.corpus_digest.clone(),
                bytes: index.corpus_bytes,
            },
            Status::Unsupported,
            warnings,
            None,
        )
    }

    /// A resolved entry whose file text no longer carries the indexed name
    /// token.
    fn stale_declaration(&self) -> Result<Outcome> {
        self.status(
            Status::Failed,
            "stale-target",
            "the resolved declaration is not the indexed name token in the snapshot text; re-run \
             the query",
        )
    }

    fn status(&self, status: Status, code: &str, message: &str) -> Result<Outcome> {
        self.failed(status, vec![Warning::new(code, message)])
    }

    fn failed(&self, status: Status, warnings: Vec<Warning>) -> Result<Outcome> {
        self.render(
            Backend::Native,
            self.unresolved_target(),
            ContentReport {
                source: ContentSource::Disk,
                sha256: String::new(),
                bytes: 0,
            },
            status,
            warnings,
            None,
        )
    }
}

fn scalar_position(position: SymbolScalarPosition) -> ScalarPosition {
    ScalarPosition {
        line: position.line,
        column: position.column,
    }
}

fn sha256_hex(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.as_bytes());
    format!("{:x}", hasher.finalize())
}
