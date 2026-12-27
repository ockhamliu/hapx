// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Behavioural tests for the shared host model.
//!
//! Every case uses a temporary project and the real discovery, load and query
//! entry points; the recording provider counts filesystem reads so "the base
//! was shared" is measured, not asserted from a counters field the model
//! happens to expose.
//!
//! These are integration tests (not `src` unit tests) because they only use the
//! crate's public API: the shared-host model, the production `features`
//! entry points and the `LoaderIo` seam. Keeping them out of `src` also keeps
//! the query-path purity guard's `std::fs` scan honest — the fixtures write
//! temporary projects.

#[path = "support/shared_host.rs"]
mod fixtures;

use std::path::Path;
use std::sync::Arc;

use arkts_lsp::features::definition::definitions;
use arkts_lsp::shared_host::*;
use fixtures::{CountingIo, INDEX, Project, UTIL, capabilities, helper_position};

use arkts_lsp::WorkspaceSource;
use arkts_lsp::config::DiscoveryConfig;
use arkts_lsp::syntax::LanguageMode;

/// A host, plus the counting provider it reads through.
fn host() -> (SharedWorkspaceHost, Arc<CountingIo>) {
    let io = Arc::new(CountingIo::new());
    (
        SharedWorkspaceHost::with_loader(BaseBudget::default(), io.clone()),
        io,
    )
}

fn open_workspace(host: &mut SharedWorkspaceHost, project: &Project) -> (u64, WorkspaceOutcome) {
    open_workspace_with(host, project, project.config())
}

fn open_workspace_with(
    host: &mut SharedWorkspaceHost,
    project: &Project,
    config: arkts_lsp::ServerConfig,
) -> (u64, WorkspaceOutcome) {
    let id = host
        .open_session(config, DiscoveryConfig::default(), capabilities())
        .expect("session");
    let outcome = host
        .set_workspace(
            id,
            &[project.root().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("workspace resolves");
    (id, outcome)
}

fn only_identity(outcome: &WorkspaceOutcome) -> ProjectContextIdentity {
    assert_eq!(outcome.attached.len(), 1, "one project is attached");
    outcome.attached[0].clone()
}

fn definition_uris(
    host: &mut SharedWorkspaceHost,
    session: u64,
    identity: &ProjectContextIdentity,
    project: &Project,
) -> Vec<String> {
    let snapshot = host
        .snapshot_for(session, identity)
        .expect("session snapshot");
    definitions(&snapshot, &project.uri(INDEX), helper_position())
        .into_iter()
        .map(|location| location.uri.as_str().to_owned())
        .collect()
}

#[test]
fn a_query_resolves_a_cross_file_import_on_the_shared_base() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (session, outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&outcome);
    let uris = definition_uris(&mut host, session, &identity, &project);
    assert_eq!(uris, vec![project.uri(UTIL)]);
}

#[test]
fn two_connections_share_one_base_and_one_load() {
    let (mut host, io) = host();
    let project = Project::new();
    let (left, left_outcome) = open_workspace(&mut host, &project);
    let loads_after_first = host.store().loads();
    assert_eq!(loads_after_first, 1);
    io.reset();
    let (right, right_outcome) = open_workspace(&mut host, &project);
    assert_eq!(only_identity(&left_outcome), only_identity(&right_outcome));
    assert_eq!(
        host.store().loads(),
        loads_after_first,
        "a second connection reuses the base instead of loading it"
    );
    assert_eq!(
        host.store().revalidations(),
        1,
        "the probe hit is revalidated against the loaded generations"
    );
    assert_eq!(host.store().stale_revalidations(), 0);
    assert!(
        io.source_reads().is_empty(),
        "a shared base hit reads no project source text: {:?}",
        io.source_reads()
    );
    let left_base = host
        .session(left)
        .expect("left session")
        .base_for_path(&project.path(UTIL))
        .expect("left base");
    let right_base = host
        .session(right)
        .expect("right session")
        .base_for_path(&project.path(UTIL))
        .expect("right base");
    assert!(Arc::ptr_eq(left_base, right_base), "one base instance");
    // Both connections answer the same base question.
    assert_eq!(
        definition_uris(&mut host, left, &only_identity(&left_outcome), &project),
        vec![project.uri(UTIL)]
    );
    assert_eq!(
        definition_uris(&mut host, right, &only_identity(&right_outcome), &project),
        vec![project.uri(UTIL)]
    );
    assert_eq!(host.status().bases.len(), 1);
}

/// Two connections that differ only in the explicit `.ets` grammar must not
/// share one base: the base's source-root configuration, parse cache and
/// diagnostics are all mode-specific.
#[test]
fn two_language_modes_do_not_share_a_base() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (ordinary, ordinary_outcome) = open_workspace(&mut host, &project);
    let static_config = project
        .config()
        .with_language_mode(Some(LanguageMode::EtsStatic));
    let (static_session, static_outcome) = open_workspace_with(&mut host, &project, static_config);

    let ordinary_identity = only_identity(&ordinary_outcome);
    let static_identity = only_identity(&static_outcome);
    assert_ne!(ordinary_identity, static_identity);
    assert_eq!(host.store().loads(), 2, "each mode loads its own base");
    assert_eq!(host.status().bases.len(), 2);

    let ordinary_snapshot = host
        .snapshot_for(ordinary, &ordinary_identity)
        .expect("ordinary snapshot");
    let static_snapshot = host
        .snapshot_for(static_session, &static_identity)
        .expect("static snapshot");
    let page = project.path(INDEX);
    assert_eq!(
        ordinary_snapshot
            .parse_config_for_path(Path::new(&page))
            .expect("ordinary parse config")
            .language_mode,
        LanguageMode::ArkTs
    );
    assert_eq!(
        static_snapshot
            .parse_config_for_path(Path::new(&page))
            .expect("static parse config")
            .language_mode,
        LanguageMode::EtsStatic
    );
}

#[test]
fn two_connections_keep_separate_overlays_over_one_base() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (left, left_outcome) = open_workspace(&mut host, &project);
    let (right, right_outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&left_outcome);
    assert_eq!(identity, only_identity(&right_outcome));
    let rewritten = fixtures::util_source("renamed");
    host.did_open(left, &project.uri(UTIL), 1, rewritten.clone())
        .expect("open");
    // The left connection's query resolves through its own overlay...
    assert_ne!(
        definition_uris(&mut host, left, &identity, &project),
        vec![project.uri(UTIL)],
        "the overlay removed the export the import names"
    );
    // ...while the right connection still reads the shared disk base.
    assert_eq!(
        definition_uris(&mut host, right, &identity, &project),
        vec![project.uri(UTIL)]
    );
    let left_snapshot = host.snapshot_for(left, &identity).expect("left snapshot");
    let right_snapshot = host.snapshot_for(right, &identity).expect("right snapshot");
    assert_eq!(
        left_snapshot.text_for_path(&project.path(UTIL)).as_deref(),
        Some(rewritten.as_str())
    );
    assert_eq!(
        right_snapshot.text_for_path(&project.path(UTIL)).as_deref(),
        Some(project.disk_text(UTIL).as_str())
    );
    assert_eq!(host.status().bases.len(), 1, "one base, two overlays");
    assert_eq!(
        host.status().bases[0].documents,
        0,
        "the base has no overlay"
    );
}

#[test]
fn the_same_uri_and_version_are_not_the_same_content() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (left, left_outcome) = open_workspace(&mut host, &project);
    let (right, right_outcome) = open_workspace(&mut host, &project);
    let left_text = fixtures::util_source("fromLeft");
    let right_text = fixtures::util_source("fromRight");
    host.did_open(left, &project.uri(UTIL), 1, left_text.clone())
        .expect("left open");
    host.did_open(right, &project.uri(UTIL), 1, right_text.clone())
        .expect("right open");
    let left_snapshot = host
        .snapshot_for(left, &only_identity(&left_outcome))
        .expect("left snapshot");
    let right_snapshot = host
        .snapshot_for(right, &only_identity(&right_outcome))
        .expect("right snapshot");
    assert_ne!(
        left_snapshot.session(),
        right_snapshot.session(),
        "each connection's snapshot names its own session"
    );
    assert_eq!(
        left_snapshot.text_for_path(&project.path(UTIL)).as_deref(),
        Some(left_text.as_str())
    );
    assert_eq!(
        right_snapshot.text_for_path(&project.path(UTIL)).as_deref(),
        Some(right_text.as_str())
    );
    // The file id is local to the snapshot's identity space, so the two
    // documents are told apart by session, never by a shared id or revision.
    assert_eq!(
        left_snapshot.file_id_for_path(&project.path(UTIL)),
        right_snapshot.file_id_for_path(&project.path(UTIL))
    );
}

