// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The `--experimental` backend: in-process queries over a frozen snapshot.
//!
//! The host loads the project's input closure once, opens the target file as
//! an overlay (the stdin overlay when `--content-stdin` was given, otherwise
//! the disk text discovery already read), and then hands the immutable
//! [`AnalysisSnapshot`] to the existing feature entry points. No second binder
//! or resolver exists here: `features::{hover, definition, references,
//! document_symbol}` are the same queries the native language server serves,
//! and they read the semantic facade the analysis crate owns.

use std::{path::Path, str::FromStr as _, sync::Arc};

use arkts_lsp::{
    analysis::{AnalysisHost, AnalysisSnapshot, loader::LoadBudget},
    base_db::FsLoaderIo,
    check::CancelToken,
    features,
    project::model::ProjectModel,
    resolution::sdk::SdkModel,
    text::Document,
};

use super::{
    completion,
    convert::{self, TextStore},
    coords::WireEncoding,
    edit_plan::{self, PlanEnvironment, PlanMode},
    plan::{BackendPlan, QueryPlan},
    result::{Backend, Mode, QueryAnswer, QueryResult, ResultMeta, Status, Warning},
    result_meta,
    target::QueryKind,
};

/// The frozen snapshot one native query reads, with the load's own warnings.
pub(super) struct LoadedSnapshot {
    pub snapshot: AnalysisSnapshot,
    pub warnings: Vec<Warning>,
    pub sdk_available: bool,
}

/// Load `project_root` and its SDK into a frozen snapshot.
///
/// `document` is the target overlay a position query opens before the snapshot
/// is taken; a name target passes `None` because the declaration index already
/// names a published file. A discovery failure is returned as a message; the
/// caller decides which status and warning code it maps to. A failure keeps
/// the warnings gathered before it so a caller does not lose the SDK fact.
pub(super) fn load_snapshot(
    project_root: &Path,
    sdk_root: Option<std::path::PathBuf>,
    sdk_warning: Option<String>,
    document: Option<Document>,
    language_mode: Option<arkts_lsp::syntax::LanguageMode>,
    cancel: &CancelToken,
) -> std::result::Result<LoadedSnapshot, (Vec<Warning>, String)> {
    let mut warnings = Vec::new();
    if let Some(message) = sdk_warning {
        convert::push_warning(&mut warnings, "sdk-unavailable", message);
    }
    let project = match ProjectModel::discover_with_error(project_root) {
        Ok(project) => project.with_language_mode_override(language_mode),
        Err(error) => {
            return Err((
                warnings,
                format!("the project could not be loaded: {error:#}"),
            ));
        }
    };
    let sdk_available = sdk_root.is_some();
    let sdk = match sdk_root {
        Some(root) => Arc::new(SdkModel::load(&FsLoaderIo, root)),
        None => Arc::new(SdkModel::empty()),
    };
    let mut host =
        AnalysisHost::new(Arc::new(project), sdk).with_load_budget(LoadBudget::default());
    // The load observes the same token as the query, so Ctrl-C stops at the
    // loader's own batch checkpoint instead of after a whole-project read.
    let load_cancel = cancel.clone();
    host.begin_project_build_with_cancellation(move || load_cancel.is_cancelled());
    let load = host.run_project_build();
    if load.report.truncated {
        convert::push_warning(
            &mut warnings,
            "project-truncated",
            "the project load budget cut the input closure; cross-file answers are bounded by \
             the files that loaded",
        );
    }
    if !load.report.failures.is_empty() {
        convert::push_warning(
            &mut warnings,
            "project-input-failures",
            format!(
                "{} project input(s) could not be read or listed; cross-file answers may miss \
                 declarations",
                load.report.failures.len()
            ),
        );
    }
    if let Some(document) = document {
        host.open_document(document);
    }
    let snapshot = host.snapshot().with_cancellation(cancel.clone());
    Ok(LoadedSnapshot {
        snapshot,
        warnings,
        sdk_available,
    })
}

