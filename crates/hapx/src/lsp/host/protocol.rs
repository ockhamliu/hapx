// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Standard LSP wire decisions for the shared host.
//!
//! This module is pure: it turns `initialize` parameters into the facts a
//! session needs, builds the capability answer, and converts document/workspace
//! notification params into the protocol-neutral values
//! [`SharedWorkspaceHost`](arkts_lsp::shared_host::SharedWorkspaceHost) owns.
//! It performs no IO and keeps no state.
//!
//! The protocol shape is standard LSP 3.17. The host has no private handshake
//! method and no extra authentication envelope: a client's first frame is the
//! ordinary `initialize` request, and every later message is an ordinary LSP
//! request, notification or response. The single optional exception is the
//! read-only `hapx/hostStatus` request ([`host_status`]): it is not advertised
//! in the capability answer, no standard flow depends on it and it never
//! mutates state.

use std::path::PathBuf;

use arkts_lsp::{
    DiscoveryPreferences,
    analysis::{MemberCandidateStats, SharedInputStats, SharedSdkStats},
    config::language_mode_from_initialize_options,
    project::scope::{WorkspaceSource, normalize_roots},
    shared_host::{
        BaseStatus, EditPosition, HostStatus, ProjectContextIdentity, SessionEdit, SessionStatus,
    },
};
use lsp_types::{
    ClientCapabilities, DiagnosticOptions, DiagnosticServerCapabilities, ExecuteCommandOptions,
    InitializeParams, InitializeResult, PositionEncodingKind, SaveOptions, ServerCapabilities,
    ServerInfo, TextDocumentSyncCapability, TextDocumentSyncKind, TextDocumentSyncOptions,
    TextDocumentSyncSaveOptions, WorkspaceFoldersServerCapabilities, WorkspaceServerCapabilities,
};
use serde_json::{Value, json};

/// Facts a session reads from the client's `initialize` capabilities.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ClientFeatures {
    /// The client can send `workspaceFolders` and dynamic folder changes.
    pub workspace_folders: bool,
    /// The client supports dynamic watched-file registration.
    pub dynamic_watched_files: bool,
    /// The client answers `workspace/configuration`.
    pub configuration: bool,
    /// The client supports `window/workDoneProgress/create` and `$/progress`.
    pub work_done_progress: bool,
    /// The client supports `workspace/diagnostic/refresh`.
    pub diagnostic_refresh: bool,
}

/// The verified result of parsing one `initialize` request.
#[derive(Clone, Debug)]
pub struct Initialize {
    /// The roots the client advertised. Empty is a detached session, never a
    /// fallback to the host process's working directory.
    pub roots: Vec<PathBuf>,
    pub source: WorkspaceSource,
    pub discovery: DiscoveryPreferences,
    pub client: ClientFeatures,
    /// The client's position-encoding choice for this connection.
    ///
    /// The native query layer speaks UTF-16 only; a client that offers an
    /// encoding list without UTF-16 is refused rather than answered in an
    /// encoding it did not declare.
    pub position_encoding: PositionEncodingKind,
    /// The client's optional explicit `.ets` grammar selection.
    ///
    /// The host command line's `--lang` has precedence; this value fills the
    /// session only when the host left the choice unset.
    pub language_mode: Option<arkts_lsp::syntax::LanguageMode>,
}

/// Parse and validate `initialize` params.
///
/// The typed `InitializeParams` shape is the same serde contract the native
/// single-connection server uses; the client's discovery preferences are
/// evaluated by their existing owner, so a malformed
/// `initializationOptions.hapx.discovery` is refused with its own message.
pub fn parse_initialize(params: &Value) -> Result<Initialize, String> {
    if !params.is_object() {
        return Err("initialize params must be an object".to_string());
    }
    let params: InitializeParams = serde_json::from_value(params.clone())
        .map_err(|error| format!("invalid initialize params: {error}"))?;
    let client = client_features(&params.capabilities);
    let discovery =
        match DiscoveryPreferences::from_initialize_options(params.initialization_options.as_ref())
        {
            Ok(preferences) => preferences,
            Err(error) => return Err(error.to_string()),
        };
    let position_encoding = negotiate_position_encoding(&params.capabilities)?;
    let language_mode =
        language_mode_from_initialize_options(params.initialization_options.as_ref())?;
    let (roots, source) = workspace_roots(&params);
    Ok(Initialize {
        roots,
        source,
        discovery,
        client,
        position_encoding,
        language_mode,
    })
}

