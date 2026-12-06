//! R1-INPUT-POLICY: when the published input table stops being the project's
//! check targets, and when a published absence stops being an answer.
//!
//! Two behaviors are measured here:
//!
//! 1. **completeness honesty.** A project preload enumerates the check targets
//!    below the source-root plan and claims `InputCompleteness::is_complete()`.
//!    A source file created on disk afterwards is not in that enumeration, and
//!    the first *explicit* observation of it (the closure load `didOpen`
//!    performs) must withdraw the claim instead of leaving a whole-project
//!    answer over a stale table.
//! 2. **absence revocation.** A published absent file is a *negative
//!    observation* with a revision, not a permanent fact. It must be revoked by
//!    any later explicit observation that contradicts it: a published listing
//!    that holds the name as a file, or a load that reads the path (including
//!    the load an open document performs).
//!
//! The tests state the policy in the two directions that matter:
//!
//! * a query on a frozen snapshot stays IO-free and never revokes anything —
//!   including a query that would have read a path the inputs answer with an
//!   older absence;
//! * an **explicit, counted** loader/transaction step is the only thing that
//!   revokes, so `provider_reads()` never has to be talked out of a read to
//!   make an answer look preloaded.
//!
//! Boundaries covered: an unobserved disk change (documented scope + the
//! watcher residual), a budget-truncated reload, an unreadable target, a
//! deleted-then-recreated file, a stale snapshot after a reload, and the
//! negative controls that must *not* revoke (a save, a file outside the source
//! roots).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::snapshot::{AnalysisSnapshot, InputCompleteness};
use arkts_lsp::base_db::{DirAnswer, InputTransaction, InputView, LoaderIo, MemLoaderIo};
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::LanguageMode;
use arkts_lsp::text::{LanguageKind, path_to_uri};
use arkts_lsp_test_support::answers::codes;
use arkts_lsp_test_support::coords::position_of;
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::snapshot::diagnostics_for_path;
use arkts_lsp_test_support::snapshot::document_for;
use arkts_lsp_test_support::snapshot::host_with;
use arkts_lsp_test_support::snapshot::preloaded_host;

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/r1/policy";
const ETS_ROOT: &str = "/r1/policy/entry/src/main/ets";
const PAGE: &str = "/r1/policy/entry/src/main/ets/page.ets";
const HELPER: &str = "/r1/policy/entry/src/main/ets/helper.ets";
/// A source file the preload enumerates that no import reaches.
const UNUSED: &str = "/r1/policy/entry/src/main/ets/pages/unused.ets";
/// A source file that does **not** exist when the preload runs: `page.ets`
/// imports it, so the preload publishes its candidate paths as absent.
const LATE: &str = "/r1/policy/entry/src/main/ets/late.ets";
const OH_MODULES: &str = "/r1/policy/oh_modules";
const PKG_ENTRY: &str = "/r1/policy/oh_modules/pkg/index.ets";

/// [`PAGE`]'s text: one resolvable import and one that is missing at preload.
/// Both bindings are used and their values are exported, so the page itself
/// carries no unrelated unused declaration warning and the assertions below stay about import
/// *resolution* alone (`late` is never read, and the declaration stage's
/// unused-import warning — TS 6133, — is a different rule).
const PAGE_TEXT: &str = "import { helper } from './helper';\nimport { late } from './late';\nexport const total = helper;\nexport const other = late;\n";
const HELPER_TEXT: &str = "export const helper = 1;\n";
const UNUSED_TEXT: &str = "export const unused = 1;\n";
const LATE_TEXT: &str = "export const late = 1;\n";
const PKG_TEXT: &str = "export const packed = 1;\n";

/// The three files the preload enumerates: [`PAGE`], [`HELPER`], [`UNUSED`].
const PRELOAD_TARGETS: [&str; 3] = [PAGE, HELPER, UNUSED];

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS_ROOT),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: vec![PathBuf::from(OH_MODULES)],
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "r1-input-policy".to_string(),
    })
}

fn fixture_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT)
        .add_file(HELPER, HELPER_TEXT)
        .add_file(UNUSED, UNUSED_TEXT);
    io
}

/// The URI `textDocument/definition` answers at `position`, if any.
fn definition_uri(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> Option<String> {
    definitions(snapshot, uri, position)
        .first()
        .map(|location| location.uri.as_str().to_string())
}

// ------------------------------------------------- 1. completeness honesty

/// The preload claims completeness, then a source file appears on disk. The
/// first explicit observation of that file — the closure load `didOpen`
/// performs for a path no load ever read — publishes it as an input and thereby
/// *proves* the enumerated target set was a prefix of the project's check
/// targets. The claim must be withdrawn; the old snapshot keeps the value it
/// was captured with.
#[test]
fn an_explicitly_observed_new_source_file_stops_the_completeness_claim() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    assert!(before.project_inputs_complete());
    assert_eq!(before.input_completeness().targets, PRELOAD_TARGETS.len());

    io.add_file(LATE, LATE_TEXT);
    let report = host.load_reachable(&[PathBuf::from(LATE)]);
    assert_eq!(report.files, 1, "the new file was read: {report:?}");
    assert!(
        report.failures.is_empty() && !report.truncated,
        "the observation itself succeeded: {report:?}"
    );

    let after = host.snapshot();
    assert!(
        after.file_input(Path::new(LATE)).is_some(),
        "the new file is a published input"
    );
    assert!(
        !host.project_inputs_complete(),
        "a source file the enumeration never saw withdraws the whole-project claim: {:#?}",
        host.input_completeness()
    );
    assert!(
        !after.project_inputs_complete(),
        "the snapshot captured after the observation must not claim completeness: {:#?}",
        after.input_completeness()
    );
    assert_eq!(
        after.input_completeness(),
        InputCompleteness::default(),
        "the withdrawn claim is withdrawn, not restated with numbers it cannot support"
    );
    assert!(
        before.project_inputs_complete(),
        "the snapshot captured before the observation keeps its own value"
    );
}

/// The other two withdrawers the policy documents, and the negative controls
/// beside them: a listing under the source-root plan that holds a source file
/// the enumeration never saw, and a transaction that withdraws an enumerated
/// target. An absence or a listing that touches no check target leaves the
/// claim standing.
#[test]
fn a_new_name_in_a_listing_and_a_withdrawn_target_withdraw_the_claim() {
    // (a) The same evidence as a published listing — the instrument the
    // enumeration itself used.
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    assert!(host.project_inputs_complete());
    io.add_file(LATE, LATE_TEXT);
    let mut listing = InputTransaction::new();
    listing.set_dir(
        ETS_ROOT,
        arkts_lsp::base_db::DirListing::new(
            vec![
                PathBuf::from(HELPER),
                PathBuf::from(LATE),
                PathBuf::from(PAGE),
            ],
            Vec::new(),
            Vec::new(),
        ),
    );
    host.apply(listing);
    assert!(
        !host.project_inputs_complete(),
        "a name the enumeration did not record withdraws the claim: {:#?}",
        host.input_completeness()
    );

    // (b) A target withdrawn: "every enumerated target is in the database" is
    // now false.
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    assert!(host.project_inputs_complete());
    let mut absent = InputTransaction::new();
    absent.set_absent_file(HELPER);
    host.apply(absent);
    assert!(host.inputs().file(Path::new(HELPER)).is_none());
    assert!(
        !host.project_inputs_complete(),
        "a withdrawn target withdraws the claim: {:#?}",
        host.input_completeness()
    );

    // (c) The negative controls: an absence for a path that is not a target,
    // and a listing no source root owns.
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let mut elsewhere = InputTransaction::new();
    elsewhere.set_absent_file(LATE);
    elsewhere.set_absent_dir("/elsewhere");
    elsewhere.set_dir(
        "/elsewhere",
        arkts_lsp::base_db::DirListing::new(
            vec![PathBuf::from("/elsewhere/other.ets")],
            Vec::new(),
            Vec::new(),
        ),
    );
    host.apply(elsewhere);
    assert!(
        host.project_inputs_complete(),
        "no check target was touched: {:#?}",
        host.input_completeness()
    );
}