#[test]
fn did_close_falls_back_to_the_shared_disk_base() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (session, outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&outcome);
    let disk = project.disk_text(UTIL);
    host.did_open(
        session,
        &project.uri(UTIL),
        1,
        fixtures::util_source("renamed"),
    )
    .expect("open");
    assert_ne!(
        definition_uris(&mut host, session, &identity, &project),
        vec![project.uri(UTIL)],
        "the unsaved overlay owns the file"
    );
    assert!(host.did_close(session, &project.uri(UTIL)).expect("close"));
    let snapshot = host.snapshot_for(session, &identity).expect("snapshot");
    assert_eq!(
        snapshot.text_for_path(&project.path(UTIL)).as_deref(),
        Some(disk.as_str())
    );
    assert_eq!(
        definition_uris(&mut host, session, &identity, &project),
        vec![project.uri(UTIL)]
    );
    // A close of a document that is not open is not an error, it is a no-op.
    assert!(!host.did_close(session, &project.uri(UTIL)).expect("close"));
}

#[test]
fn did_save_observes_the_disk_but_keeps_other_connections_overlays() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (writer, writer_outcome) = open_workspace(&mut host, &project);
    let (reader, _reader_outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&writer_outcome);
    let saved = fixtures::util_source("saved");
    let unsaved = fixtures::util_source("stillUnsaved");
    host.did_open(writer, &project.uri(UTIL), 2, saved.clone())
        .expect("writer open");
    host.did_open(reader, &project.uri(UTIL), 1, unsaved.clone())
        .expect("reader open");
    // The save reaches the disk, then the shared observation reads it.
    project.write(UTIL, &saved);
    let generation_before = host.status().generation;
    let save = host
        .did_save(writer, &project.uri(UTIL))
        .expect("save")
        .expect("an open document");
    assert_eq!(save.version, 2);
    assert!(
        save.observation.generation > generation_before,
        "a save publishes a new base generation"
    );
    assert!(
        matches!(
            save.observation.changes.as_slice(),
            [BaseObservation {
                change: BaseChange::Reloaded,
                ..
            }]
        ),
        "save observation: {:#?}",
        save.observation
    );
    let writer_snapshot = host
        .snapshot_for(writer, &identity)
        .expect("writer snapshot");
    let reader_snapshot = host
        .snapshot_for(reader, &identity)
        .expect("reader snapshot");
    assert_eq!(
        writer_snapshot
            .text_for_path(&project.path(UTIL))
            .as_deref(),
        Some(saved.as_str())
    );
    assert_eq!(
        reader_snapshot
            .text_for_path(&project.path(UTIL))
            .as_deref(),
        Some(unsaved.as_str()),
        "the other connection's overlay is not overwritten by the save"
    );
    // A connection opened after the save sees the new disk base.
    let (later, later_outcome) = open_workspace(&mut host, &project);
    let later_identity = only_identity(&later_outcome);
    assert_eq!(later_identity, identity, "the configuration did not change");
    let later_snapshot = host
        .snapshot_for(later, &later_identity)
        .expect("later snapshot");
    assert_eq!(
        later_snapshot.text_for_path(&project.path(UTIL)).as_deref(),
        Some(saved.as_str())
    );
}

#[test]
fn a_watcher_batch_publishes_a_new_generation_and_freezes_old_snapshots() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (session, outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&outcome);
    let old = host.snapshot_for(session, &identity).expect("old snapshot");
    let generation = host.status().generation;
    let changed = fixtures::util_source("afterWatch");
    project.write(UTIL, &changed);
    let report = host.did_change_watched_files(&[arkts_lsp::analysis::host::WatchedChange::new(
        project.path(UTIL),
        arkts_lsp::analysis::host::WatchedChangeKind::Changed,
    )]);
    assert!(report.generation > generation);
    assert!(
        matches!(
            report.changes.as_slice(),
            [BaseObservation {
                change: BaseChange::Reloaded,
                ..
            }]
        ),
        "watcher observation: {:#?}",
        report
    );
    // The pinned snapshot keeps answering the text it was captured with.
    assert_ne!(
        old.text_for_path(&project.path(UTIL)).as_deref(),
        Some(changed.as_str())
    );
    let fresh = host
        .snapshot_for(session, &identity)
        .expect("fresh snapshot");
    assert_eq!(
        fresh.text_for_path(&project.path(UTIL)).as_deref(),
        Some(changed.as_str())
    );
    assert!(
        fresh.revision > old.revision || host.status().generation > generation,
        "the fresh view is a new generation"
    );
}

#[test]
fn a_late_answer_from_an_older_view_is_refused() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (session, outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&outcome);
    let stamp = host
        .session(session)
        .expect("session")
        .view_stamp(&identity)
        .expect("stamp");
    assert!(
        host.session(session)
            .expect("session")
            .accepts(&identity, stamp)
    );
    host.did_open(
        session,
        &project.uri(UTIL),
        1,
        fixtures::util_source("renamed"),
    )
    .expect("open");
    assert!(
        !host
            .session(session)
            .expect("session")
            .accepts(&identity, stamp),
        "an answer computed before the edit must not be published"
    );
    // A fresh stamp is accepted again.
    let fresh = host
        .session(session)
        .expect("session")
        .view_stamp(&identity)
        .expect("stamp");
    assert!(
        host.session(session)
            .expect("session")
            .accepts(&identity, fresh)
    );
}

#[test]
fn a_stale_or_unknown_overlay_edit_is_refused() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (session, _outcome) = open_workspace(&mut host, &project);
    let uri = project.uri(UTIL);
    assert!(matches!(
        host.did_change(session, &uri, 1, &[SessionEdit::Full("x".to_string())]),
        Err(HostError::Overlay(OverlayError::NotOpen { .. }))
    ));
    host.did_open(session, &uri, 3, fixtures::util_source("helper"))
        .expect("open");
    assert!(matches!(
        host.did_change(session, &uri, 2, &[SessionEdit::Full("x".to_string())]),
        Err(HostError::Overlay(OverlayError::Rejected { .. }))
    ));
    // A ranged edit applies to the connection's own copy.
    host.did_change(
        session,
        &uri,
        4,
        &[SessionEdit::Ranged {
            start: EditPosition {
                line: 0,
                character: 16,
            },
            end: EditPosition {
                line: 0,
                character: 22,
            },
            text: "renamed".to_string(),
        }],
    )
    .expect("ranged change");
    let snapshot = host
        .snapshot_for(
            session,
            &host.session(session).expect("session").identities()[0],
        )
        .expect("snapshot");
    assert!(
        snapshot
            .text_for_path(&project.path(UTIL))
            .is_some_and(|text| text.contains("renamed"))
    );
}

#[test]
fn a_reopen_after_close_starts_a_new_overlay() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (session, outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&outcome);
    let first = fixtures::util_source("first");
    let second = fixtures::util_source("second");
    host.did_open(session, &project.uri(UTIL), 1, first.clone())
        .expect("open");
    assert!(host.did_close(session, &project.uri(UTIL)).expect("close"));
    host.did_open(session, &project.uri(UTIL), 1, second.clone())
        .expect("reopen");
    let snapshot = host.snapshot_for(session, &identity).expect("snapshot");
    assert_eq!(
        snapshot.text_for_path(&project.path(UTIL)).as_deref(),
        Some(second.as_str())
    );
    assert_eq!(host.session(session).expect("session").document_count(), 1);
}