/// The one position encoding this host implements.
const SUPPORTED_POSITION_ENCODING: PositionEncodingKind = PositionEncodingKind::UTF16;

/// Negotiate the client's position-encoding list against this host.
///
/// LSP 3.17 lets the client offer an ordered list and asks the server to pick
/// one it implements. The native query layer is UTF-16; an absent or empty
/// list therefore gets UTF-16, a list containing UTF-16 gets UTF-16, and a
/// list that omits UTF-16 is refused explicitly instead of silently answering
/// in an encoding the client did not declare.
fn negotiate_position_encoding(
    capabilities: &ClientCapabilities,
) -> Result<PositionEncodingKind, String> {
    let offered = capabilities
        .general
        .as_ref()
        .and_then(|general| general.position_encodings.as_ref());
    let Some(offered) = offered else {
        return Ok(SUPPORTED_POSITION_ENCODING);
    };
    if offered.is_empty() {
        return Ok(SUPPORTED_POSITION_ENCODING);
    }
    if offered
        .iter()
        .any(|encoding| encoding == &SUPPORTED_POSITION_ENCODING)
    {
        return Ok(SUPPORTED_POSITION_ENCODING);
    }
    let offered: Vec<String> = offered
        .iter()
        .map(|encoding| encoding.as_str().to_owned())
        .collect();
    Err(format!(
        "this lsp-host implements only utf-16 position encoding; the client offered [{}] without utf-16",
        offered.join(", ")
    ))
}

fn client_features(capabilities: &ClientCapabilities) -> ClientFeatures {
    let workspace = capabilities.workspace.as_ref();
    ClientFeatures {
        workspace_folders: workspace
            .and_then(|workspace| workspace.workspace_folders)
            .unwrap_or(false),
        dynamic_watched_files: workspace
            .and_then(|workspace| workspace.did_change_watched_files.as_ref())
            .and_then(|watched| watched.dynamic_registration)
            .unwrap_or(false),
        configuration: workspace
            .and_then(|workspace| workspace.configuration)
            .unwrap_or(false),
        work_done_progress: capabilities
            .window
            .as_ref()
            .and_then(|window| window.work_done_progress)
            .unwrap_or(false),
        diagnostic_refresh: workspace
            .and_then(|workspace| workspace.diagnostic.as_ref())
            .and_then(|diagnostics| diagnostics.refresh_support)
            .unwrap_or(false),
    }
}

/// The client's roots, in the standard precedence order.
///
/// `workspaceFolders` wins over the deprecated `rootUri`, which wins over
/// `rootPath`. No configured fallback is consulted: the shared host serves the
/// workspace each connection named, and an empty list means detached.
#[expect(
    deprecated,
    reason = "`rootUri`/`rootPath` are the LSP 3.17 fallbacks this host must honour; \
              the client shapes are deprecated, not support for them"
)]
fn workspace_roots(params: &InitializeParams) -> (Vec<PathBuf>, WorkspaceSource) {
    let folders: Vec<PathBuf> = params
        .workspace_folders
        .as_ref()
        .map(|folders| {
            folders
                .iter()
                .filter_map(|folder| arkts_lsp::text::uri_to_path(folder.uri.as_str()))
                .collect()
        })
        .unwrap_or_default();
    if !folders.is_empty() {
        return (normalize_roots(&folders), WorkspaceSource::WorkspaceFolders);
    }
    if let Some(path) = params
        .root_uri
        .as_ref()
        .and_then(|uri| arkts_lsp::text::uri_to_path(uri.as_str()))
    {
        return (normalize_roots(&[path]), WorkspaceSource::RootUri);
    }
    if let Some(path) = params.root_path.as_deref().filter(|path| !path.is_empty()) {
        return (
            normalize_roots(&[PathBuf::from(path)]),
            WorkspaceSource::RootPath,
        );
    }
    (Vec::new(), WorkspaceSource::Configured)
}