/// The documented scope of the claim. Nothing *observed* the new file: no load
/// ran, no transaction was applied, no provider read happened, and the host
/// revision did not move. `complete` therefore still means "no observation has
/// contradicted the enumeration", and the file only enters the table through an
/// explicit step.
///
/// Closing the gap needs an observation of the *disk*, and a snapshot may not
/// make one — the host has no signal that anything changed (same revision, same
/// inputs), so a snapshot-time re-check could only be a hidden re-scan, and a
/// query-time re-read is exactly what the IO-free query layer forbids. The half
/// that is implementable here is the explicit-transaction one; the other half
/// is the watcher, which turns a client-reported disk change into exactly one
/// atomic `InputTransaction`
/// ([`AnalysisHost::apply_watched_changes`]).
///
/// [`AnalysisHost::apply_watched_changes`]:
///     arkts_lsp::analysis::host::AnalysisHost::apply_watched_changes
#[test]
fn an_unobserved_disk_change_keeps_the_claim_and_the_table() {
    let io = fixture_io();
    let host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    let reads_before = io.read_count();
    let revision_before = host.revision();

    io.add_file(LATE, LATE_TEXT);
    let after = host.snapshot();

    assert!(after.project_inputs_complete());
    assert_eq!(after.input_completeness(), before.input_completeness());
    assert!(
        after.inputs().file(Path::new(LATE)).is_none(),
        "an unobserved file is not in the table"
    );
    assert_eq!(host.revision(), revision_before, "nothing moved");
    assert_eq!(
        io.read_count(),
        reads_before,
        "no observation was made: no provider call"
    );
}

/// The negative controls for the completeness claim: observations that must
/// **not** withdraw it, because they publish inputs the enumeration already
/// covers (a save of an enumerated target) or files no source root owns (a
/// scratch file outside the project).
#[test]
fn only_a_target_the_enumeration_missed_withdraws_the_claim() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let scratch = "/elsewhere/scratch.ets";

    // A save republishes a file that is already an enumerated target.
    let page_uri = uri(PAGE);
    host.open(document_for(PAGE, PAGE_TEXT));
    host.change(
        &page_uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: format!("{PAGE_TEXT}const saved = 2;\n"),
        }],
    )
    .expect("edit");
    assert!(host.save(&page_uri));
    assert!(
        host.project_inputs_complete(),
        "saving an enumerated target leaves the table complete"
    );

    // A closure load of a path outside every source root.
    io.add_file(scratch, "export const scratch = 1;\n");
    host.load_reachable(&[PathBuf::from(scratch)]);
    assert!(host.inputs().file(Path::new(scratch)).is_some());
    assert!(
        host.project_inputs_complete(),
        "a file no source root owns is not a check target"
    );
}

/// A second enumeration does cover the new file and restores a true claim: the
/// gap is the missing invalidation between enumerations, not a blind loader.
#[test]
fn a_second_preload_covers_the_new_file_and_restores_the_claim() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    assert!(host.project_inputs_complete(), "the preload's claim");

    io.add_file(LATE, LATE_TEXT);
    host.preload_project();

    let after = host.snapshot();
    assert_eq!(
        after.text_for_path(Path::new(LATE)).as_deref(),
        Some(LATE_TEXT),
        "the new file is an input after the second enumeration"
    );
    assert_eq!(
        after.input_completeness(),
        InputCompleteness {
            targets: PRELOAD_TARGETS.len() + 1,
            loaded: PRELOAD_TARGETS.len() + 1,
            truncated: false,
            failures: 0,
            sdk_ambient_incomplete: false,
            dynamic_imports_incomplete: false,
            watcher_degraded: false,
        },
        "the second enumeration sees every source file"
    );
    assert!(after.project_inputs_complete());
}

/// A closure-only load never proves the whole project: on a host that never
/// preloaded, `load_reachable` publishes an input while the completeness claim
/// stays the empty default.
#[test]
fn a_bare_load_reachable_never_claims_the_whole_project() {
    let io = fixture_io();
    let mut host = host_with(project(), io.clone());
    assert_eq!(host.input_completeness(), InputCompleteness::default());

    let report = host.load_reachable(&[PathBuf::from(UNUSED)]);
    assert_eq!(report.files, 1, "the direct target is read: {report:?}");
    assert!(
        report.failures.is_empty() && !report.truncated,
        "{report:?}"
    );

    let after = host.snapshot();
    assert_eq!(
        after.input_completeness(),
        InputCompleteness::default(),
        "an empty enumeration proves nothing"
    );
    assert!(!after.project_inputs_complete());
}

// -------------------------------------------------- 2. absence revocation

/// The preload probed `./late` and published the candidate paths as absent
/// files. The file then appears on disk and the editor opens it — a real
/// observation that supersedes the older negative one. The host must read the
/// path once (an explicit loader step, so the read is counted) instead of
/// letting the stale absence answer for a file that is there.
#[test]
fn a_published_absence_is_revoked_when_the_path_is_opened_and_read() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    assert!(
        host.inputs().is_absent_file(Path::new(LATE)),
        "the missing import candidate is published as absent"
    );
    let before = host.snapshot();
    assert!(
        before.input_view().text(Path::new(LATE)).is_none(),
        "the frozen absence answers the text question"
    );

    io.add_file(LATE, LATE_TEXT);
    let reads_before = io.read_count();
    host.open_document(document_for(LATE, LATE_TEXT));
    let after = host.snapshot();

    assert!(
        io.read_count() > reads_before,
        "opening a path recorded absent asks the provider once instead of trusting the record \
         (reads={} before={reads_before} absent={} text={:?})",
        io.read_count(),
        host.inputs().is_absent_file(Path::new(LATE)),
        after.input_view().text(Path::new(LATE))
    );
    assert!(
        !host.inputs().is_absent_file(Path::new(LATE)),
        "the newer observation revokes the absence (text={:?})",
        after.input_view().text(Path::new(LATE))
    );
    assert_eq!(
        after.input_view().text(Path::new(LATE)).as_deref(),
        Some(LATE_TEXT),
        "a query now answers the text the load published"
    );
    assert!(
        ModuleGraph::new(&after).load(Path::new(LATE)).is_some(),
        "the file is in the graph the queries read"
    );
    assert_eq!(
        after.provider_reads(),
        0,
        "the query answers from the inputs the load published: the read is the loader's, counted once"
    );

    // The old snapshot keeps the older answer: an absence is not retroactively
    // rewritten.
    assert!(before.inputs().is_absent_file(Path::new(LATE)));
    assert!(before.input_view().text(Path::new(LATE)).is_none());
}