#[test]
fn overlapping_workspace_roots_resolve_one_base_load() {
    let (mut host, io) = host();
    let project = Project::new();
    let session = host
        .open_session(project.config(), DiscoveryConfig::default(), capabilities())
        .expect("session");
    let subtree = project.path("entry");
    let outcome = host
        .set_workspace(
            session,
            &[project.root().to_path_buf(), subtree],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("workspace resolves");
    assert_eq!(outcome.attached.len(), 1, "one project, one base");
    assert_eq!(host.store().loads(), 1);
    io.reset();
    // A second connection naming the root and its subtree is a base hit.
    let other = host
        .open_session(project.config(), DiscoveryConfig::default(), capabilities())
        .expect("session");
    let outcome = host
        .set_workspace(
            other,
            &[project.root().to_path_buf(), project.path("entry")],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("workspace resolves");
    assert_eq!(outcome.attached.len(), 1);
    assert_eq!(host.store().loads(), 1);
    assert!(
        io.source_reads().is_empty(),
        "a base hit reads no project source text: {:?}",
        io.source_reads()
    );
}

#[test]
fn two_projects_in_one_workspace_keep_separate_bases() {
    let (mut host, _io) = host();
    let first = Project::new();
    let second = Project::new();
    let session = host
        .open_session(first.config(), DiscoveryConfig::default(), capabilities())
        .expect("session");
    let outcome = host
        .set_workspace(
            session,
            &[first.root().to_path_buf(), second.root().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("workspace resolves");
    assert_eq!(outcome.attached.len(), 2);
    let second_identity = outcome
        .attached
        .iter()
        .find(|identity| {
            identity.root()
                == second
                    .root()
                    .canonicalize()
                    .unwrap_or_else(|_| second.root().to_path_buf())
        })
        .expect("second project identity");
    // Each project's query only sees its own base; a document in the first
    // project cannot borrow the second's overlay or SDK.
    host.did_open(
        session,
        &second.uri(UTIL),
        1,
        fixtures::util_source("secondProject"),
    )
    .expect("open");
    let first_identity = outcome
        .attached
        .iter()
        .find(|identity| *identity != second_identity)
        .expect("first project identity");
    let first_snapshot = host
        .snapshot_for(session, first_identity)
        .expect("first snapshot");
    assert_eq!(
        first_snapshot.text_for_path(&first.path(UTIL)).as_deref(),
        Some(first.disk_text(UTIL).as_str())
    );
    let second_snapshot = host
        .snapshot_for(session, second_identity)
        .expect("second snapshot");
    assert!(
        second_snapshot
            .text_for_path(&second.path(UTIL))
            .is_some_and(|text| text.contains("secondProject"))
    );
    assert_eq!(
        definition_uris(&mut host, session, first_identity, &first),
        vec![first.uri(UTIL)]
    );
}

#[test]
fn a_base_budget_refusal_is_isolated_to_the_project_it_refused() {
    let io = Arc::new(CountingIo::new());
    let budget = BaseBudget::new(1, 512 * 1024 * 1024).expect("one base");
    let mut host = SharedWorkspaceHost::with_loader(budget, io);
    let first = Project::new();
    let second = Project::new();
    let session = host
        .open_session(first.config(), DiscoveryConfig::default(), capabilities())
        .expect("session");
    let outcome = host
        .set_workspace(
            session,
            &[first.root().to_path_buf(), second.root().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("the workspace still resolves");
    assert_eq!(outcome.attached.len(), 1, "the budget admits one base");
    assert_eq!(outcome.errors.len(), 1);
    assert!(matches!(
        outcome.errors[0].1,
        BaseError::Budget {
            kind: BaseBudgetKind::Bases,
            ..
        }
    ));
    assert!(outcome.degraded.is_none());
}

#[test]
fn a_base_input_byte_budget_refuses_the_base() {
    let io = Arc::new(CountingIo::new());
    let budget = BaseBudget::new(4, 1).expect("a byte budget");
    let mut host = SharedWorkspaceHost::with_loader(budget, io);
    let project = Project::new();
    let session = host
        .open_session(project.config(), DiscoveryConfig::default(), capabilities())
        .expect("session");
    let outcome = host
        .set_workspace(
            session,
            &[project.root().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("the workspace resolves");
    assert!(outcome.attached.is_empty());
    assert!(matches!(
        outcome.errors.as_slice(),
        [(
            _,
            BaseError::Budget {
                kind: BaseBudgetKind::InputBytes,
                ..
            }
        )]
    ));
    assert_eq!(host.store().resident(), 0);
}

#[test]
fn a_connection_without_a_workspace_root_stays_detached() {
    let (mut host, io) = host();
    let project = Project::new();
    let session = host
        .open_session(project.config(), DiscoveryConfig::default(), capabilities())
        .expect("session");
    let outcome = host
        .set_workspace(session, &[], WorkspaceSource::WorkspaceFolders)
        .expect("an empty workspace is detached, not an error");
    assert!(outcome.is_detached());
    assert!(outcome.roots.is_empty());
    assert!(outcome.degraded.is_some());
    let status = host.session(session).expect("session").status();
    assert!(status.degraded.is_some());
    assert!(status.roots.is_empty());
    assert_eq!(host.store().resident(), 0);
    assert_eq!(io.reads(), 0, "the host cwd is never substituted");
}

#[test]
fn clearing_the_workspace_detaches_an_attached_connection() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (session, outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&outcome);
    host.did_open(
        session,
        &project.uri(UTIL),
        1,
        fixtures::util_source("helper"),
    )
    .expect("open");
    assert_eq!(host.store().resident(), 1);

    let outcome = host
        .set_workspace(session, &[], WorkspaceSource::WorkspaceFolders)
        .expect("clearing the workspace is a detached state");
    assert!(outcome.is_detached());
    assert!(outcome.roots.is_empty());
    assert!(outcome.degraded.is_some());
    let session = host.session(session).expect("session");
    assert!(session.roots().is_empty(), "old roots are retired");
    assert!(session.identities().is_empty(), "old views are retired");
    assert!(
        session.status().degraded.is_some(),
        "the connection is visibly degraded"
    );
    assert_eq!(
        host.store().resident(),
        0,
        "the base no connection pins is released"
    );
    assert!(
        host.snapshot_for(session.id(), &identity).is_err(),
        "a retired view cannot answer a query"
    );
}

#[test]
fn a_document_outside_the_session_workspace_stays_detached() {
    let (mut host, _io) = host();
    let project = Project::new();
    let session = host
        .open_session(project.config(), DiscoveryConfig::default(), capabilities())
        .expect("session");
    // The advertised workspace is the module directory; discovery attaches the
    // enclosing project, whose root reaches above the advertised scope.
    let outcome = host
        .set_workspace(
            session,
            &[project.path("entry")],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("workspace resolves");
    let identity = only_identity(&outcome);
    assert_eq!(
        identity.root(),
        project.root(),
        "the base is the enclosing project"
    );

    let outside = project.path("outside.ets");
    assert_eq!(
        host.did_open(
            session,
            &project.uri("outside.ets"),
            1,
            "export const outside = 1;\n"
        )
        .expect("open"),
        DocumentScope::Detached,
        "a file the connection did not advertise is not owned"
    );
    assert_eq!(
        host.attach_file(session, &outside)
            .expect("file-driven resolution"),
        None,
        "the base must not make an out-of-scope file addressable"
    );
    assert_eq!(
        host.did_open(
            session,
            &project.uri("entry/src/main/ets/common/Util.ets"),
            1,
            fixtures::util_source("helper"),
        )
        .expect("open"),
        DocumentScope::Owned(identity.clone()),
        "a file inside the advertised workspace is owned"
    );

    let snapshot = host
        .snapshot_for(session, &identity)
        .expect("query snapshot");
    assert!(
        snapshot.document_by_path(&outside).is_none(),
        "the out-of-scope overlay is not aggregated into this connection's snapshot"
    );
    assert!(
        snapshot
            .text_for_path(&outside)
            .is_none_or(|text| !text.contains("outside = 1")),
        "the out-of-scope text never reaches the snapshot"
    );
    assert_eq!(
        host.session(session).expect("session").document_count(),
        2,
        "the detached document keeps its own overlay without project semantics"
    );
}

#[test]
fn a_workspace_without_a_project_reports_a_degraded_connection() {
    let (mut host, _io) = host();
    let project = Project::new();
    let empty = project
        .root()
        .parent()
        .expect("temp parent")
        .join("empty-workspace");
    std::fs::create_dir_all(&empty).expect("empty directory");
    let session = host
        .open_session(project.config(), DiscoveryConfig::default(), capabilities())
        .expect("session");
    let outcome = host
        .set_workspace(session, &[empty], WorkspaceSource::WorkspaceFolders)
        .expect("the workspace resolves");
    assert!(outcome.is_detached());
    assert_eq!(outcome.attached.len(), 0);
    assert!(outcome.degraded.is_some());
    let status = host.session(session).expect("session").status();
    assert!(status.degraded.is_some());
    assert!(
        host.did_open(session, &project.uri(UTIL), 1, "x")
            .map(|scope| scope == DocumentScope::Detached)
            .expect("a detached open is tracked")
    );
    assert_eq!(host.session(session).expect("session").document_count(), 1);
}

#[test]
fn an_explicit_project_outside_the_workspace_is_attached() {
    let (mut host, _io) = host();
    let project = Project::new();
    let outside = project.root().parent().expect("temp parent").to_path_buf();
    let discovery = DiscoveryConfig::new(
        arkts_lsp::config::DiscoveryMode::Explicit,
        0,
        1,
        vec![project.root().to_path_buf()],
    )
    .expect("explicit discovery");
    let session = host
        .open_session(project.config(), discovery, capabilities())
        .expect("session");
    let outcome = host
        .set_workspace(session, &[outside], WorkspaceSource::WorkspaceFolders)
        .expect("the workspace resolves");
    assert_eq!(outcome.attached.len(), 1);
    assert_eq!(host.store().loads(), 1);
}

#[test]
fn closing_a_connection_releases_only_unpinned_bases() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (left, left_outcome) = open_workspace(&mut host, &project);
    let (right, right_outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&left_outcome);
    assert_eq!(identity, only_identity(&right_outcome));
    host.did_open(left, &project.uri(UTIL), 1, fixtures::util_source("left"))
        .expect("left open");
    let base_status = host.status().bases[0].clone();
    let release = host.close_session(left).expect("close");
    assert!(
        release.released.is_empty(),
        "the other connection pins the base"
    );
    assert_eq!(host.status().bases.len(), 1);
    assert_eq!(
        host.status().bases[0],
        base_status,
        "the shared base is unchanged"
    );
    // The remaining connection still answers from the same base.
    assert_eq!(
        definition_uris(&mut host, right, &identity, &project),
        vec![project.uri(UTIL)]
    );
    let release = host.close_session(right).expect("close");
    assert_eq!(release.released, vec![identity]);
    assert_eq!(host.status().bases.len(), 0);
    assert_eq!(host.sessions(), 0);
    assert!(matches!(
        host.close_session(right),
        Err(HostError::UnknownSession(_))
    ));
}

#[test]
fn closing_the_last_connection_physically_releases_the_base_snapshot() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (session, outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&outcome);
    let base = host
        .store()
        .base_for_root(project.root())
        .expect("the resident base");
    let snapshot = Arc::downgrade(base.snapshot());
    drop(base);

    let release = host.close_session(session).expect("close");
    assert_eq!(release.released, vec![identity]);
    assert!(
        snapshot.upgrade().is_none(),
        "the base's AnalysisSnapshot must be physically released after the last lease"
    );
}

#[test]
fn a_workspace_replacement_retires_the_old_base() {
    let (mut host, _io) = host();
    let first = Project::new();
    let second = Project::new();
    let (session, first_outcome) = open_workspace(&mut host, &first);
    assert_eq!(first_outcome.attached.len(), 1);
    let old_identity = only_identity(&first_outcome);
    // The same connection now serves another project. The old base is no
    // longer pinned by any connection and is released.
    let outcome = host
        .set_workspace(
            session,
            &[second.root().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("workspace resolves");
    assert_eq!(outcome.attached.len(), 1);
    assert_ne!(only_identity(&outcome), old_identity);
    assert!(
        host.store().get(&old_identity).is_none(),
        "the replaced base is not resident"
    );
    assert_eq!(host.status().bases.len(), 1);
}

#[test]
fn two_sessions_with_different_sdk_configurations_get_distinct_identities() {
    let (first, second) = (Project::new(), Project::new());
    // Two sessions with different SDK roots are two identities over one path.
    let io = Arc::new(CountingIo::new());
    let mut host = SharedWorkspaceHost::with_loader(BaseBudget::default(), io);
    let mut other = second.config();
    other.sdk_root = second.root().join("different-sdk");
    let left = host
        .open_session(first.config(), DiscoveryConfig::default(), capabilities())
        .expect("session");
    let right = host
        .open_session(other, DiscoveryConfig::default(), capabilities())
        .expect("session");
    let left_outcome = host
        .set_workspace(
            left,
            &[first.root().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("left workspace");
    let right_outcome = host
        .set_workspace(
            right,
            &[first.root().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("right workspace");
    assert_ne!(only_identity(&left_outcome), only_identity(&right_outcome));
    assert_eq!(host.store().resident(), 2);
}

#[test]
fn a_connection_that_was_never_opened_is_refused() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (session, outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&outcome);
    host.close_session(session).expect("close");
    assert!(matches!(
        host.snapshot_for(session, &identity),
        Err(HostError::UnknownSession(id)) if id == session
    ));
    assert!(matches!(
        host.did_close(session, "file:///x.ets"),
        Err(HostError::UnknownSession(id)) if id == session
    ));
}

#[test]
fn a_ranged_edit_from_a_full_sync_client_is_refused() {
    let (mut host, _io) = host();
    let project = Project::new();
    let session = host
        .open_session(
            project.config(),
            DiscoveryConfig::default(),
            SessionCapabilities {
                incremental_changes: false,
                ..capabilities()
            },
        )
        .expect("session");
    host.set_workspace(
        session,
        &[project.root().to_path_buf()],
        WorkspaceSource::WorkspaceFolders,
    )
    .expect("workspace");
    let uri = project.uri(UTIL);
    host.did_open(session, &uri, 1, fixtures::util_source("helper"))
        .expect("open");
    assert!(matches!(
        host.did_change(
            session,
            &uri,
            2,
            &[SessionEdit::Ranged {
                start: EditPosition {
                    line: 0,
                    character: 16
                },
                end: EditPosition {
                    line: 0,
                    character: 22
                },
                text: "renamed".to_string(),
            }],
        ),
        Err(HostError::Overlay(OverlayError::Rejected { .. }))
    ));
    // A whole-document change is what a full-sync client may send.
    host.did_change(
        session,
        &uri,
        2,
        &[SessionEdit::Full(fixtures::util_source("renamed"))],
    )
    .expect("full change");
}

#[test]
fn a_changed_sdk_generation_rebinds_every_open_session() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (first, first_outcome) = open_workspace(&mut host, &project);
    let first_identity = only_identity(&first_outcome);
    let retained_old = host
        .snapshot_for(first, &first_identity)
        .expect("retain the pre-revalidation snapshot");
    // The first connection has unsaved text: the identity move must keep the
    // overlay, not just the base.
    // The overlay keeps the imported name so the cross-file definition still
    // resolves while the text proves the overlay survived the identity move.
    let overlay = format!(
        "// overlay kept across the rebind\n{}",
        fixtures::util_source("helper")
    );
    host.did_open(first, &project.uri(UTIL), 1, overlay.clone())
        .expect("open");
    // Same project, same configuration, same paths — only the SDK tree gains a
    // declaration root. No watcher reports it, so the probe hit itself must
    // revalidate the loaded identity axis.
    project.write_sdk(
        "harmonyos/ets/@ohos.extra.d.ts",
        "declare namespace extra { const value: number; }\n",
    );
    let (second, second_outcome) = open_workspace(&mut host, &project);
    let second_identity = only_identity(&second_outcome);
    assert_ne!(
        first_identity, second_identity,
        "a changed SDK content generation is a different project context"
    );
    assert_ne!(
        first_identity.sdk_generation(),
        second_identity.sdk_generation(),
        "the SDK generation axis moved"
    );
    assert_eq!(host.store().loads(), 2, "the stale base was loaded again");
    assert_eq!(host.store().stale_revalidations(), 1);
    assert_eq!(retained_old.parse_cache().budget_bytes(), 0);
    assert_eq!(retained_old.parse_cache().resident_bytes(), 0);
    assert_eq!(retained_old.member_candidate_stats().budget_bytes, 0);
    assert_eq!(retained_old.member_candidate_stats().resident_bytes, 0);
    assert_eq!(
        retained_old.member_candidate_stats().spelling_cache_bytes,
        0
    );
    assert!(
        host.store().get(&first_identity).is_none(),
        "the stale identity is not resident"
    );
    // The replacement is reconciled for the session that did not trigger it:
    // its old view is gone and its new queries use the new identity.
    let first_session = host.session(first).expect("first session");
    assert!(
        !first_session.has_view(&first_identity),
        "the stale view is dropped"
    );
    assert!(
        first_session.has_view(&second_identity),
        "the new base is attached"
    );
    assert!(
        host.snapshot_for(first, &first_identity).is_err(),
        "a dropped view cannot answer a query"
    );
    let rebounded = host
        .snapshot_for(first, &second_identity)
        .expect("the rebound view answers");
    assert_eq!(
        rebounded.text_for_path(&project.path(UTIL)).as_deref(),
        Some(overlay.as_str()),
        "the connection keeps its overlay across the identity move"
    );
    assert_eq!(
        definition_uris(&mut host, first, &second_identity, &project),
        vec![project.uri(UTIL)],
        "the rebound connection answers on the new base"
    );
    assert_eq!(
        definition_uris(&mut host, second, &second_identity, &project),
        vec![project.uri(UTIL)],
        "the triggering connection answers on the new base"
    );
}

#[test]
fn a_replacement_rebinds_every_open_session() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (left, left_outcome) = open_workspace(&mut host, &project);
    let (right, right_outcome) = open_workspace(&mut host, &project);
    let old_identity = only_identity(&left_outcome);
    assert_eq!(old_identity, only_identity(&right_outcome));
    let left_overlay = fixtures::util_source("leftOverlay");
    let right_overlay = fixtures::util_source("rightOverlay");
    host.did_open(left, &project.uri(UTIL), 1, left_overlay.clone())
        .expect("left open");
    host.did_open(right, &project.uri(UTIL), 1, right_overlay.clone())
        .expect("right open");

    // A third connection triggers the revalidation; it must not be the only
    // session that moves.
    project.write_sdk(
        "harmonyos/ets/@ohos.extra.d.ts",
        "declare namespace extra { const value: number; }\n",
    );
    let (_trigger, trigger_outcome) = open_workspace(&mut host, &project);
    let new_identity = only_identity(&trigger_outcome);
    assert_ne!(new_identity, old_identity);
    for (session, overlay, label) in [
        (left, &left_overlay, "left"),
        (right, &right_overlay, "right"),
    ] {
        let state = host.session(session).expect("session");
        assert!(!state.has_view(&old_identity), "{label} left the old view");
        assert!(
            state.has_view(&new_identity),
            "{label} moved to the new view"
        );
        let snapshot = host
            .snapshot_for(session, &new_identity)
            .expect("rebound snapshot");
        assert_eq!(
            snapshot.text_for_path(&project.path(UTIL)).as_deref(),
            Some(overlay.as_str()),
            "{label} kept its own overlay"
        );
    }
}

#[test]
fn two_projects_share_the_one_host_input_cache() {
    let (mut host, _io) = host();
    let first = Project::new();
    let second = Project::new();
    let (left, left_outcome) = open_workspace(&mut host, &first);
    assert_eq!(left_outcome.attached.len(), 1);
    let after_first = host.store().shared_input_stats();
    assert!(
        after_first.cache_owned_bytes > 0,
        "the host-level cache observed the first project: {after_first:?}"
    );
    let (right, right_outcome) = open_workspace(&mut host, &second);
    assert_eq!(right_outcome.attached.len(), 1);
    assert_eq!(host.store().resident(), 2);
    let after_second = host.store().shared_input_stats();
    // The two fixture worktrees hold identical bytes, so the second load adds
    // no second text/parse payload and no second content identity: the host
    // cache is the one reused layer.
    assert_eq!(
        after_second.cache_owned_bytes, after_first.cache_owned_bytes,
        "identical worktree bytes add no second payload"
    );
    assert_eq!(
        after_second.content_entries, after_first.content_entries,
        "one content identity serves both worktrees"
    );
    assert_eq!(
        after_second.parses, after_first.parses,
        "the second load reuses the first load's raw parses"
    );
    // Both connections answer from their own base while the host keeps one
    // disk cache.
    assert_eq!(
        definition_uris(&mut host, left, &only_identity(&left_outcome), &first),
        vec![first.uri(UTIL)]
    );
    assert_eq!(
        definition_uris(&mut host, right, &only_identity(&right_outcome), &second),
        vec![second.uri(UTIL)]
    );
}

/// Two worktrees with identical source bytes share the immutable raw text and
/// parse objects while each path keeps its own read, wrapper and snapshot
/// The edit half shows a new content key in one worktree only.
#[test]
fn two_worktrees_with_the_same_bytes_share_raw_parse_data_across_paths() {
    let (mut host, io) = host();
    let first = Project::new();
    let second = Project::new();
    let (left, left_outcome) = open_workspace(&mut host, &first);
    let parses_after_first = host.store().shared_input_stats().parses;
    io.reset();
    let (right, right_outcome) = open_workspace(&mut host, &second);
    assert_eq!(
        host.store().shared_input_stats().parses,
        parses_after_first,
        "the second worktree reuses the first worktree's raw parses"
    );
    assert!(
        io.source_reads().contains(&second.path(UTIL)),
        "each worktree path is still read once: {:?}",
        io.source_reads()
    );

    let left_id = only_identity(&left_outcome);
    let right_id = only_identity(&right_outcome);
    let left_snapshot = host.snapshot_for(left, &left_id).expect("left snapshot");
    let right_snapshot = host.snapshot_for(right, &right_id).expect("right snapshot");
    let left_util = left_snapshot
        .parse_file(&first.path(UTIL))
        .expect("left parse");
    let right_util = right_snapshot
        .parse_file(&second.path(UTIL))
        .expect("right parse");
    assert!(
        left_util.text.shares_text_with(&right_util.text),
        "one immutable text generation serves both worktrees"
    );
    assert!(
        Arc::ptr_eq(&left_util.output, &right_util.output),
        "one raw parse per content key, not per path"
    );
    assert_ne!(
        left_util.key.path, right_util.key.path,
        "the project wrapper and its key stay path-specific"
    );

    // Editing one worktree publishes a new content key for it without
    // touching what the other worktree (or the old snapshot) already holds.
    let changed = fixtures::util_source("afterEdit");
    first.write(UTIL, &changed);
    let report = host.did_change_watched_files(&[arkts_lsp::analysis::host::WatchedChange::new(
        first.path(UTIL),
        arkts_lsp::analysis::host::WatchedChangeKind::Changed,
    )]);
    assert!(
        matches!(
            report.changes.as_slice(),
            [BaseObservation {
                change: BaseChange::Reloaded,
                ..
            }]
        ),
        "only the edited worktree's base reloads: {report:#?}"
    );
    let left_fresh = host
        .snapshot_for(left, &left_id)
        .expect("fresh left snapshot");
    let left_edited = left_fresh
        .parse_file(&first.path(UTIL))
        .expect("edited parse");
    assert_eq!(left_edited.text.text(), changed);
    assert!(!Arc::ptr_eq(&left_util.output, &left_edited.output));
    let right_fresh = host
        .snapshot_for(right, &right_id)
        .expect("right snapshot is unchanged");
    let right_again = right_fresh
        .parse_file(&second.path(UTIL))
        .expect("right parse");
    assert!(
        Arc::ptr_eq(&right_util.output, &right_again.output),
        "the untouched worktree keeps the old content generation"
    );
    assert_eq!(left_util.text.text(), fixtures::util_source("helper"));
}

#[test]
fn a_changed_manifest_rebinds_an_existing_connection() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (session, outcome) = open_workspace(&mut host, &project);
    let old_identity = only_identity(&outcome);
    let retained_old = host
        .snapshot_for(session, &old_identity)
        .expect("retain the pre-reload snapshot");
    // A second target changes the project's effective configuration; the
    // watcher batch must publish a new identity and move the connection's view.
    project.write(
        "build-profile.json5",
        "{\n  \"app\": { \"signingConfigs\": [] },\n  \"modules\": [\n    {\n      \
         \"name\": \"entry\",\n      \"srcPath\": \"./entry\",\n      \"targets\": [\n        \
         { \"name\": \"default\" },\n        { \"name\": \"extra\" }\n      ]\n    }\n  ]\n}\n",
    );
    let report = host.did_change_watched_files(&[arkts_lsp::analysis::host::WatchedChange::new(
        project.path("build-profile.json5"),
        arkts_lsp::analysis::host::WatchedChangeKind::Changed,
    )]);
    assert!(
        matches!(
            report.changes.as_slice(),
            [BaseObservation {
                change: BaseChange::Replaced,
                ..
            }]
        ),
        "a manifest change replaces the identity: {report:#?}"
    );
    let new_identity = report.changes[0]
        .current
        .clone()
        .expect("the replacement identity");
    assert_eq!(retained_old.parse_cache().budget_bytes(), 0);
    assert_eq!(retained_old.parse_cache().resident_bytes(), 0);
    assert_eq!(retained_old.member_candidate_stats().budget_bytes, 0);
    assert_eq!(retained_old.member_candidate_stats().resident_bytes, 0);
    assert_eq!(
        retained_old.member_candidate_stats().spelling_cache_bytes,
        0
    );
    assert_ne!(new_identity, old_identity);
    let session_state = host.session(session).expect("session");
    assert!(
        !session_state.has_view(&old_identity),
        "the old view is retired"
    );
    assert!(
        session_state.has_view(&new_identity),
        "the new view is attached"
    );
    assert_eq!(
        definition_uris(&mut host, session, &new_identity, &project),
        vec![project.uri(UTIL)]
    );
}

/// A host under an explicit resource envelope, plus its counting provider.
fn budgeted_host(budget: HostBudget) -> (SharedWorkspaceHost, Arc<CountingIo>) {
    let io = Arc::new(CountingIo::new());
    (
        SharedWorkspaceHost::with_host_budget_and_loader(budget, io.clone()),
        io,
    )
}

#[test]
fn two_connections_share_one_context_watcher_until_the_last_release() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (left, left_outcome) = open_workspace(&mut host, &project);
    let (right, right_outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&left_outcome);
    assert_eq!(identity, only_identity(&right_outcome));

    let watchers = host.status().watchers;
    assert_eq!(watchers.len(), 1, "one context, one watcher subscription");
    assert_eq!(watchers[0].identity, identity);
    assert_eq!(watchers[0].subscribers, 2);

    let release = host
        .close_session(left)
        .expect("close the first connection");
    assert!(
        release.watchers_released.is_empty(),
        "the second subscriber keeps the watcher"
    );
    let watchers = host.status().watchers;
    assert_eq!(watchers.len(), 1);
    assert_eq!(watchers[0].subscribers, 1);
    assert_eq!(host.store().resident(), 1, "the context is still leased");

    let release = host
        .close_session(right)
        .expect("close the last connection");
    assert_eq!(release.released, vec![identity.clone()]);
    assert_eq!(
        release.watchers_released,
        vec![identity],
        "the last release stops the watcher"
    );
    assert!(host.status().watchers.is_empty());
    assert_eq!(host.store().resident(), 0);
}

#[test]
fn an_explicit_unload_releases_only_its_own_lease_and_resume_restores_it() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (leaving, leaving_outcome) = open_workspace(&mut host, &project);
    let (staying, staying_outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&leaving_outcome);
    assert_eq!(identity, only_identity(&staying_outcome));
    let stamp = host
        .session(leaving)
        .expect("leaving session")
        .view_stamp(&identity)
        .expect("a stamp before the unload");
    assert!(
        host.did_open(leaving, &project.uri(INDEX), 1, fixtures::index_source())
            .expect("open before unload")
            == DocumentScope::Owned(identity.clone())
    );

    let outcome = host
        .unload_project(leaving, project.root())
        .expect("unload the project");
    assert!(!outcome.already_unloaded);
    assert_eq!(outcome.released_contexts, vec![identity.clone()]);
    assert!(
        outcome.watchers_released.is_empty(),
        "the peer still subscribes"
    );
    assert_eq!(outcome.detached_documents, 1);
    assert!(outcome.root_still_leased);
    let leaving_session = host.session(leaving).expect("leaving session");
    assert!(
        leaving_session
            .base_for_path(&project.path(INDEX))
            .is_none(),
        "the unloaded connection no longer leases the context"
    );
    assert!(!leaving_session.accepts(&identity, stamp), "stale stamp");
    assert!(leaving_session.is_paused(project.root()));
    assert!(host.snapshot_for(leaving, &identity).is_err());
    // Automatic/file-driven attachment is suppressed while paused.
    assert_eq!(
        host.did_open(
            leaving,
            &project.uri(UTIL),
            2,
            fixtures::util_source("helper")
        )
        .expect("open while paused"),
        DocumentScope::Detached
    );
    // The peer still answers from the shared context.
    assert_eq!(
        definition_uris(&mut host, staying, &identity, &project),
        vec![project.uri(UTIL)]
    );
    assert_eq!(host.status().watchers[0].subscribers, 1);

    // Unloading again is idempotent rather than an error.
    let again = host
        .unload_project(leaving, project.root())
        .expect("repeat unload");
    assert!(again.already_unloaded);

    let resumed = host
        .resume_project(leaving, project.root())
        .expect("resume the project");
    assert_eq!(resumed.attached, Some(identity.clone()));
    assert_eq!(resumed.remaining_contexts, 1);
    assert!(
        !host
            .session(leaving)
            .expect("leaving session")
            .is_paused(project.root())
    );
    assert_eq!(
        host.did_open(leaving, &project.uri(INDEX), 3, fixtures::index_source())
            .expect("open after resume"),
        DocumentScope::Owned(identity.clone())
    );
    assert_eq!(host.status().watchers[0].subscribers, 2);
}

#[test]
fn an_unknown_or_not_paused_project_is_refused_with_an_actionable_message() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (session, _) = open_workspace(&mut host, &project);
    let unknown = project
        .root()
        .parent()
        .expect("the fixture has a parent")
        .join("not-a-project");
    let error = host
        .unload_project(session, &unknown)
        .expect_err("an unknown project is refused");
    assert!(
        error.message().contains("does not lease"),
        "{}",
        error.message()
    );
    let error = host
        .resume_project(session, project.root())
        .expect_err("resuming an attached project is refused");
    assert!(
        error.message().contains("no unloaded project contains"),
        "{}",
        error.message()
    );
}

#[test]
fn the_connection_budget_refuses_the_next_session_without_evicting_the_first() {
    let (mut host, _io) = budgeted_host(HostBudget {
        max_connections: 1,
        ..HostBudget::default()
    });
    let project = Project::new();
    let (first, first_outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&first_outcome);
    let error = host
        .open_session(project.config(), DiscoveryConfig::default(), capabilities())
        .expect_err("the host is at its connection limit");
    let message = error.message();
    assert!(message.contains("connection-count"), "{message}");
    assert!(message.contains("limit 1"), "{message}");
    assert!(message.contains("max_connections"), "{message}");
    assert_eq!(host.sessions(), 1, "the first connection is untouched");
    assert_eq!(
        definition_uris(&mut host, first, &identity, &project),
        vec![project.uri(UTIL)]
    );
}

#[test]
fn the_global_auto_project_budget_refuses_only_the_new_context() {
    let (mut host, _io) = budgeted_host(HostBudget {
        max_auto_projects: 1,
        ..HostBudget::default()
    });
    let first_project = Project::new();
    let second_project = Project::new();
    let (first, first_outcome) = open_workspace(&mut host, &first_project);
    let first_identity = only_identity(&first_outcome);

    let second = host
        .open_session(
            second_project.config(),
            DiscoveryConfig::default(),
            capabilities(),
        )
        .expect("the connection budget admits a session");
    let second_outcome = host
        .set_workspace(
            second,
            &[second_project.root().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("the workspace resolves; the project is refused");
    assert!(second_outcome.attached.is_empty());
    assert_eq!(second_outcome.errors.len(), 1);
    let (root, error) = &second_outcome.errors[0];
    assert_eq!(root, second_project.root());
    let message = error.message();
    assert!(message.contains("auto-project-count"), "{message}");
    assert!(message.contains("limit 1"), "{message}");
    assert!(message.contains("arkts.unloadProject"), "{message}");
    assert!(message.contains("max_auto_projects"), "{message}");
    let status = host.session(second).expect("second session").status();
    assert_eq!(
        status.refusals.len(),
        1,
        "the refusal is reported, not silent"
    );

    // The first connection's active context is not evicted.
    assert_eq!(
        definition_uris(&mut host, first, &first_identity, &first_project),
        vec![first_project.uri(UTIL)]
    );
    assert_eq!(host.store().resident(), 1);
    assert_eq!(host.status().automatic_projects, 1);

    // Closing the first connection frees the automatic slot: the same
    // workspace now resolves for the second connection.
    host.close_session(first)
        .expect("close the first connection");
    let retry = host
        .set_workspace(
            second,
            &[second_project.root().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("the workspace resolves after release");
    assert_eq!(retry.attached.len(), 1);
    assert!(retry.errors.is_empty());
}

#[test]
fn the_cache_byte_budget_reclaims_instead_of_refusing_a_query() {
    let (mut host, _io) = budgeted_host(HostBudget {
        cache_bytes: 512,
        ..HostBudget::default()
    });
    let project = Project::new();
    let (session, outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&outcome);
    let status = host.status();
    assert_eq!(status.host_budget.cache_bytes, 512);
    assert_eq!(status.shared_inputs.budget_bytes, 512);
    assert!(
        status.shared_inputs.cache_owned_bytes <= 512,
        "cache ownership stays within the byte budget: {}",
        status.shared_inputs.cache_owned_bytes
    );
    // The load answered even though its payload was too large to retain.
    assert_eq!(
        definition_uris(&mut host, session, &identity, &project),
        vec![project.uri(UTIL)]
    );
}

#[test]
fn member_candidate_partitions_follow_live_contexts_without_multiplying_the_envelope() {
    let (mut host, _io) = host();
    let first_project = Project::new();
    let (first, _) = open_workspace(&mut host, &first_project);
    let partition = host.status().memory_budget.member_candidates_bytes();
    let first_budget = host.status().bases[0].member_candidates.budget_bytes;
    assert_eq!(first_budget, partition);

    let second_project = Project::new();
    let (second, second_outcome) = open_workspace(&mut host, &second_project);
    let second_identity = only_identity(&second_outcome);
    let retained_second = host
        .snapshot_for(second, &second_identity)
        .expect("retain the second project's snapshot");
    let shares = host
        .status()
        .bases
        .iter()
        .map(|base| base.member_candidates.budget_bytes)
        .collect::<Vec<_>>();
    assert_eq!(shares.len(), 2);
    assert!(shares.iter().all(|bytes| *bytes == partition / 2));
    assert!(shares.iter().sum::<usize>() <= partition);

    host.close_session(second).unwrap();
    let retired_candidates = retained_second.member_candidate_stats();
    assert_eq!(retired_candidates.budget_bytes, 0);
    assert_eq!(retired_candidates.resident_bytes, 0);
    assert_eq!(retired_candidates.spelling_cache_bytes, 0);
    assert_eq!(retained_second.parse_cache().budget_bytes(), 0);
    assert_eq!(retained_second.parse_cache().resident_bytes(), 0);
    assert_eq!(
        host.store()
            .bases()
            .next()
            .unwrap()
            .snapshot()
            .member_candidate_stats()
            .budget_bytes,
        partition
    );
    let live_context_bytes = host
        .store()
        .bases()
        .map(|base| base.snapshot().member_candidate_stats().budget_bytes)
        .sum::<usize>();
    assert_eq!(
        live_context_bytes + retired_candidates.budget_bytes,
        partition,
        "retained snapshots cannot keep a second writable admission"
    );
    let retained_parse = retained_second.parse_cache().budget_bytes();
    let live_parse = host
        .store()
        .bases()
        .map(|base| base.snapshot().parse_cache().budget_bytes())
        .sum::<usize>();
    assert_eq!(
        retained_parse + live_parse,
        host.status().memory_budget.parse_cache_bytes()
    );
    assert!(host.close_session(first).is_ok());
}

#[test]
fn open_document_text_is_admitted_by_one_cross_session_private_input_partition() {
    let memory = arkts_lsp::LspMemoryBudget::balanced(8 * 1024 * 1024);
    let (mut host, _io) = budgeted_host(HostBudget {
        accounted_cache_bytes: memory.total_bytes(),
        cache_bytes: memory.shared_inputs_bytes(),
        ..HostBudget::default()
    });
    let project = Project::new();
    let (first, _) = open_workspace(&mut host, &project);
    let (second, _) = open_workspace(&mut host, &project);
    let uri = project.uri(UTIL);
    let text = "x".repeat(1_200_000);

    host.did_open(first, &uri, 1, text.clone())
        .expect("the first session fits the private-input partition");
    let error = host
        .did_open(second, &uri, 1, text)
        .expect_err("the second session cannot allocate a second private-input partition");
    let HostError::Overlay(OverlayError::Budget(refusal)) = error else {
        panic!("expected a private-input refusal, got {error:?}");
    };
    assert_eq!(refusal.kind, HostBudgetKind::PrivateInputBytes);
    assert_eq!(refusal.limit, memory.private_inputs_bytes() as u64);
    let status = host.status();
    assert_eq!(
        status.private_inputs.budget_bytes,
        memory.private_inputs_bytes()
    );
    assert_eq!(status.private_inputs.active_bytes, 1_200_000);
    assert_eq!(status.private_inputs.sessions, 2);
    assert_eq!(
        status.private_inputs.fair_share_bytes,
        memory.private_inputs_bytes() / 2
    );
    let error = host
        .did_change(first, &uri, 2, &[SessionEdit::Full("x".repeat(2_500_000))])
        .expect_err("an edit that exceeds the shared partition is refused before commit");
    let HostError::Overlay(OverlayError::Budget(refusal)) = error else {
        panic!("expected a private-input edit refusal, got {error:?}");
    };
    assert_eq!(refusal.kind, HostBudgetKind::PrivateInputBytes);
    assert_eq!(host.status().private_inputs.active_bytes, 1_200_000);

    host.did_close(first, &uri).unwrap();
    host.did_open(second, &uri, 1, "x".repeat(1_200_000))
        .expect("closing the first overlay releases room for the second");
    assert_eq!(host.status().private_inputs.active_bytes, 1_200_000);
    host.close_session(first).unwrap();
    host.close_session(second).unwrap();
    assert_eq!(host.status().private_inputs.active_bytes, 0);
}

#[test]
fn inflight_snapshot_leases_are_reported_separately_and_released() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (session, outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&outcome);
    assert_eq!(host.status().inflight_snapshots, 0);

    let first = host.snapshot_for(session, &identity).expect("first lease");
    let second = host.snapshot_for(session, &identity).expect("second lease");
    let status = host.status();
    assert_eq!(status.inflight_snapshots, 2);
    assert!(
        status.inflight_snapshot_bytes > 0,
        "a loaded project's logical input text is counted"
    );
    // The session's own snapshot cache is not an in-flight request.
    assert_eq!(
        status.inflight_snapshot_bytes,
        first.inputs().stats().text_bytes + second.inputs().stats().text_bytes
    );
    drop(first);
    assert_eq!(host.status().inflight_snapshots, 1);
    drop(second);
    let status = host.status();
    assert_eq!(status.inflight_snapshots, 0);
    assert_eq!(status.inflight_snapshot_bytes, 0);
}

#[test]
fn shutdown_releases_sessions_contexts_watchers_and_cache_ownership() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (left, left_outcome) = open_workspace(&mut host, &project);
    let (right, _) = open_workspace(&mut host, &project);
    let identity = only_identity(&left_outcome);
    assert_eq!(host.status().watchers.len(), 1);
    let lease = host.snapshot_for(left, &identity).expect("in-flight lease");
    let pinned_base = host.store().get(&identity).expect("in-flight base");

    let report = host.shutdown();
    assert_eq!(report.sessions, 2);
    assert_eq!(report.contexts_released, 1);
    assert_eq!(report.watchers_stopped, 1);
    assert!(
        report.inflight_snapshots >= 1,
        "an abandoned worker's lease is reported, not hidden"
    );
    assert!(report.inflight_snapshot_bytes > 0);
    assert_eq!(host.sessions(), 0);
    assert!(host.status().bases.is_empty());
    assert!(host.status().watchers.is_empty());
    assert_eq!(host.status().shared_inputs.cache_owned_bytes, 0);
    assert_eq!(lease.parse_cache().budget_bytes(), 0);
    assert_eq!(lease.parse_cache().resident_bytes(), 0);
    assert_eq!(lease.member_candidate_stats().budget_bytes, 0);
    assert_eq!(lease.member_candidate_stats().resident_bytes, 0);
    assert_eq!(lease.member_candidate_stats().spelling_cache_bytes, 0);
    assert_eq!(pinned_base.snapshot().parse_cache().budget_bytes(), 0);
    assert_eq!(pinned_base.status().member_candidates.budget_bytes, 0);
    // Closing the abandoned connection twice is not required or possible.
    assert!(host.close_session(right).is_err());
}

#[test]
fn a_single_load_permit_admits_the_first_load_and_a_reload() {
    let (mut host, _io) = budgeted_host(HostBudget {
        max_concurrent_loads: 1,
        ..HostBudget::default()
    });
    let project = Project::new();
    let (session, outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&outcome);
    assert!(
        outcome.errors.is_empty(),
        "max_concurrent_loads = 1 must admit the first load: {:?}",
        outcome.errors
    );
    assert_eq!(host.status().load_refusals, 0);
    assert_eq!(
        definition_uris(&mut host, session, &identity, &project),
        vec![project.uri(UTIL)]
    );

    // A reload takes its own single permit after the first one was released.
    let reload = host
        .reload_project(session, project.root())
        .expect("a reload under max_concurrent_loads = 1");
    assert!(reload.observation.changed());
    assert_eq!(host.status().load_refusals, 0);
    assert_eq!(
        definition_uris(&mut host, session, &identity, &project),
        vec![project.uri(UTIL)]
    );
}

#[test]
fn a_two_permit_budget_admits_two_distinct_project_loads() {
    let (mut host, _io) = budgeted_host(HostBudget {
        max_concurrent_loads: 2,
        ..HostBudget::default()
    });
    let first = Project::new();
    let second = Project::new();
    let session = host
        .open_session(first.config(), DiscoveryConfig::default(), capabilities())
        .expect("session");
    let outcome = host
        .set_workspace(
            session,
            &[first.root().to_path_buf(), second.root().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("workspace resolves");
    assert_eq!(outcome.attached.len(), 2, "{:?}", outcome.errors);
    assert!(outcome.errors.is_empty(), "{:?}", outcome.errors);
    assert_eq!(host.status().load_refusals, 0);
}

#[test]
fn file_driven_attach_cannot_exceed_the_global_auto_project_budget() {
    let (mut host, _io) = budgeted_host(HostBudget {
        max_auto_projects: 1,
        ..HostBudget::default()
    });
    let first = Project::new();
    let second = Project::new();
    let session = host
        .open_session(first.config(), DiscoveryConfig::default(), capabilities())
        .expect("session");
    let outcome = host
        .set_workspace(
            session,
            &[first.root().to_path_buf(), second.root().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("workspace resolves");
    assert_eq!(outcome.attached.len(), 1);
    assert_eq!(outcome.errors.len(), 1);
    // Discovery may visit the two roots in either order; open a file in
    // whichever project the budget refused.
    let refused = if outcome.attached[0].root() == first.root() {
        &second
    } else {
        &first
    };
    assert_eq!(outcome.errors[0].0, refused.root());

    // Opening a file in the refused project must not attach it through the
    // file-driven path.
    let error = host
        .did_open(session, &refused.uri(INDEX), 1, fixtures::index_source())
        .expect_err("the automatic-project budget refuses the file-driven attach");
    let HostError::Budget(refusal) = error else {
        panic!("expected a host budget refusal, got {error:?}");
    };
    assert_eq!(refusal.kind, HostBudgetKind::AutoProjects);
    assert_eq!(host.status().automatic_projects, 1);
}

#[test]
fn resume_cannot_exceed_the_global_auto_project_budget() {
    let (mut host, _io) = budgeted_host(HostBudget {
        max_auto_projects: 1,
        ..HostBudget::default()
    });
    let first = Project::new();
    let second = Project::new();
    let (left, left_outcome) = open_workspace(&mut host, &first);
    let left_identity = only_identity(&left_outcome);
    let right = host
        .open_session(second.config(), DiscoveryConfig::default(), capabilities())
        .expect("second session");
    let refused = host
        .set_workspace(
            right,
            &[second.root().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("workspace resolves; the project is refused");
    assert!(refused.attached.is_empty());

    // Freeing the only slot lets the second connection attach its project.
    host.unload_project(left, first.root())
        .expect("unload the first project");
    assert!(
        host.session(left)
            .expect("left session")
            .is_paused(first.root())
    );
    let attached = host
        .set_workspace(
            right,
            &[second.root().to_path_buf()],
            WorkspaceSource::WorkspaceFolders,
        )
        .expect("workspace resolves after the slot is free");
    assert_eq!(attached.attached.len(), 1);
    assert_eq!(host.status().automatic_projects, 1);

    // The paused project cannot be resumed past the global limit while the
    // second connection still leases the only automatic slot.
    let error = host
        .resume_project(left, first.root())
        .expect_err("resume must respect the global auto-project budget");
    let HostError::Budget(refusal) = error else {
        panic!("expected a host budget refusal, got {error:?}");
    };
    assert_eq!(refusal.kind, HostBudgetKind::AutoProjects);
    assert_eq!(host.status().automatic_projects, 1);
    assert!(
        host.session(left)
            .expect("left session")
            .is_paused(first.root())
    );
    let _ = left_identity;
}

#[test]
fn unload_and_resume_accept_a_file_inside_the_project() {
    let (mut host, _io) = host();
    let project = Project::new();
    let (session, outcome) = open_workspace(&mut host, &project);
    let identity = only_identity(&outcome);
    let document = project.path(INDEX);
    let unloaded = host
        .unload_project(session, &document)
        .expect("a document URI resolves to its project root");
    assert_eq!(unloaded.root, project.root());
    assert!(unloaded.released_contexts.contains(&identity));
    assert!(host.snapshot_for(session, &identity).is_err());

    let resumed = host
        .resume_project(session, &document)
        .expect("the same file URI resumes its project");
    assert_eq!(resumed.root, project.root());
    assert_eq!(resumed.attached, Some(identity));
}

/// The parse configuration is part of what a shared cache may reuse: bytes
/// move across projects, parse trees do not, and
/// the last holder releases the payload.
#[test]
fn different_parse_configurations_share_text_but_not_parse_trees() {
    fn profile(compile: Option<&str>) -> String {
        let versions = compile
            .map(|value| {
                format!(r#", "compileSdkVersion": "{value}", "compatibleSdkVersion": "{value}""#)
            })
            .unwrap_or_default();
        format!(
            "{{\n  \"app\": {{ \"products\": [ {{ \"name\": \"default\"{versions} }} ] }},\n  \
             \"modules\": [ {{ \"name\": \"entry\", \"srcPath\": \"./entry\", \
             \"targets\": [ {{ \"name\": \"default\" }} ] }} ]\n}}\n"
        )
    }

    let (mut host, _io) = host();
    let first = Project::new();
    first.write("build-profile.json5", &profile(None));
    let second = Project::new();
    let second_profile = profile(Some("5.0.0(12)"));
    second.write("build-profile.json5", &second_profile);

    let (left, left_outcome) = open_workspace(&mut host, &first);
    let left_identity = only_identity(&left_outcome);
    let left_snapshot = host
        .snapshot_for(left, &left_identity)
        .expect("left snapshot");
    let left_util = left_snapshot
        .parse_file(&first.path(UTIL))
        .expect("left parse");
    let before = host.store().shared_input_stats();

    let (right, right_outcome) = open_workspace(&mut host, &second);
    assert_eq!(host.store().loads(), 2, "each project loads once");
    let right_identity = only_identity(&right_outcome);
    let right_snapshot = host
        .snapshot_for(right, &right_identity)
        .expect("right snapshot");
    let right_util = right_snapshot
        .parse_file(&second.path(UTIL))
        .expect("right parse");
    let after = host.store().shared_input_stats();

    assert_eq!(
        after.content_entries,
        before.content_entries + 1,
        "only the differing manifest is a new text content"
    );
    assert_eq!(
        after.unique_text_bytes,
        before.unique_text_bytes + second_profile.len(),
        "identical source bytes stay one shared text payload"
    );
    assert_eq!(
        after.parses,
        before.parses + 1,
        "the second project's ParseConfig parses the shared bytes once"
    );
    assert!(
        left_util.text.shares_text_with(&right_util.text),
        "the immutable text is shared across the configuration boundary"
    );
    assert!(
        !Arc::ptr_eq(&left_util.output, &right_util.output),
        "a different ParseConfig never reuses another project's parse tree"
    );
    drop((left_util, right_util, left_snapshot, right_snapshot));

    let report = host.shutdown();
    assert!(
        report.cache_owned_bytes_released > 0,
        "the shared payload was owned before the shutdown"
    );
    let stats = host.store().shared_input_stats();
    assert_eq!(stats.cache_owned_bytes, 0, "the last holder releases it");
    assert_eq!(
        stats.unique_parse_bytes, 0,
        "no raw parse payload outlives the last holder"
    );
    assert_eq!(stats.externally_retained_parse_bytes, 0);
}

/// unloading one project leaves the other project's answers
/// untouched, and the resumed project answers exactly like an independent cold
/// host over the same tree.
#[test]
fn unloading_one_project_leaves_the_other_and_matches_the_cold_baseline() {
    use arkts_lsp::analysis::check::{CheckProfile, diagnostics};
    use arkts_lsp::features::completion::completion;
    use lsp_types::Position;

    fn contextual_project(device: &str) -> Project {
        let project = Project::new();
        project.write(
            "build-profile.json5",
            r#"{
  "app": {
    "products": [
      {
        "name": "default",
        "compileSdkVersion": "5.0.0(12)",
        "compatibleSdkVersion": "5.0.0(10)",
        "bundleType": "app",
        "runtimeOS": "HarmonyOS"
      }
    ],
    "buildModeSet": [{ "name": "debug" }]
  },
  "modules": [
    {
      "name": "entry",
      "srcPath": "./entry",
      "targets": [{ "name": "default", "applyToProducts": ["default"] }]
    }
  ]
}"#,
        );
        project.write(
            "entry/src/main/module.json5",
            &format!("{{ module: {{ name: 'entry', type: 'entry', deviceTypes: ['{device}'] }} }}"),
        );
        project.write(
            INDEX,
            "import { future } from '@ohos.fixture';\nexport function run() { future(); }\n",
        );
        project.write_sdk(
            "sdk-pkg.json",
            "{\"meta\":{\"version\":\"1.0.0\"},\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}",
        );
        project.write_sdk(
            "openharmony/ets/api/@ohos.fixture.d.ts",
            "/**\n * @since 11\n * @syscap SystemCapability.Core\n */\nexport declare function future(): void;\n",
        );
        project.write_sdk(
            "openharmony/ets/api/device-define/phone.json",
            "{\"SysCaps\":[\"SystemCapability.Core\"]}",
        );
        project.write_sdk(
            "openharmony/ets/api/device-define/watch.json",
            "{\"SysCaps\":[]}",
        );
        project
    }

    fn observe(
        host: &mut SharedWorkspaceHost,
        session: u64,
        identity: &ProjectContextIdentity,
        project: &Project,
    ) -> (Vec<u32>, Vec<String>) {
        let snapshot = host
            .snapshot_for(session, identity)
            .expect("the leased snapshot answers");
        let page = project.uri(INDEX);
        let file = snapshot.file_id(&page).expect("the page has a file id");
        let codes = diagnostics(&snapshot, file, CheckProfile::Full)
            .iter()
            .map(|diagnostic| diagnostic.code.number())
            .collect();
        let line = 1;
        let column = "export function run() { future(".len() as u32;
        let labels = completion(
            &snapshot,
            &page,
            Position {
                line,
                character: column,
            },
        )
        .into_iter()
        .map(|item| item.label)
        .collect();
        (codes, labels)
    }

    let (mut shared, _io) = host();
    let first = contextual_project("phone");
    let second = contextual_project("watch");
    let (left, left_outcome) = open_workspace(&mut shared, &first);
    let (right, right_outcome) = open_workspace(&mut shared, &second);
    let left_identity = only_identity(&left_outcome);
    let right_identity = only_identity(&right_outcome);
    let left_before = observe(&mut shared, left, &left_identity, &first);
    let right_before = observe(&mut shared, right, &right_identity, &second);
    assert!(
        left_before.0.contains(&8002),
        "the phone project reports the compatibility risk: {:?}",
        left_before.0
    );
    assert!(
        right_before.0.contains(&8003),
        "the watch project reports the device exclusion: {:?}",
        right_before.0
    );

    // Unload one project: the other project's answers must not drift.
    let outcome = shared
        .unload_project(left, first.root())
        .expect("unload the first project");
    assert!(!outcome.already_unloaded);
    assert!(shared.snapshot_for(left, &left_identity).is_err());
    assert_eq!(
        observe(&mut shared, right, &right_identity, &second),
        right_before,
        "the remaining project's diagnostics and completion are unchanged"
    );

    // Resume: the project answers again, and an independent cold host over the
    // same tree answers identically.
    let resumed = shared
        .resume_project(left, first.root())
        .expect("resume the first project");
    let resumed_identity = resumed.attached.expect("the project re-attaches");
    assert_eq!(
        observe(&mut shared, left, &resumed_identity, &first),
        left_before,
        "the resumed project answers the same report it had before the unload"
    );

    let (mut cold_host, _cold_io) = host();
    let (cold_left, cold_outcome) = open_workspace(&mut cold_host, &first);
    let cold_identity = only_identity(&cold_outcome);
    let cold = observe(&mut cold_host, cold_left, &cold_identity, &first);
    assert_eq!(
        cold, left_before,
        "the resumed answer equals an independent cold computation"
    );
}