/// One attached project base's load facts, as reported in the `initialize`
/// answer.
///
/// A client that reuses the host cannot observe the base load through standard
/// LSP, so the host states the same facts the standalone native backend uses to
/// decide whether an answer is complete: project input closure, SDK surface and
/// load truncation. It is a capability-shaped statement about this session, not
/// a query result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkspaceBaseFacts {
    pub root: PathBuf,
    /// The canonical SDK root the base was loaded against.
    pub sdk_root: PathBuf,
    /// The DevEco root whose schemas the base uses, when one was configured.
    pub toolchain_root: Option<PathBuf>,
    pub inputs_complete: bool,
    pub sdk_available: bool,
    pub load_truncated: bool,
    pub input_failures: usize,
    pub targets: usize,
}

/// The workspace facts of one freshly initialized session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WorkspaceFacts {
    /// Normalized workspace roots the client advertised.
    pub roots: Vec<PathBuf>,
    /// Project bases attached to this session, in discovery order. Empty is a
    /// detached connection, never another connection's project.
    pub attached: Vec<WorkspaceBaseFacts>,
    /// The actionable reason the session serves no project, when it serves
    /// none.
    pub degraded: Option<String>,
}

impl WorkspaceFacts {
    fn to_json(&self) -> Value {
        json!({
            "roots": self.roots.iter().map(|root| root.display().to_string()).collect::<Vec<_>>(),
            "attached": self.attached.iter().map(|base| json!({
                "root": base.root.display().to_string(),
                "sdkRoot": base.sdk_root.display().to_string(),
                "toolchainRoot": base.toolchain_root.as_ref().map(|root| root.display().to_string()),
                "inputsComplete": base.inputs_complete,
                "sdkAvailable": base.sdk_available,
                "loadTruncated": base.load_truncated,
                "inputFailures": base.input_failures,
                "targets": base.targets,
            })).collect::<Vec<_>>(),
            "degraded": self.degraded,
        })
    }
}

/// The capability answer this host advertises.
///
/// Only methods the dispatcher really serves are advertised. The host is a
/// native technical preview that owns per-connection lifecycle, document
/// overlays, pull diagnostics, workspace diagnostics/symbols and definition;
/// it does not forward to an arbitrary other language server and does not
/// advertise the native server's full capability set.
///
/// `workspace` describes the bases this connection just attached. Standard LSP
/// has no other place to state project-load completeness, and a client that
/// reuses the host must be able to tell a complete answer from a bounded one.
pub fn initialize_result(
    features: ClientFeatures,
    position_encoding: PositionEncodingKind,
    workspace: &WorkspaceFacts,
) -> InitializeResult {
    let capabilities = ServerCapabilities {
        position_encoding: Some(position_encoding),
        text_document_sync: Some(TextDocumentSyncCapability::Options(
            TextDocumentSyncOptions {
                open_close: Some(true),
                change: Some(TextDocumentSyncKind::INCREMENTAL),
                will_save: None,
                will_save_wait_until: None,
                save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                    include_text: Some(false),
                })),
            },
        )),
        diagnostic_provider: Some(DiagnosticServerCapabilities::Options(DiagnosticOptions {
            identifier: Some("hapx".to_string()),
            inter_file_dependencies: true,
            workspace_diagnostics: true,
            work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
        })),
        workspace: Some(WorkspaceServerCapabilities {
            workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                supported: Some(true),
                change_notifications: Some(lsp_types::OneOf::Left(true)),
            }),
            file_operations: None,
        }),
        workspace_symbol_provider: Some(lsp_types::OneOf::Left(true)),
        definition_provider: Some(lsp_types::OneOf::Left(true)),
        execute_command_provider: Some(ExecuteCommandOptions {
            commands: arkts_lsp::server::commands::COMMANDS
                .iter()
                .map(|command| (*command).to_string())
                .collect(),
            work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
        }),
        experimental: Some(json!({
            "hapx": {
                "host": "hapx-lsp-host",
                "native": true,
                "maturity": "technical-preview",
                "sharedProjectBase": true,
                "perConnectionOverlay": true,
                "clientFeatures": {
                    "workspaceFolders": features.workspace_folders,
                    "watchedFiles": features.dynamic_watched_files,
                    "configuration": features.configuration,
                    "workDoneProgress": features.work_done_progress,
                    "diagnosticRefresh": features.diagnostic_refresh,
                },
                "workspace": workspace.to_json(),
            }
        })),
        ..ServerCapabilities::default()
    };
    InitializeResult {
        capabilities,
        server_info: Some(ServerInfo {
            name: "hapx-lsp-host".to_string(),
            version: Some(env!("CARGO_PKG_VERSION").to_string()),
        }),
    }
}