/// The definition ladder agrees with the input records in both directions. A
/// published absence answers "not there" for free: the import stays unresolved,
/// `textDocument/definition` falls back to the binding in the importing file,
/// and no provider read happens. Once an explicit load reads the file, the
/// absence is revoked and the same position resolves to the file.
#[test]
fn the_definition_ladder_agrees_with_a_published_absence_and_its_revocation() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let page_uri = uri(PAGE);
    assert!(
        host.inputs().is_absent_file(Path::new(LATE)),
        "the missing import candidate is published as absent"
    );
    host.open(document_for(PAGE, PAGE_TEXT));

    let absent = host.snapshot();
    assert_eq!(
        definition_uri(&absent, &page_uri, position_of(PAGE_TEXT, "late", 0)),
        Some(page_uri.clone()),
        "an unresolved import answers its own binding, not a guessed file"
    );
    assert_eq!(
        codes(&diagnostics_for_path(&absent, Path::new(PAGE))),
        vec![4002],
        "and the resolution stage reports the missing target"
    );
    assert_eq!(absent.provider_reads(), 0, "the frozen absence answered");

    io.add_file(LATE, LATE_TEXT);
    let report = host.load_reachable(&[PathBuf::from(PAGE)]);
    assert!(
        !report.truncated && report.failures.is_empty(),
        "{report:?}"
    );

    let after = host.snapshot();
    assert!(
        !after.inputs().is_absent_file(Path::new(LATE)),
        "the load's successful read revokes the absence"
    );
    assert_eq!(
        after.text_for_path(Path::new(LATE)).as_deref(),
        Some(LATE_TEXT)
    );
    assert_eq!(
        definition_uri(&after, &page_uri, position_of(PAGE_TEXT, "late", 0)),
        Some(uri(LATE)),
        "the importer now resolves the published file"
    );
    assert_eq!(
        codes(&diagnostics_for_path(&after, Path::new(PAGE))),
        Vec::<u32>::new(),
        "and the missing-target diagnostic is gone"
    );
    assert_eq!(after.provider_reads(), 0);
}

/// The "next transaction" half: a published listing is an observation of the
/// names inside the directory it lists. A name it holds **as a file**
/// contradicts an earlier absent-file record for that name, and the later
/// observation wins — exactly as a later `SetAbsentFile` would win over the
/// listing. Repeating the absence after the listing re-asserts it, so the rule
/// is order, not priority.
#[test]
fn a_published_listing_revokes_the_absences_it_contradicts() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(LATE, LATE_TEXT);

    let mut host = host_with(project(), io.clone());
    let absent = {
        let mut transaction = InputTransaction::new();
        transaction.set_absent_file(LATE);
        transaction.set_absent_dir(OH_MODULES);
        host.apply(transaction)
    };
    assert!(absent.recorded_absent(Path::new(LATE)));
    assert!(host.inputs().is_absent_file(Path::new(LATE)));

    // The later observation: the parent's listing now holds the name as a file,
    // and a package directory exists where the inputs had recorded an absent
    // directory.
    let mut transaction = InputTransaction::new();
    transaction.set_dir(
        ETS_ROOT,
        arkts_lsp::base_db::DirListing::new(
            vec![
                PathBuf::from(HELPER),
                PathBuf::from(LATE),
                PathBuf::from(PAGE),
            ],
            Vec::new(),
            Vec::new(),
        ),
    );
    transaction.set_dir(
        OH_MODULES,
        arkts_lsp::base_db::DirListing::new(
            Vec::new(),
            vec![PathBuf::from("/r1/policy/oh_modules/pkg")],
            Vec::new(),
        ),
    );
    let delta = host.apply(transaction);
    assert!(
        !host.inputs().is_absent_file(Path::new(LATE)),
        "the listing that holds the name as a file revokes the absent-file record \
         (absent_file={} absent_dir={} changed_dirs={:?})",
        host.inputs().is_absent_file(Path::new(LATE)),
        host.inputs().is_absent_dir(Path::new(OH_MODULES)),
        delta.changed_dirs
    );
    assert!(
        !host.inputs().is_absent_dir(Path::new(OH_MODULES)),
        "the listing of the directory itself revokes its absent-directory record"
    );
    assert!(
        delta.changed_dirs.contains(&PathBuf::from(ETS_ROOT)),
        "the transaction reports the listing it published: {delta:?}"
    );

    // The revoked absence is a real question again: one counted provider read
    // answers it, instead of a fabricated "absent".
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.input_view().text(Path::new(LATE)).as_deref(),
        Some(LATE_TEXT),
        "the name the listing holds is read, not answered absent"
    );
    assert_eq!(
        snapshot.provider_reads(),
        1,
        "the query reached the provider exactly once, and the counter says so"
    );

    // Order decides: re-asserting the absence after the listing restores it.
    let mut again = InputTransaction::new();
    again.set_absent_file(LATE);
    host.apply(again);
    assert!(
        host.inputs().is_absent_file(Path::new(LATE)),
        "a later absence is the newer observation and stands"
    );
    assert!(host.snapshot().input_view().text(Path::new(LATE)).is_none());
}

/// The boundary the policy deliberately keeps: a query never revokes. The
/// snapshot's view is layered (frozen inputs first), so a path the inputs
/// answer with a published absence is answered from those inputs — no read, no
/// provider call, and the answer is the one the inputs recorded.
#[test]
fn a_query_on_a_frozen_snapshot_never_revokes_an_absence() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(LATE, LATE_TEXT);
    let mut host = host_with(project(), io.clone());
    let mut transaction = InputTransaction::new();
    transaction.set_absent_file(LATE);
    host.apply(transaction);

    let snapshot = host.snapshot();
    let reads_before = io.read_count();
    assert!(snapshot.inputs().is_absent_file(Path::new(LATE)));
    assert!(snapshot.input_view().text(Path::new(LATE)).is_none());
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the frozen answer needs no read"
    );
    assert_eq!(
        io.read_count(),
        reads_before,
        "and no provider call happened"
    );
    assert!(
        snapshot.inputs().is_absent_file(Path::new(LATE)),
        "a read-only query cannot rewrite the input database"
    );
}

/// With no observation at all, a stale absent entry still shadows the disk for a
/// fresh snapshot: the file exists and the provider can read it, but the frozen
/// negative answer keeps the path absent, so the text question answers `None`
/// with zero provider reads. Only an explicit observation — a watcher event
/// ([`AnalysisHost::apply_watched_changes`]) or a load — revokes the record;
/// that is the positive half measured by
/// `r1_watcher_observation.rs` and is not a defect here.
///
/// [`AnalysisHost::apply_watched_changes`]:
///     arkts_lsp::analysis::host::AnalysisHost::apply_watched_changes
#[test]
fn a_published_absence_shadows_the_disk_for_a_later_snapshot() {
    let io = fixture_io();
    let host = preloaded_host(project(), io.clone());
    assert!(host.inputs().is_absent_file(Path::new(LATE)));

    io.add_file(LATE, LATE_TEXT);
    let after = host.snapshot();
    assert!(
        after.text_for_path(Path::new(LATE)).is_none(),
        "an unobserved file is shadowed by the frozen absence"
    );
    assert_eq!(after.provider_reads(), 0, "and no read was attempted");
    assert!(
        after.inputs().is_absent_file(Path::new(LATE)),
        "the absence stands until an observation revokes it"
    );
}