/// Run one query over a freshly loaded snapshot.
pub(crate) fn execute(plan: &QueryPlan, cancel: CancelToken) -> QueryResult {
    let meta = result_meta(plan, Backend::Native, WireEncoding::Utf16, Mode::Standalone);
    let (sdk_root, sdk_warning) = match &plan.backend {
        BackendPlan::Native {
            sdk_root,
            sdk_warning,
            ..
        } => (sdk_root.clone(), sdk_warning.clone()),
        BackendPlan::Deveco { .. } => {
            return failed(
                meta,
                vec![Warning::new(
                    "backend-mismatch",
                    "the plan selected a DevEco backend for the native executor",
                )],
            );
        }
    };
    if cancel.is_cancelled() {
        return cancelled(meta, Vec::new());
    }
    let document = Document::from_path(
        plan.uri.clone(),
        &plan.file,
        1,
        Arc::clone(&plan.content.text),
    );
    let loaded = match load_snapshot(
        &plan.project_root,
        sdk_root,
        sdk_warning,
        Some(document),
        plan.language_mode,
        &cancel,
    ) {
        Ok(loaded) => loaded,
        Err((mut warnings, message)) => {
            warnings.push(Warning::new("project-load", message));
            return failed(meta, warnings);
        }
    };
    let LoadedSnapshot {
        snapshot,
        warnings: mut load_warnings,
        sdk_available,
    } = loaded;
    let mut warnings = Vec::new();
    warnings.append(&mut load_warnings);
    // No SDK is an incomplete cross-file answer: an import into a declaration
    // file cannot resolve, so "nothing found" must not be presented as the
    // project's whole truth.
    let inputs_complete = snapshot.project_inputs_complete();
    // The outline and completion answer from document-local state (completion's
    // own `isIncomplete` already folds the project and SDK surfaces it read), so
    // a truncated project or a missing SDK cannot make them incomplete. A rename
    // plan's completeness is its own fail-closed gate plus its plan coverage.
    // The three navigation queries can cross both.
    let complete = if matches!(
        plan.kind,
        QueryKind::Symbols | QueryKind::Completion | QueryKind::Rename
    ) {
        true
    } else {
        inputs_complete && sdk_available
    };
    if matches!(
        plan.kind,
        QueryKind::Hover | QueryKind::Definition | QueryKind::References
    ) {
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
    }
    if cancel.is_cancelled() {
        return cancelled(meta, warnings);
    }
    if plan.kind == QueryKind::Rename {
        return execute_rename(
            plan,
            &snapshot,
            meta,
            warnings,
            inputs_complete,
            sdk_available,
            cancel,
        );
    }
    let answer = match plan.kind {
        super::target::QueryKind::Hover => {
            let Some(offset) = plan.position else {
                return failed(
                    meta,
                    vec![Warning::new("position-missing", "hover needs --at")],
                );
            };
            let position = lsp_position(&plan.coordinates, offset);
            features::hover::hover_as(
                &snapshot,
                &plan.uri,
                position,
                lsp_types::MarkupKind::Markdown,
            )
            .map(|hover| {
                let mut store = TextStore::new(plan.file.clone(), Arc::clone(&plan.content.text));
                let protocol_range = hover.range.map(convert::lsp_range);
                let range = protocol_range.and_then(|range| {
                    store.range(&plan.uri, range, WireEncoding::Utf16, &mut warnings)
                });
                QueryAnswer::Hover {
                    contents: convert::hover_contents(hover.contents),
                    range,
                    protocol_range,
                }
            })
        }
        super::target::QueryKind::Definition => {
            let Some(offset) = plan.position else {
                return failed(
                    meta,
                    vec![Warning::new("position-missing", "definition needs --at")],
                );
            };
            let position = lsp_position(&plan.coordinates, offset);
            let locations = features::definition::definitions(&snapshot, &plan.uri, position);
            Some(locations_answer(
                plan,
                &locations,
                WireEncoding::Utf16,
                &mut warnings,
            ))
        }
        super::target::QueryKind::References => {
            let Some(offset) = plan.position else {
                return failed(
                    meta,
                    vec![Warning::new("position-missing", "references needs --at")],
                );
            };
            let position = lsp_position(&plan.coordinates, offset);
            let locations = features::references::references(
                &snapshot,
                &plan.uri,
                position,
                plan.include_declaration,
            );
            Some(locations_answer(
                plan,
                &locations,
                WireEncoding::Utf16,
                &mut warnings,
            ))
        }
        QueryKind::Completion => {
            let Some(offset) = plan.position else {
                return failed(
                    meta,
                    vec![Warning::new("position-missing", "completion needs --at")],
                );
            };
            let position = lsp_position(&plan.coordinates, offset);
            let Ok(uri) = lsp_types::Uri::from_str(&plan.uri) else {
                return failed(
                    meta,
                    vec![Warning::new(
                        "completion-uri",
                        "the target URI is not a valid LSP document URI",
                    )],
                );
            };
            let params = lsp_types::CompletionParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier { uri },
                    position,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            };
            let lsp_types::CompletionList {
                is_incomplete,
                items,
            } = features::routing::document_completion(&snapshot, &params);
            // Resolving fills details only; the in-process resolver never
            // touches an item's edits, so a plan built below keeps them.
            let items = items
                .into_iter()
                .map(|item| features::routing::resolve_completion_item(&snapshot, &item))
                .collect();
            Some(completion::answer(
                completion::CompletionAnswerInput {
                    plan,
                    uri: &plan.uri,
                    encoding: WireEncoding::Utf16,
                    items,
                    is_incomplete,
                    server_view: false,
                    session_complete: true,
                    project_complete: inputs_complete,
                    sdk_available,
                },
                &mut warnings,
            ))
        }
        super::target::QueryKind::Symbol => {
            return failed(
                meta,
                vec![Warning::new(
                    "symbol-index-unavailable",
                    "the declaration name search is answered by the project index, not this \
                     document-position executor",
                )],
            );
        }
        QueryKind::Rename => unreachable!("rename is executed before the answer match"),
        super::target::QueryKind::Symbols => {
            // `document_symbols` returns `None` both for a document that is not
            // open (or whose source parse is unavailable) and for an open
            // document with no items. The target is opened above, so the first
            // case is a real failure; only an open, parsed document with an
            // empty outline is an empty answer. A JSON/JSON5 configuration
            // document has no source parse entry by design: the feature binds
            // it through `Semantics::detached_scope`, so requiring `parse_uri`
            // there would reject a document the outline can still answer.
            let source = features::config::document_kind(&plan.uri).is_source();
            if snapshot.document(&plan.uri).is_none()
                || (source && snapshot.parse_uri(&plan.uri).is_none())
            {
                return failed(
                    meta,
                    vec![Warning::new(
                        "symbols-unavailable",
                        "the target document is not open or its source parse is unavailable; the \
                         outline was not computed",
                    )],
                );
            }
            let symbols = features::document_symbol::document_symbols(&snapshot, &plan.uri)
                .unwrap_or_default();
            let mut store = TextStore::new(plan.file.clone(), Arc::clone(&plan.content.text));
            let symbols = symbols
                .iter()
                .map(|symbol| {
                    convert::symbol_report(
                        symbol,
                        &mut store,
                        &plan.uri,
                        WireEncoding::Utf16,
                        &mut warnings,
                    )
                })
                .collect();
            Some(QueryAnswer::Symbols { symbols })
        }
    };
    if cancel.is_cancelled() {
        return cancelled(meta, warnings);
    }
    let empty = answer.as_ref().is_none_or(|answer| match answer {
        QueryAnswer::Hover { contents, .. } => contents.value.is_empty(),
        QueryAnswer::Locations { locations } => locations.is_empty(),
        QueryAnswer::Symbols { symbols } => symbols.is_empty(),
        QueryAnswer::Matches { matches, .. } => matches.is_empty(),
        QueryAnswer::Candidates { candidates, .. } => candidates.is_empty(),
        QueryAnswer::Completion { items, .. } => items.is_empty(),
        QueryAnswer::Rename { .. } => false,
    });
    let completion_incomplete = matches!(
        &answer,
        Some(QueryAnswer::Completion {
            is_incomplete: true,
            ..
        })
    );
    let status = if completion_incomplete || !complete {
        Status::Incomplete
    } else if empty {
        Status::Empty
    } else {
        Status::Ok
    };
    QueryResult::new(meta, status, warnings, answer)
}