/// Convert one standard content-change array to the overlay's protocol-neutral
/// edits.
pub fn session_edits(changes: Vec<lsp_types::TextDocumentContentChangeEvent>) -> Vec<SessionEdit> {
    changes
        .into_iter()
        .map(|change| match change.range {
            Some(range) => SessionEdit::Ranged {
                start: EditPosition {
                    line: range.start.line,
                    character: range.start.character,
                },
                end: EditPosition {
                    line: range.end.line,
                    character: range.end.character,
                },
                text: change.text,
            },
            None => SessionEdit::Full(change.text),
        })
        .collect()
}

/// Convert one standard watched-file batch to the analysis host's changes.
pub fn watched_changes(
    params: lsp_types::DidChangeWatchedFilesParams,
) -> Vec<arkts_lsp::analysis::host::WatchedChange> {
    use arkts_lsp::analysis::host::{WatchedChange, WatchedChangeKind};
    params
        .changes
        .into_iter()
        .filter_map(|change| {
            let path = arkts_lsp::text::uri_to_path(change.uri.as_str())?;
            let kind = match change.typ {
                lsp_types::FileChangeType::CREATED => WatchedChangeKind::Created,
                lsp_types::FileChangeType::CHANGED => WatchedChangeKind::Changed,
                lsp_types::FileChangeType::DELETED => WatchedChangeKind::Deleted,
                _ => return None,
            };
            Some(WatchedChange::new(path, kind))
        })
        .collect()
}

/// The roots after a standard `workspace/didChangeWorkspaceFolders` event.
///
/// Removed folders are matched by canonical identity through the shared
/// normalize helper, so a client spelling a root differently cannot leave two
/// entries for one directory.
pub fn changed_workspace_roots(
    current: &[PathBuf],
    params: lsp_types::DidChangeWorkspaceFoldersParams,
) -> Vec<PathBuf> {
    let mut roots = current.to_vec();
    for removed in params.event.removed {
        if let Some(path) = arkts_lsp::text::uri_to_path(removed.uri.as_str()) {
            let removed = arkts_lsp::project::scope::canonical_identity(&path);
            roots.retain(|root| arkts_lsp::project::scope::canonical_identity(root) != removed);
        }
    }
    for added in params.event.added {
        if let Some(path) = arkts_lsp::text::uri_to_path(added.uri.as_str()) {
            roots.push(path);
        }
    }
    normalize_roots(&roots)
}