/// `didSave`/`didClose` cannot resurrect an absence. A save publishes *content*
/// (which revokes an older absence for the same path, exactly as a recreated
/// file's input does), and closing drops only the overlay: a closed file falls
/// back to its published input, never to a negative record. The honest negative
/// is beside it — a path that really is not on disk keeps the absence the load
/// published for it, before and after the overlay closes.
#[test]
fn save_and_close_never_resurrect_an_absence() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    assert!(host.inputs().is_absent_file(Path::new(LATE)));

    io.add_file(LATE, LATE_TEXT);
    let late_uri = uri(LATE);
    host.open_document(document_for(LATE, LATE_TEXT));
    let saved = format!("{LATE_TEXT}export const more = 2;\n");
    host.change(
        &late_uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: saved.clone(),
        }],
    )
    .expect("edit");
    assert!(host.save(&late_uri));
    let after_save = host.snapshot();
    assert!(!after_save.inputs().is_absent_file(Path::new(LATE)));
    assert_eq!(
        after_save.text_for_path(Path::new(LATE)).as_deref(),
        Some(saved.as_str()),
        "the saved buffer is the published input"
    );

    host.close(&late_uri);
    let after_close = host.snapshot();
    assert!(after_close.document(&late_uri).is_none());
    assert!(
        !after_close.inputs().is_absent_file(Path::new(LATE)),
        "closing never turns a published input into an absence"
    );
    assert_eq!(
        after_close.text_for_path(Path::new(LATE)).as_deref(),
        Some(saved.as_str()),
        "the post-close fallback is the saved input"
    );

    // A path that is not on disk: the load that `didOpen` performs answers
    // "not found" and publishes the absence; opening and closing change nothing
    // about it.
    const SCRATCH: &str = "/r1/policy/entry/src/main/ets/scratch.ets";
    let scratch_uri = uri(SCRATCH);
    host.open_document(document_for(SCRATCH, "export const scratch = 1;\n"));
    assert!(
        host.inputs().is_absent_file(Path::new(SCRATCH)),
        "the load re-published the absence for a path that is not there"
    );
    host.close(&scratch_uri);
    let closed = host.snapshot();
    assert!(closed.inputs().file(Path::new(SCRATCH)).is_none());
    assert!(closed.inputs().is_absent_file(Path::new(SCRATCH)));
    assert!(closed.text_for_path(Path::new(SCRATCH)).is_none());
}

/// A document lifecycle event on one file cannot clear a standing absence for
/// another: saving and closing the page leaves the preload's absent-file record
/// for the missing import target untouched and still free to answer.
#[test]
fn a_save_and_close_of_another_document_leave_a_standing_absence_alone() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let page_uri = uri(PAGE);
    assert!(host.inputs().is_absent_file(Path::new(LATE)));

    host.open(document_for(PAGE, PAGE_TEXT));
    assert!(host.save(&page_uri), "the page is open");
    assert!(
        host.inputs().is_absent_file(Path::new(LATE)),
        "a save of another file does not clear the absence"
    );
    host.close(&page_uri);

    let after = host.snapshot();
    assert!(after.inputs().is_absent_file(Path::new(LATE)));
    assert_eq!(after.provider_reads(), 0);
}

/// What closes the stale-listing gap is an **observation**, and the observation
/// is cheap.
///
/// * (a) the preload published the parent listing before `late.ets` existed, so
///   the listing omits the name and the import reports 4002; the `didOpen`
///   observation reads the file, publishes it, and the importer resolves —
///   without the listing being rewritten (it stays the preload's observation)
///   and without a query read (the file input is frozen). Without the store
///   consulting its own positive record, this half would stay 4002: the loader
///   would revoke the absence while the ladder still asked the listing.
/// * (b) with **no** observation at all, the same file stays invisible: the
///   frozen absence answers the text question, the ladder reports 4002, and the
///   provider is never asked. This is the shape a watcher event closes: feeding
///   `apply_watched_changes` for the path flips the expectation to (a)'s, which
///   is why the assertion below is labelled as the *unobserved* scope and not
///   as desired behaviour.
#[test]
fn a_stale_listing_is_closed_by_an_observation_and_open_without_one() {
    // (a) the observation.
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    assert_eq!(
        codes(&diagnostics_for_path(&host.snapshot(), Path::new(PAGE))),
        vec![4002],
        "the preload's listing predates the file, so the import starts unresolved"
    );
    io.add_file(LATE, LATE_TEXT);
    host.open_document(document_for(LATE, LATE_TEXT));
    let observed = host.snapshot();
    assert!(
        !observed.inputs().is_absent_file(Path::new(LATE)),
        "the observation revoked the absence"
    );
    assert!(
        observed.input_view().is_file(Path::new(LATE)),
        "and the published file answers its own existence question"
    );
    assert!(
        !observed
            .inputs()
            .dir(Path::new(ETS_ROOT))
            .expect("the preload published the source-root listing")
            .has_file("late.ets"),
        "the listing itself is still the observation the preload made"
    );
    assert_eq!(
        codes(&diagnostics_for_path(&observed, Path::new(PAGE))),
        Vec::<u32>::new(),
        "the import resolves from the published input: {:?}",
        diagnostics_for_path(&observed, Path::new(PAGE))
    );
    assert_eq!(
        observed.provider_reads(),
        0,
        "and the query revokes nothing and reads nothing"
    );

    // (b) no observation at all: the frozen answer, measured as it stands.
    let io = fixture_io();
    let host = preloaded_host(project(), io.clone());
    io.add_file(LATE, LATE_TEXT);
    let unobserved = host.snapshot();
    assert!(unobserved.inputs().is_absent_file(Path::new(LATE)));
    assert!(unobserved.text_for_path(Path::new(LATE)).is_none());
    assert_eq!(
        codes(&diagnostics_for_path(&unobserved, Path::new(PAGE))),
        vec![4002],
        "unobserved scope: nothing fed the file in, so the frozen answer stands"
    );
    assert_eq!(
        unobserved.provider_reads(),
        0,
        "a snapshot is not an observation"
    );
}

// ------------------------------------------------------- explicit reload