/// Execute one rename plan. Nothing is written; a plan that cannot be proven
/// safe is a refused answer, not a partial plan.
fn execute_rename(
    plan: &QueryPlan,
    snapshot: &AnalysisSnapshot,
    meta: ResultMeta,
    mut warnings: Vec<Warning>,
    inputs_complete: bool,
    sdk_available: bool,
    cancel: CancelToken,
) -> QueryResult {
    if cancel.is_cancelled() {
        return cancelled(meta, warnings);
    }
    let Some(offset) = plan.position else {
        return failed(
            meta,
            vec![Warning::new("position-missing", "rename needs --at")],
        );
    };
    let Some(new_name) = plan.new_name.as_deref() else {
        return failed(
            meta,
            vec![Warning::new(
                "rename-name-missing",
                "rename needs --new-name NAME",
            )],
        );
    };
    let position = lsp_position(&plan.coordinates, offset);
    let edit = match features::rename::rename(snapshot, &plan.uri, position, new_name) {
        Ok(Some(edit)) => edit,
        Ok(None) => {
            convert::push_warning(
                &mut warnings,
                "rename-empty",
                "the position does not resolve to a declaration this backend can rename",
            );
            return QueryResult::new(meta, Status::Empty, warnings, None);
        }
        Err(features::rename::RenameError::Invalid(error)) => {
            warnings.insert(0, Warning::new("rename-invalid-target", error.0));
            return QueryResult::new(meta, Status::Failed, warnings, None);
        }
        Err(features::rename::RenameError::IncompleteProject(error)) => {
            warnings.insert(0, Warning::new("rename-refused", error.0));
            return QueryResult::new(meta, Status::Failed, warnings, None);
        }
    };
    let environment = PlanEnvironment {
        project_root: &plan.project_root,
        sdk_root: plan.sdk_root(),
        target_file: &plan.file,
        target_text: plan.content.text.as_ref(),
        target_source: plan.content.source,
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
            return QueryResult::new(meta, error.status(), warnings, None);
        }
    };
    // A cancellation that arrived while the plan was being proven must not
    // publish an apply-ready answer.
    if cancel.is_cancelled() {
        return cancelled(meta, warnings);
    }
    if !planned.changed {
        convert::push_warning(
            &mut warnings,
            "rename-noop",
            format!("renaming to {new_name:?} would not change any file"),
        );
        return QueryResult::new(meta, Status::Empty, warnings, None);
    }
    QueryResult::new(
        meta,
        Status::Ok,
        warnings,
        Some(QueryAnswer::Rename {
            new_name: new_name.to_owned(),
            plan: planned,
        }),
    )
}