/// The optional read-only `hapx/hostStatus` answer.
///
/// The values are the host's already-maintained status record plus the process
/// facts a connection cannot observe on its own. Counters are reported with the
/// host's documented accounting, not recomputed here:
///
/// - `sharedInputs` are the process-level disk-input cache counters; only
///   `unique_text_bytes`/`unique_parse_bytes` are physical payloads, while the
///   per-context `inputBytes` are logical per-slot sizes and may overlap.
/// - `sharedSdk.loads` counts actual `SdkModel` loads; a second connection on
///   the same SDK reuses the model and adds no load.
/// - `inFlight*` counts derived snapshots a queued, running or abandoned
///   request still pins, separately from cache ownership.
///
/// `pid`, `uptimeMs`, `endpoint` and `transport` are host process facts. The
/// method has no side effects and is deliberately absent from `initialize`'s
/// capability answer.
pub fn host_status(status: &HostStatus, facts: &super::HostFacts) -> Value {
    let member_candidates =
        status
            .bases
            .iter()
            .fold(MemberCandidateStats::default(), |mut total, base| {
                let current = &base.member_candidates;
                total.budget_bytes = total.budget_bytes.max(current.budget_bytes);
                total.resident_bytes = total
                    .resident_bytes
                    .saturating_add(current.accounted_partition_bytes());
                total.resident_files = total.resident_files.saturating_add(current.resident_files);
                total.first_preparations = total
                    .first_preparations
                    .saturating_add(current.first_preparations);
                total.incremental_maintenances = total
                    .incremental_maintenances
                    .saturating_add(current.incremental_maintenances);
                total.lookups = total.lookups.saturating_add(current.lookups);
                total.conservative_fallbacks = total
                    .conservative_fallbacks
                    .saturating_add(current.conservative_fallbacks);
                total.member_reference_cache_entries = total
                    .member_reference_cache_entries
                    .saturating_add(current.member_reference_cache_entries);
                total.member_reference_cache_bytes = total
                    .member_reference_cache_bytes
                    .saturating_add(current.member_reference_cache_bytes);
                total.member_reference_cache_hits = total
                    .member_reference_cache_hits
                    .saturating_add(current.member_reference_cache_hits);
                total.member_reference_cache_misses = total
                    .member_reference_cache_misses
                    .saturating_add(current.member_reference_cache_misses);
                total.member_reference_cache_view_rejections = total
                    .member_reference_cache_view_rejections
                    .saturating_add(current.member_reference_cache_view_rejections);
                total.member_reference_cache_inserts = total
                    .member_reference_cache_inserts
                    .saturating_add(current.member_reference_cache_inserts);
                total.member_reference_cache_revision_reuses = total
                    .member_reference_cache_revision_reuses
                    .saturating_add(current.member_reference_cache_revision_reuses);
                total.member_reference_cache_evictions = total
                    .member_reference_cache_evictions
                    .saturating_add(current.member_reference_cache_evictions);
                total.member_reference_cache_rejected_admissions = total
                    .member_reference_cache_rejected_admissions
                    .saturating_add(current.member_reference_cache_rejected_admissions);
                total
            });
    let member_candidate_context_bytes = status.bases.iter().fold(0usize, |total, base| {
        total.saturating_add(base.member_candidates.budget_bytes)
    });
    let mut memory = status.memory_budget.as_json();
    memory["scope"] = json!("shared-host-process-accounted-cache");
    memory["partitioning"]["kind"] = json!("exact-process-share");
    memory["resident"] = json!({
        "sharedInputsBytes": status.shared_inputs.cache_owned_bytes,
        "privateInputsBytes": status.private_inputs.active_bytes,
        "parseCacheBytes": status.analysis_caches.parse.accounted_bytes,
        "semanticCacheBytes": status.analysis_caches.semantic.resident_bytes,
        "inferenceMemoBytes": status.analysis_caches.inference.retained_bytes,
        "memberCandidatesBytes": member_candidates.resident_bytes,
        "moduleLoadsBytes": status.analysis_caches.module_loads.resident_bytes,
    });
    let violations = status
        .memory_budget
        .partition_violations([
            ("sharedInputsBytes", status.shared_inputs.cache_owned_bytes),
            ("privateInputsBytes", status.private_inputs.active_bytes),
            (
                "parseCacheBytes",
                status.analysis_caches.parse.accounted_bytes,
            ),
            (
                "semanticCacheBytes",
                status.analysis_caches.semantic.resident_bytes,
            ),
            (
                "inferenceMemoBytes",
                status.analysis_caches.inference.retained_bytes,
            ),
            ("memberCandidatesBytes", member_candidates.resident_bytes),
            (
                "moduleLoadsBytes",
                status.analysis_caches.module_loads.resident_bytes,
            ),
        ])
        .into_iter()
        .map(|violation| {
            json!({
                "partition": violation.partition,
                "residentBytes": violation.resident_bytes,
                "limitBytes": violation.limit_bytes,
            })
        })
        .collect::<Vec<_>>();
    memory["residentAccounting"] = json!({
        "additive": false,
        "reason": "a shared cache is one owner and base-local input/output sizes overlap shared text and parsed allocations",
        "partitionViolations": violations,
        "contexts": status.bases.len(),
        "hardCap": {
            "kind": "accounted-cache-admission",
            "includesRss": false,
            "excludes": [
                "mappedFiles",
                "allocatorMetadata",
                "parserTemporaries",
                "derivedIndexesWithoutByteAccounting"
            ]
        }
    });
    json!({
        "pid": facts.pid,
        "uptimeMs": facts.started.elapsed().as_millis() as u64,
        "endpoint": facts.endpoint.as_str(),
        "transport": facts.transport,
        "sessions": status.sessions.len(),
        "contexts": status.bases.len(),
        "automaticProjects": status.automatic_projects,
        "generation": status.generation,
        "loads": status.loads,
        "reloads": status.reloads,
        "revalidations": status.revalidations,
        "staleRevalidations": status.stale_revalidations,
        "loadRefusals": status.load_refusals,
        "inflightSnapshots": status.inflight_snapshots,
        "inflightSnapshotBytes": status.inflight_snapshot_bytes,
        "budget": {
            "maxConnections": status.host_budget.max_connections,
            "maxConcurrentLoads": status.host_budget.max_concurrent_loads,
            "maxAutoProjects": status.host_budget.max_auto_projects,
            "maxCacheBytes": status.host_budget.cache_bytes,
            "maxMemoryBytes": status.host_budget.accounted_cache_bytes,
            "maxBases": status.budget.max_bases,
            "maxInputBytes": status.budget.max_input_bytes,
        },
        "watchers": status
            .watchers
            .iter()
            .map(|watcher| {
                let mut fields = identity_fields(&watcher.identity);
                fields.insert("subscribers".to_owned(), json!(watcher.subscribers));
                Value::Object(fields)
            })
            .collect::<Vec<_>>(),
        "sessionDetails": status.sessions.iter().map(session_status).collect::<Vec<_>>(),
        "contextDetails": status.bases.iter().map(base_status).collect::<Vec<_>>(),
        "sharedInputs": shared_inputs_status(&status.shared_inputs),
        "privateInputs": {
            "budgetBytes": status.private_inputs.budget_bytes,
            "activeBytes": status.private_inputs.active_bytes,
            "refusals": status.private_inputs.refusals,
            "sessions": status.private_inputs.sessions,
            "fairShareBytesPerSession": status.private_inputs.fair_share_bytes,
        },
        "sharedSdk": shared_sdk_status(&status.shared_sdk),
        "analysisCaches": {
            "parse": {
                "entries": status.analysis_caches.parse.entries,
                "accountedBytes": status.analysis_caches.parse.accounted_bytes,
                "budgetBytes": status.analysis_caches.parse.budget_bytes,
                "hits": status.analysis_caches.parse.hits,
                "evictions": status.analysis_caches.parse.evictions,
            },
            "semantic": {
                "entries": status.analysis_caches.semantic.entries,
                "residentBytes": status.analysis_caches.semantic.resident_bytes,
                "budgetBytes": status.analysis_caches.semantic.budget_bytes,
                "loweringHits": status.analysis_caches.semantic.lowering_hits,
                "loweringBuilds": status.analysis_caches.semantic.lowering_builds,
                "loweringJoined": status.analysis_caches.semantic.lowering_joined,
            },
            "inference": {
                "entries": status.analysis_caches.inference.entries,
                "retainedBytes": status.analysis_caches.inference.retained_bytes,
                "hits": status.analysis_caches.inference.hits,
                "misses": status.analysis_caches.inference.misses,
                "recomputes": status.analysis_caches.inference.recomputes,
                "evictions": status.analysis_caches.inference.evictions,
            },
            "moduleLoads": {
                "entries": status.analysis_caches.module_loads.entries,
                "views": status.analysis_caches.module_loads.views,
                "residentBytes": status.analysis_caches.module_loads.resident_bytes,
                "budgetBytes": status.analysis_caches.module_loads.budget_bytes,
                "hits": status.analysis_caches.module_loads.hits,
                "misses": status.analysis_caches.module_loads.misses,
                "evictions": status.analysis_caches.module_loads.evictions,
                "rejectedAdmissions": status.analysis_caches.module_loads.rejected_admissions,
            },
        },
        "memberCandidates": {
            "residentBytes": member_candidates.resident_bytes,
            "budgetBytesPerContext": member_candidates.budget_bytes,
            "partitionBytes": status.memory_budget.member_candidates_bytes(),
            "contextBudgetBytes": member_candidate_context_bytes,
            "residentFiles": member_candidates.resident_files,
            "firstPreparations": member_candidates.first_preparations,
            "incrementalMaintenances": member_candidates.incremental_maintenances,
            "lookups": member_candidates.lookups,
            "conservativeFallbacks": member_candidates.conservative_fallbacks,
            "memberReferenceCache": member_reference_cache_status(&member_candidates),
        },
        "memoryBudget": memory,
    })
}