/// The reachable load re-runs atomically on an explicit reload. The stale
/// negative answer (4002 for the import whose target appeared) is replaced by
/// the new disk state in the new snapshot, while the old snapshot keeps the old
/// table, the old absence and the old diagnostic.
#[test]
fn an_explicit_reload_revokes_a_stale_absence_and_the_old_snapshot_keeps_it() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    assert_eq!(
        codes(&diagnostics_for_path(&before, Path::new(PAGE))),
        vec![4002],
        "the import that has no target is reported before the file appears"
    );
    assert!(
        before.input_revision(Path::new(LATE)).is_none(),
        "the file is not an input before it appears"
    );

    io.add_file(LATE, LATE_TEXT);
    let load = host
        .reload_project(project(), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    let after = host.snapshot();

    // The reload enumerated the new file as a target and read it.
    assert_eq!(load.targets.len(), PRELOAD_TARGETS.len() + 1);
    assert!(
        load.targets.contains(&PathBuf::from(LATE)),
        "the reload's enumeration includes the created file: {:?}",
        load.targets
    );
    assert!(!load.report.truncated);
    assert!(
        load.report.failures.is_empty(),
        "{:?}",
        load.report.failures
    );
    // Four target reads, plus four provider calls for the dependency
    // manifests: the module's `oh-package.json5`, its `module.json5` and the
    // project's `build-profile.json5`, and — since the project name model was
    // wired — the module's own `build-profile.json5`, the document
    // that carries its `targets[].name` and `buildOptionSet[].name` vocabulary.
    // The load reads them after the walk so
    // the workspace-package ladder can answer `@ohos/…` specifiers from frozen
    // inputs and the declared HSP graph can be resolved without a
    // query read, and so a name query never has to read a file.
    // This fixture publishes no manifest, so each call
    // is a not-found read — counted like any other provider call, published as
    // a removal, and never a failure.
    assert_eq!(
        load.report.provider_files, 14,
        "the reload read the four targets once each, plus the ten dependency/config probes \
         (the four manifests, the module lock, the module's FA legacy config.json, the \
         project-root declaration manifest and the AppScope/hvigor-config/code-linter \
         descriptors, -B,  and the configuration pass): {:?}",
        load.report
    );
    assert_eq!(after.input_completeness().targets, 4);
    assert!(after.project_inputs_complete());

    assert!(
        !after.inputs().is_absent_file(Path::new(LATE)),
        "the reload's successful read revokes the stale absence"
    );
    assert_eq!(
        after.input_view().text(Path::new(LATE)).as_deref(),
        Some(LATE_TEXT)
    );
    assert!(
        after.input_revision(Path::new(LATE)).is_some(),
        "the reload published the created file as an input"
    );
    assert_eq!(
        codes(&diagnostics_for_path(&after, Path::new(PAGE))),
        Vec::<u32>::new(),
        "the stale 4002 is gone from the new snapshot: {:?}",
        diagnostics_for_path(&after, Path::new(PAGE))
    );

    // The old snapshot is immutable: old table, old absence, old claim, old
    // diagnostic.
    assert!(before.inputs().is_absent_file(Path::new(LATE)));
    assert!(before.inputs().file(Path::new(LATE)).is_none());
    assert!(before.input_view().text(Path::new(LATE)).is_none());
    assert!(before.project_inputs_complete());
    assert_eq!(
        codes(&diagnostics_for_path(&before, Path::new(PAGE))),
        vec![4002],
        "the captured snapshot keeps the answer it was captured with"
    );
}

/// The "next load" boundary: a package directory that appears after the preload
/// is observed by the next closure load's package scan. The fresh listing
/// revokes the absent-directory record, the entry becomes an input, and the
/// 4001 the stale record produced disappears — with the reads counted.
#[test]
fn an_explicit_load_revokes_a_stale_absent_directory_and_clears_4001() {
    let io = fixture_io();
    io.set_text(
        PAGE,
        "import { packed } from 'pkg';\nimport { helper } from './helper';\nconst total = helper;\nconst other = packed;\n",
    );
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    assert!(
        before.inputs().is_absent_dir(Path::new(OH_MODULES)),
        "the missing package root is a published negative probe"
    );
    assert_eq!(
        codes(&diagnostics_for_path(&before, Path::new(PAGE))),
        vec![4001],
        "the uninstalled package is reported"
    );
    assert_eq!(
        before.provider_reads(),
        0,
        "the frozen absence answers without a read"
    );

    io.add_dir(OH_MODULES);
    io.add_file(PKG_ENTRY, PKG_TEXT);
    let reads_before = io.read_count();
    let report = host.load_reachable(&[PathBuf::from(PAGE)]);
    assert!(
        io.read_count() > reads_before,
        "the load listed the package root again: {report:?}"
    );

    let after = host.snapshot();
    assert!(!after.inputs().is_absent_dir(Path::new(OH_MODULES)));
    assert!(
        after.inputs().file(Path::new(PKG_ENTRY)).is_some(),
        "the package entry joined the closure"
    );
    assert_eq!(
        codes(&diagnostics_for_path(&after, Path::new(PAGE))),
        Vec::<u32>::new(),
        "the installed package resolves: {:?}",
        diagnostics_for_path(&after, Path::new(PAGE))
    );
    assert_eq!(after.provider_reads(), 0, "and the query reads nothing");
}

/// A file deleted and recreated between two explicit loads: the absence is
/// re-asserted by the deletion and revoked by the recreation, and the input
/// revision keeps counting so no cache reuses a revision across the gap.
#[test]
fn a_deleted_then_recreated_file_is_revoked_by_the_next_load() {
    let io = fixture_io();
    io.add_file(LATE, LATE_TEXT);
    let mut host = preloaded_host(project(), io.clone());
    let first_revision = host
        .snapshot()
        .input_revision(Path::new(LATE))
        .expect("the preload read the file");

    assert!(io.remove(LATE));
    host.load_reachable(&[PathBuf::from(LATE)]);
    assert!(host.inputs().is_absent_file(Path::new(LATE)));
    assert!(host.inputs().file(Path::new(LATE)).is_none());

    const SECOND_TEXT: &str = "export const late = 2;\n";
    io.add_file(LATE, SECOND_TEXT);
    host.load_reachable(&[PathBuf::from(LATE)]);
    let after = host.snapshot();
    assert!(!after.inputs().is_absent_file(Path::new(LATE)));
    assert_eq!(
        after.text_for_path(Path::new(LATE)).as_deref(),
        Some(SECOND_TEXT)
    );
    assert!(
        after.input_revision(Path::new(LATE)).expect("revision") > first_revision,
        "the revision counter kept counting across removal and reappearance"
    );
}

// ------------------------------------------------------------- boundaries

/// A source file that appears but cannot be read: a failed read is reported as
/// a failure, never as text and never as a fresh absence, and a target the load
/// could not read keeps the claim from being made.
#[test]
fn an_unreadable_target_is_reported_and_never_claims_completeness() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    assert!(host.project_inputs_complete());

    io.fail(LATE, "permission denied");
    io.add_file(LATE, LATE_TEXT);
    io.fail(LATE, "permission denied");
    let load = host
        .reload_project(project(), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");

    assert_eq!(load.targets.len(), 4, "{:?}", load.targets);
    assert_eq!(
        load.report.failures.len(),
        1,
        "the unreadable target is a reported failure: {:?}",
        load.report.failures
    );
    assert_eq!(load.report.failures[0].0, PathBuf::from(LATE));
    assert!(!load.report.truncated, "a failure is not a truncation");
    assert_eq!(
        host.input_completeness().failures,
        1,
        "the failure reaches the completeness signal"
    );
    assert!(
        !host.project_inputs_complete(),
        "one unreadable target is not a complete table"
    );
    let snapshot = host.snapshot();
    assert!(
        snapshot.input_view().text(Path::new(LATE)).is_none(),
        "a failed read publishes no text"
    );
}