fn lsp_position(
    coordinates: &super::coords::TextCoordinates,
    offset: usize,
) -> lsp_types::Position {
    let position = coordinates.wire_position(offset, WireEncoding::Utf16);
    lsp_types::Position {
        line: position.line,
        character: position.character,
    }
}

fn locations_answer(
    plan: &QueryPlan,
    locations: &[lsp_types::Location],
    encoding: WireEncoding,
    warnings: &mut Vec<Warning>,
) -> QueryAnswer {
    let mut store = TextStore::new(plan.file.clone(), Arc::clone(&plan.content.text));
    QueryAnswer::Locations {
        locations: locations
            .iter()
            .map(|location| {
                convert::location_report(
                    location.uri.as_str(),
                    convert::lsp_range(location.range),
                    encoding,
                    &mut store,
                    warnings,
                )
            })
            .collect(),
    }
}

fn failed(meta: ResultMeta, warnings: Vec<Warning>) -> QueryResult {
    QueryResult::new(meta, Status::Failed, warnings, None)
}

fn cancelled(meta: ResultMeta, warnings: Vec<Warning>) -> QueryResult {
    QueryResult::new(meta, Status::Cancelled, warnings, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_position_is_zero_based() {
        let coordinates = super::super::coords::TextCoordinates::new("abc");
        assert_eq!(
            lsp_position(&coordinates, 2),
            lsp_types::Position {
                line: 0,
                character: 2
            }
        );
    }

    /// The native code snapshot is built from the same `ProjectModel` and
    /// applies the CLI's explicit grammar before the host derives its source
    /// roots, so `hapx code --lang ets-static` reads the static `ParseConfig`.
    #[test]
    fn load_snapshot_applies_the_explicit_language_mode_to_ets_sources() {
        use arkts_lsp::syntax::LanguageMode;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        std::fs::write(
            root.join("build-profile.json5"),
            "{ modules: [ { name: 'entry', srcPath: './entry', targets: [ { name: 'default' } ] } ] }\n",
        )
        .unwrap();
        let source = root.join("entry/src/main/ets");
        std::fs::create_dir_all(&source).unwrap();
        let page = source.join("page.ets");
        std::fs::write(&page, "struct Page {}\n").unwrap();

        let plain = load_snapshot(root, None, None, None, None, &CancelToken::new())
            .map_err(|(_, message)| message)
            .expect("the fixture project loads");
        assert_eq!(
            plain
                .snapshot
                .parse_config_for_path(&page)
                .expect("the page has a parse config")
                .language_mode,
            LanguageMode::ArkTs,
            "the default code query path keeps ArkTS 1.1"
        );

        let forced = load_snapshot(
            root,
            None,
            None,
            None,
            Some(LanguageMode::EtsStatic),
            &CancelToken::new(),
        )
        .map_err(|(_, message)| message)
        .expect("the fixture project loads with the override");
        assert_eq!(
            forced
                .snapshot
                .parse_config_for_path(&page)
                .expect("the page has a parse config")
                .language_mode,
            LanguageMode::EtsStatic,
            "the explicit code query mode reaches the snapshot's parse config"
        );
    }
}