fn member_reference_cache_status(stats: &MemberCandidateStats) -> Value {
    json!({
        "entries": stats.member_reference_cache_entries,
        "residentBytes": stats.member_reference_cache_bytes,
        "hits": stats.member_reference_cache_hits,
        "misses": stats.member_reference_cache_misses,
        "viewRejections": stats.member_reference_cache_view_rejections,
        "inserts": stats.member_reference_cache_inserts,
        "revisionReuses": stats.member_reference_cache_revision_reuses,
        "evictions": stats.member_reference_cache_evictions,
        "rejectedAdmissions": stats.member_reference_cache_rejected_admissions,
    })
}

/// The cache accounting in `hapx/hostStatus`'s own camelCase wire shape.
///
/// The values are exactly [`SharedInputStats`](arkts_lsp::analysis::shared_inputs::SharedInputStats);
/// only the field spelling differs from the native `arkts/workspaceStatus`
/// answer, which keeps its existing snake_case schema. Naming is the adapter's
/// job; no counter is recomputed here.
fn shared_inputs_status(stats: &SharedInputStats) -> Value {
    json!({
        "budgetBytes": stats.budget_bytes,
        "cacheOwnedBytes": stats.cache_owned_bytes,
        "externallyRetainedTextBytes": stats.externally_retained_text_bytes,
        "externallyRetainedParseBytes": stats.externally_retained_parse_bytes,
        "aliasEntries": stats.alias_entries,
        "contentEntries": stats.content_entries,
        "uniqueTextBytes": stats.unique_text_bytes,
        "uniqueParseBytes": stats.unique_parse_bytes,
        "reads": stats.reads,
        "parses": stats.parses,
        "annotationExtractions": stats.annotation_extractions,
        "externallyRetainedAnnotationBytes": stats.externally_retained_annotation_bytes,
        "inflightReads": stats.inflight_reads,
        "inflightReadSourceBytes": stats.inflight_read_source_bytes,
        "inflightReadBytesUnavailable": stats.inflight_read_bytes_unavailable,
        "inflightParses": stats.inflight_parses,
        "inflightParseBytes": stats.inflight_parse_bytes,
    })
}