/// A reload the budget cut short does not claim completeness, and the claim it
/// leaves is the truncated one (never the earlier complete value).
#[test]
fn a_truncated_reload_never_restores_a_complete_claim() {
    let io = fixture_io();
    let host = preloaded_host(project(), io.clone());
    assert!(host.project_inputs_complete());

    io.add_file(LATE, LATE_TEXT);
    let mut host = host.with_load_budget(LoadBudget {
        max_files: 1,
        max_dirs: 1024,
        max_rounds: 4,
        ..LoadBudget::default()
    });
    let load = host
        .reload_project(project(), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    assert!(load.report.truncated);
    assert!(host.input_completeness().truncated);
    assert!(!host.project_inputs_complete());
}

/// The open-document diagnostic entry point agrees with the closed one about a
/// file whose absence was revoked: both report the import as resolved.
#[test]
fn an_open_importer_agrees_with_the_closed_one_after_the_revocation() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    io.add_file(LATE, LATE_TEXT);
    host.open_document(document_for(LATE, LATE_TEXT));
    let load = host
        .reload_project(project(), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    assert!(
        load.report.failures.is_empty(),
        "{:?}",
        load.report.failures
    );

    let page_uri = uri(PAGE);
    host.open_document(document_for(PAGE, PAGE_TEXT));
    let snapshot = host.snapshot();
    assert!(snapshot.document(&page_uri).is_some());
    assert_eq!(
        codes(&internal_diagnostics(&snapshot, &page_uri)),
        Vec::<u32>::new(),
        "the open importer reports no unresolved import: {:?}",
        internal_diagnostics(&snapshot, &page_uri)
    );
    assert_eq!(
        codes(&diagnostics_for_path(&snapshot, Path::new(PAGE))),
        Vec::<u32>::new()
    );
}

/// The read the policy adds is the loader's, not the query's: a preloaded
/// snapshot keeps answering every query with zero provider reads, and the
/// explicit steps that observed the disk are the ones the load report counts.
#[test]
fn provider_reads_are_counted_where_they_happen() {
    let io = fixture_io();
    let mut host = host_with(project(), io.clone());
    assert!(!host.project_inputs_complete());

    let load = host.preload_project();
    assert_eq!(
        load.report.provider_reads(),
        load.report.provider_files + load.report.provider_dir_pages,
        "the load report counts the reads that reached the provider"
    );
    assert!(load.report.provider_files >= PRELOAD_TARGETS.len());

    let reads_before = io.read_count();
    let page_uri = uri(PAGE);
    host.open(document_for(PAGE, PAGE_TEXT));
    let snapshot = host.snapshot();
    assert!(snapshot.document(&page_uri).is_some());
    assert_eq!(
        io.read_count(),
        reads_before,
        "opening an enumerated target reads nothing new"
    );
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the frozen snapshot answers from inputs"
    );
    let _ = LoaderIo::read_text(&*io, Path::new(HELPER)).expect("the fixture file exists");
}
// ------------------------------- 3. a published file vs a stale listing

/// `R1-PUBLISHED-FILE-VS-LISTING`: an importer naming a file the database holds
/// must resolve to it, even though the *listing* the store published for the
/// parent directory was read before the file existed.
///
/// The fixture keeps absences out of the picture entirely: nothing imports
/// `late.ets` at preload time, so no absent record is ever recorded for it — the
/// file is published by an explicit closure load (the `didOpen` step), and only
/// afterwards does another file start importing it.
#[test]
fn a_published_file_is_visible_to_an_importer_that_names_it() {
    const OTHER: &str = "/r1/policy/entry/src/main/ets/other.ets";
    const PLAIN: &str = "export const v = 1;\n";
    const IMPORTING: &str = "import { late } from './late';\nexport const v = late;\n";

    let io = fixture_io();
    io.add_file(OTHER, PLAIN);
    let mut host = preloaded_host(project(), io.clone());
    assert!(host.project_inputs_complete());

    io.add_file(LATE, LATE_TEXT);
    let report = host.load_reachable(&[PathBuf::from(LATE)]);
    assert_eq!(report.files, 1, "the file is published: {report:?}");
    assert_eq!(report.provider_files, 1, "one counted read on the load");

    // The importer starts naming it (an explicit transaction, no absence
    // anywhere in this fixture).
    let mut importing = InputTransaction::new();
    importing.set_file(OTHER, Arc::from(IMPORTING), None, Some(LanguageKind::ArkTs));
    host.apply(importing);

    let snapshot = host.snapshot();
    assert!(
        snapshot.inputs().is_published_file(Path::new(LATE)),
        "the file is a database input"
    );
    assert!(
        !snapshot.inputs().is_absent_file(Path::new(LATE)),
        "no absence was ever recorded for it"
    );
    assert!(
        !snapshot
            .inputs()
            .dir(Path::new(ETS_ROOT))
            .expect("the preload published the source-root listing")
            .has_file("late.ets"),
        "the listing is still the observation the preload made"
    );
    assert!(
        snapshot.input_view().is_file(Path::new(LATE)),
        "but the existence question is answered by the store's own positive record"
    );

    let graph = ModuleGraph::new(&snapshot);
    let other = graph
        .load(Path::new(OTHER))
        .expect("the importer is an input");
    assert_eq!(
        graph.resolve_specifier(
            &other,
            "./late",
            arkts_lsp::text::TextRange::empty(0u32.into())
        ),
        Some(PathBuf::from(LATE)),
        "the importer resolves the file the database holds"
    );
    assert_eq!(
        graph.seam_reads(),
        0,
        "and it resolves from frozen inputs: the load paid for the read"
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(
        codes(&diagnostics_for_path(&snapshot, Path::new(OTHER))),
        Vec::<u32>::new(),
        "no stale 4002 for a file that is in the database: {:?}",
        diagnostics_for_path(&snapshot, Path::new(OTHER))
    );
}

/// The rule is order-insensitive, which is the point of answering from the
/// store's records rather than from a rewritten listing: a listing that omits
/// the name *after* the file was published (a directory read that raced the
/// file's creation) does not take the file away again, and the opposite order
/// behaves the same. Measured in both directions.
#[test]
fn a_file_record_outranks_the_listing_whichever_order_they_arrive() {
    let listing_without_late = arkts_lsp::base_db::DirListing::new(
        vec![PathBuf::from(HELPER), PathBuf::from(PAGE)],
        Vec::new(),
        Vec::new(),
    );

    // (a) file first, listing second.
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    io.add_file(LATE, LATE_TEXT);
    host.load_reachable(&[PathBuf::from(LATE)]);
    let mut later_listing = InputTransaction::new();
    later_listing.set_dir(ETS_ROOT, listing_without_late.clone());
    host.apply(later_listing);
    assert!(
        host.snapshot().input_view().is_file(Path::new(LATE)),
        "a later listing that omits the name does not withdraw the file input"
    );

    // (b) listing first, file second.
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let mut earlier_listing = InputTransaction::new();
    earlier_listing.set_dir(ETS_ROOT, listing_without_late);
    host.apply(earlier_listing);
    io.add_file(LATE, LATE_TEXT);
    host.load_reachable(&[PathBuf::from(LATE)]);
    let snapshot = host.snapshot();
    assert!(
        snapshot.input_view().is_file(Path::new(LATE)),
        "and a file published after the listing is visible too"
    );
    let graph = ModuleGraph::new(&snapshot);
    assert_eq!(
        graph.resolve_specifier(
            &graph
                .load(Path::new(PAGE))
                .expect("the preload published the page"),
            "./late",
            arkts_lsp::text::TextRange::empty(0u32.into())
        ),
        Some(PathBuf::from(LATE))
    );
}

/// The negative controls for the rule above, so it cannot be read as "any
/// resolution attempt may invent a file":
///
/// * a path no load published and no listing holds is still not a file, and the
///   query that asks costs no provider read (the listing answers);
/// * a published file that a later probe withdraws is not resurrected: the
///   positive record is gone, the ladder answers "not found" again, and the
///   importer reports its missing target.
#[test]
fn the_file_record_invents_nothing_and_a_withdrawn_input_stays_withdrawn() {
    const OTHER: &str = "/r1/policy/entry/src/main/ets/other.ets";
    const IMPORTING: &str = "import { late } from './late';\nexport const v = late;\n";
    const GHOST: &str = "/r1/policy/entry/src/main/ets/ghost.ets";

    let io = fixture_io();
    io.add_file(OTHER, IMPORTING);
    let mut host = preloaded_host(project(), io.clone());
    host.load_reachable(&[PathBuf::from(OTHER)]);

    // Nothing published `ghost.ets` and the listing does not hold it.
    let snapshot = host.snapshot();
    assert!(!snapshot.input_view().is_file(Path::new(GHOST)));
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the published listing answered: no read"
    );

    // A file that is published and then withdrawn by a probe that found nothing.
    io.add_file(LATE, LATE_TEXT);
    host.load_reachable(&[PathBuf::from(LATE)]);
    assert!(host.snapshot().input_view().is_file(Path::new(LATE)));
    let mut withdrawn = InputTransaction::new();
    withdrawn.set_absent_file(LATE);
    host.apply(withdrawn);
    let after = host.snapshot();
    assert!(after.inputs().file(Path::new(LATE)).is_none());
    assert!(
        !after.input_view().is_file(Path::new(LATE)),
        "the positive record is gone with the input"
    );
    assert_eq!(
        codes(&diagnostics_for_path(&after, Path::new(OTHER))),
        vec![4002],
        "and the importer reports the missing target again: {:?}",
        diagnostics_for_path(&after, Path::new(OTHER))
    );
}