/// The SDK-holder accounting in `hapx/hostStatus`'s camelCase wire shape.
fn shared_sdk_status(stats: &SharedSdkStats) -> Value {
    json!({
        "entries": stats.entries,
        "liveModels": stats.live_models,
        "retainedModelBytes": stats.retained_model_bytes,
        "loads": stats.loads,
        "hits": stats.hits,
        "misses": stats.misses,
        "abandonedFlights": stats.abandoned_flights,
    })
}

fn identity_fields(identity: &ProjectContextIdentity) -> serde_json::Map<String, Value> {
    serde_json::Map::from_iter([
        (
            "root".to_owned(),
            json!(identity.root().display().to_string()),
        ),
        (
            "sdkRoot".to_owned(),
            json!(identity.sdk_root().display().to_string()),
        ),
        (
            "toolchainRoot".to_owned(),
            json!(
                identity
                    .deveco_root()
                    .map(|root| root.display().to_string())
            ),
        ),
        ("projectDigest".to_owned(), json!(identity.project_digest())),
        ("sdkGeneration".to_owned(), json!(identity.sdk_generation())),
        (
            "dependencyGeneration".to_owned(),
            json!(identity.dependency_generation()),
        ),
    ])
}

fn base_status(base: &BaseStatus) -> Value {
    let mut fields = identity_fields(&base.identity);
    fields.insert("generation".to_owned(), json!(base.generation));
    fields.insert("revision".to_owned(), json!(base.revision));
    fields.insert("targets".to_owned(), json!(base.targets));
    fields.insert("inputFiles".to_owned(), json!(base.input_files));
    fields.insert("inputBytes".to_owned(), json!(base.input_bytes));
    fields.insert("documents".to_owned(), json!(base.documents));
    fields.insert(
        "memberCandidates".to_owned(),
        json!({
            "residentBytes": base.member_candidates.accounted_partition_bytes(),
            "budgetBytes": base.member_candidates.budget_bytes,
            "spellingCacheBytes": base.member_candidates.spelling_cache_bytes,
            "memberReferenceCache": member_reference_cache_status(&base.member_candidates),
            "residentFiles": base.member_candidates.resident_files,
            "firstPreparations": base.member_candidates.first_preparations,
            "incrementalMaintenances": base.member_candidates.incremental_maintenances,
            "lookups": base.member_candidates.lookups,
            "conservativeFallbacks": base.member_candidates.conservative_fallbacks,
        }),
    );
    Value::Object(fields)
}

fn session_status(session: &SessionStatus) -> Value {
    json!({
        "id": session.id,
        "roots": session.roots.iter().map(|root| root.display().to_string()).collect::<Vec<_>>(),
        "documents": session.documents,
        "overlayBytes": session.overlay_bytes,
        "revision": session.revision,
        "automaticProjects": session.automatic_projects,
        "degraded": session.degraded,
        "paused": session.paused.iter().map(|root| root.display().to_string()).collect::<Vec<_>>(),
        "refusals": session.refusals.iter().map(|(root, reason)| json!({
            "root": root.display().to_string(),
            "reason": reason,
        })).collect::<Vec<_>>(),
        "capabilities": {
            "workspaceFolders": session.capabilities.workspace_folders,
            "watchedFiles": session.capabilities.watched_files,
            "incrementalChanges": session.capabilities.incremental_changes,
        },
        "contexts": session.base_generations.iter().map(|(identity, generation)| {
            let mut fields = identity_fields(identity);
            fields.insert("generation".to_owned(), json!(generation));
            Value::Object(fields)
        }).collect::<Vec<_>>(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_reference_cache_status_projects_residency_and_outcomes() {
        let stats = MemberCandidateStats {
            member_reference_cache_entries: 2,
            member_reference_cache_bytes: 4096,
            member_reference_cache_hits: 3,
            member_reference_cache_misses: 1,
            member_reference_cache_view_rejections: 4,
            member_reference_cache_inserts: 5,
            member_reference_cache_revision_reuses: 6,
            member_reference_cache_evictions: 7,
            member_reference_cache_rejected_admissions: 8,
            ..MemberCandidateStats::default()
        };

        assert_eq!(
            member_reference_cache_status(&stats),
            json!({
                "entries": 2,
                "residentBytes": 4096,
                "hits": 3,
                "misses": 1,
                "viewRejections": 4,
                "inserts": 5,
                "revisionReuses": 6,
                "evictions": 7,
                "rejectedAdmissions": 8,
            })
        );
    }

    #[test]
    fn initialize_reads_the_optional_language_mode_and_refuses_an_unknown_one() {
        let init = parse_initialize(&json!({
            "capabilities": {},
            "initializationOptions": { "hapx": { "languageMode": "ets-static" } }
        }))
        .expect("initialize parses");
        assert_eq!(
            init.language_mode,
            Some(arkts_lsp::syntax::LanguageMode::EtsStatic)
        );

        let error = parse_initialize(&json!({
            "capabilities": {},
            "initializationOptions": { "hapx": { "languageMode": "ets" } }
        }))
        .expect_err("an unknown mode is refused");
        assert!(
            error.contains("initializationOptions.hapx.languageMode"),
            "{error}"
        );
    }
}