/// A name no store entry and no listing holds is not guessed from disk: an
/// import introduced by an edit still resolves to nothing with zero provider
/// reads while the file sits on disk unpublished.
#[test]
fn a_pure_listing_negative_is_not_guessed_from_disk() {
    const PLAIN: &str = "export const v = 1;\n";
    const IMPORTING: &str = "import { late } from './late';\nexport const v = late;\n";

    let io = fixture_io();
    io.set_text(PAGE, PLAIN);
    let mut host = preloaded_host(project(), io.clone());
    // The preload's listing was read before `late.ets` existed, and the page
    // imported nothing then, so the path has neither a positive nor a negative
    // record.
    io.add_file(LATE, LATE_TEXT);

    let page_uri = uri(PAGE);
    host.open(document_for(PAGE, PLAIN));
    host.change(
        &page_uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: IMPORTING.to_string(),
        }],
    )
    .expect("edit");

    let snapshot = host.snapshot();
    assert!(!snapshot.inputs().is_published_file(Path::new(LATE)));
    assert!(!snapshot.inputs().is_absent_file(Path::new(LATE)));
    assert!(
        !snapshot
            .inputs()
            .dir(Path::new(ETS_ROOT))
            .expect("the preload published the source-root listing")
            .has_file("late.ets"),
        "the listing that omitted the name still stands"
    );
    assert_eq!(
        definition_uri(&snapshot, &page_uri, position_of(IMPORTING, "late", 0)),
        Some(page_uri.clone()),
        "with no observation of the file, the negative answer stands"
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

/// The same record answers the `is_file` question the package entry ladder
/// asks, not only the relative-import ladder: an entry file the store holds is
/// found without a listing that names it.
#[test]
fn a_published_package_entry_is_a_file_for_the_entry_ladder() {
    use arkts_lsp::resolution::imports::package_entry_in;

    let pkg_dir = PathBuf::from("/r1/policy/oh_modules/pkg");
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let mut published = InputTransaction::new();
    published.set_file(
        PKG_ENTRY,
        Arc::from(PKG_TEXT),
        None,
        Some(LanguageKind::ArkTs),
    );
    // The package directory listing is published *without* the entry name.
    published.set_dir(&pkg_dir, arkts_lsp::base_db::DirListing::default());
    host.apply(published);

    let snapshot = host.snapshot();
    assert!(
        !snapshot
            .inputs()
            .dir(&pkg_dir)
            .expect("the listing is published")
            .has_file("index.ets"),
        "the listing omits the entry"
    );
    assert_eq!(
        package_entry_in(&snapshot.input_view(), &pkg_dir),
        Some(PathBuf::from(PKG_ENTRY)),
        "the entry ladder finds the file the store holds"
    );
    assert_eq!(snapshot.provider_reads(), 0, "without a provider read");
}

/// The store's directory priority, recorded as it stands: a directory the store
/// proved is not a directory, followed in the same transaction by a file input
/// *under* it, leaves the file published but unreachable. The file input is in
/// the database, the absent-directory record stands, and the ladder answers
/// `Missing` for the whole subtree with no provider read.
///
/// The mechanism is `Probe::is_file`'s `DirAnswer::Missing` arm: a published
/// file beats a stale **listing**, but a store-proven missing parent still
/// answers "no file can be below this". That priority is a deliberate decision
/// (`R1-PROBE-INPUT-TRUTH`): an absent directory answers `Missing` for itself
/// and its subtree, and a published file does not withdraw it. Changing it means
/// revisiting that decision, not patching this arm. The shape needs a truncated
/// or unlistable walk (which publishes absent directories) followed by a
/// targeted load that publishes a file below one, which is why it is recorded
/// rather than fixed in passing.
#[test]
fn a_published_file_below_a_store_proven_missing_directory_is_not_reachable() {
    const PLAIN: &str = "export const v = 1;\n";
    const IMPORTING: &str = "import { late } from './late';\nexport const v = late;\n";

    let io = fixture_io();
    io.set_text(PAGE, PLAIN);
    let mut host = preloaded_host(project(), io.clone());
    let ets_root = PathBuf::from(ETS_ROOT);

    let mut contradiction = InputTransaction::new();
    contradiction.set_absent_dir(ETS_ROOT);
    contradiction.set_file(LATE, Arc::from(LATE_TEXT), None, Some(LanguageKind::ArkTs));
    host.apply(contradiction);

    let page_uri = uri(PAGE);
    host.open(document_for(PAGE, PLAIN));
    host.change(
        &page_uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: IMPORTING.to_string(),
        }],
    )
    .expect("edit");

    let snapshot = host.snapshot();
    assert!(
        snapshot.inputs().is_published_file(Path::new(LATE)),
        "the file input is in the database: this is the contradiction the test records"
    );
    assert!(snapshot.inputs().is_absent_dir(&ets_root));
    assert!(
        matches!(
            snapshot.inputs().dir_answer(&ets_root),
            Some(DirAnswer::Missing)
        ),
        "the absent directory answers Missing for its subtree"
    );
    assert_eq!(
        definition_uri(&snapshot, &page_uri, position_of(IMPORTING, "late", 0)),
        Some(page_uri.clone()),
        "the published file below a store-proven missing directory stays unreachable"
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

// ------------------------------ declared language as an input (additive)

/// R1-LOADER-LANGUAGE-MODE, input-policy half: the language a client declares
/// is an **input**. It enters through the transaction vocabulary, it is a
/// change the delta reports — even for a path with no published input, because
/// it decides what a later publication of that path stores — it moves exactly
/// the path it names, and no later publication reverts it.
#[test]
fn a_declared_language_is_an_input_that_moves_exactly_its_path() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io);
    let helper = Path::new(HELPER);
    let page = Path::new(PAGE);

    let before = host.snapshot();
    let helper_revision = before.input_revision(helper).expect("helper is published");
    let page_revision = before.input_revision(page).expect("page is published");
    let page_config = before.parse_config_for_path(page).expect("page config");
    let page_mode = page_config.language_mode;
    assert_eq!(page_mode, LanguageMode::ArkTs, "the extension derivation");

    // A declaration names exactly one path; every other path keeps answering
    // what it answered before.
    let mut declared = InputTransaction::new();
    declared.declare_language(HELPER, Some(LanguageKind::TypeScript));
    let delta = host.apply(declared);
    assert!(
        delta.changed_declaration(helper),
        "the declaration is a reported step: {delta:?}"
    );
    assert!(
        !delta.is_empty() && delta.revision == host.inputs().revision(),
        "the store revision moves with it: {delta:?}"
    );
    assert_eq!(
        host.declared_language(helper),
        Some(LanguageKind::TypeScript)
    );

    let after = host.snapshot();
    assert_eq!(
        after
            .parse_config_for_path(helper)
            .expect("helper config")
            .language_mode,
        LanguageMode::TypeScript,
        "the declared path is read as declared"
    );
    assert!(
        after.input_revision(helper).expect("helper revision") > helper_revision,
        "a declaration is part of the input's identity: its revision moves"
    );
    assert_eq!(
        after.input_revision(page),
        Some(page_revision),
        "an undeclared path's revision does not move"
    );
    assert_eq!(
        after.parse_config_for_path(page).expect("page config"),
        page_config,
        "nor does its config"
    );

    // A reload re-reads the file from disk and re-applies the declaration.
    host.reload_project(project(), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    assert_eq!(
        host.snapshot()
            .parse_config_for_path(helper)
            .expect("helper config")
            .language_mode,
        LanguageMode::TypeScript,
        "a republished input carries the declaration"
    );

    // Withdrawing it restores the extension derivation — and is a change too.
    let mut withdrawn = InputTransaction::new();
    withdrawn.declare_language(HELPER, None);
    let delta = host.apply(withdrawn);
    assert!(delta.changed_declaration(helper), "{delta:?}");
    assert_eq!(host.declared_language(helper), None);
    assert_eq!(
        host.snapshot()
            .parse_config_for_path(helper)
            .expect("helper config")
            .language_mode,
        LanguageMode::ArkTs
    );
}

/// A declaration is not an observation of the filesystem: it publishes no file,
/// listing or absence, so it can neither support nor withdraw the completeness
/// claim — and it is store state even for a path the store holds no input for.
#[test]
fn a_declaration_never_withdraws_the_completeness_claim() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io);
    assert!(host.project_inputs_complete(), "the preload's claim");
    let claim = host.input_completeness();

    let mut declared = InputTransaction::new();
    declared.declare_language(HELPER, Some(LanguageKind::TypeScript));
    // `LATE` is the path the preload recorded as an absent file: a declaration
    // for it is still store state.
    declared.declare_language(LATE, Some(LanguageKind::JavaScript));
    let delta = host.apply(declared);

    assert!(delta.changed_declaration(Path::new(LATE)));
    assert!(
        delta.changed_files.is_empty(),
        "a declaration publishes no file: {delta:?}"
    );
    assert_eq!(
        host.declared_language(Path::new(LATE)),
        Some(LanguageKind::JavaScript),
        "a declaration does not need a published input to exist"
    );
    assert_eq!(
        host.input_completeness(),
        claim,
        "a declaration is not filesystem evidence"
    );
    assert!(host.project_inputs_complete());
}

/// The overlay is an input of its own, and a published file is not the same
/// observation ([`InputView::holds_document`]):
///
/// * two **open** documents resolve a relative import between them even though
///   no load ever listed their folder, and the provider records **zero** calls —
///   the read an editor would otherwise perform for a session that has not
///   preloaded;
/// * a file that is only **published** (no open document, no listing) does not
///   connect the specifier: the load established it through a listing walk, and
///   a directory no layer answered for is not something a published file can
///   route a specifier through;
/// * the same published file **below a listed directory** does connect it, which
///   is the rule the second case is the other half of.
fn graph_target(snapshot: &AnalysisSnapshot, from: &str, specifier: &str) -> Option<PathBuf> {
    let graph = ModuleGraph::new(snapshot);
    let module = graph.load(Path::new(from))?;
    graph.resolve_specifier(
        &module,
        specifier,
        arkts_lsp::text::TextRange::empty(0u32.into()),
    )
}

#[test]
fn the_open_overlay_connects_a_specifier_where_a_published_file_alone_does_not() {
    const IMPORTER: &str = "import { b } from './b';\nexport const a = b;\n";
    const DECLARATION: &str = "export const b = 1;\n";
    let importer = format!("{ETS_ROOT}/a.ets");
    let declaration = format!("{ETS_ROOT}/b.ets");

    // (a) Both open. Nothing is published and the provider holds nothing at
    // all, so the folder cannot be listed either.
    let io = Arc::new(MemLoaderIo::new());
    let mut host = host_with(project(), io.clone());
    host.open(document_for(&importer, IMPORTER));
    host.open(document_for(&declaration, DECLARATION));
    let snapshot = host.snapshot();
    assert_eq!(
        graph_target(&snapshot, &importer, "./b"),
        Some(PathBuf::from(&declaration)),
        "the overlay connects two open documents with no listing"
    );
    assert_eq!(
        io.read_count(),
        0,
        "and the provider recorded zero calls: the answer is the overlay's"
    );

    // (b) Only the target published: `a` is open, `b` is a published input in a
    // folder no layer has answered for.
    let io = Arc::new(MemLoaderIo::new());
    let mut host = host_with(project(), io.clone());
    let mut published = InputTransaction::new();
    published.set_file(
        Path::new(&declaration),
        Arc::from(DECLARATION),
        None,
        Some(LanguageKind::ArkTs),
    );
    host.apply(published);
    host.open(document_for(&importer, IMPORTER));
    let snapshot = host.snapshot();
    assert!(
        snapshot.inputs().is_published_file(Path::new(&declaration)),
        "the declaration is a published input: this is the observation under test"
    );
    assert_eq!(
        graph_target(&snapshot, &importer, "./b"),
        None,
        "a published file alone must not connect the specifier past an unknown directory"
    );
    assert_eq!(
        io.read_count(),
        0,
        "the refusal reads nothing: the query has no provider to read with"
    );

    // (c) The same pair, but the folder is **listed** before the load: the
    // published file is reachable through the listing the store read.
    let io = fixture_io();
    io.add_file(&importer, IMPORTER)
        .add_file(&declaration, DECLARATION);
    let host = preloaded_host(project(), io.clone());
    let snapshot = host.snapshot();
    let reads = io.read_count();
    assert_eq!(
        graph_target(&snapshot, &importer, "./b"),
        Some(PathBuf::from(&declaration)),
        "a published file below a listed directory connects the specifier"
    );
    assert_eq!(
        io.read_count(),
        reads,
        "the preload's inputs answered the query with no further read"
    );
}
