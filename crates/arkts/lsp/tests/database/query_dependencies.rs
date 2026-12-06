//! Input dependencies and cooperative cancellation.
//!
//! Two properties of one snapshot's read set, pinned hermetically over an
//! in-memory provider:
//!
//! * **A finished answer outlives an unrelated edit.** The global revision moves
//!   for any input change; whether that invalidates an answer is a question
//!   about the inputs the answer *read* (`crates/arkts/lsp/src/analysis/dependencies.rs`).
//!   An edit to a file outside the read set leaves the answer fresh; an edit to
//!   a file inside it refuses it.
//! * **A cancellation stops a running sweep at a file boundary.** A stamped
//!   [`AnalysisSnapshot`] reads its token before every file it loads, so a
//!   `$/cancelRequest` that arrives mid-sweep ends the sweep at the next file
//!   rather than at the end — and the partial result it produced is never
//!   presented (the pooled executor answers `RequestCanceled` from the same
//!   token; `server::dispatch`'s tests pin that half).
//!
//! Fixtures are hermetic temporary state in memory: no user directory, no
//! network, no DevEco installation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::DependencyVerdict;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{InputTransaction, MemLoaderIo, SourceRootConfig};
use arkts_lsp::cancel::CancelToken;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::snapshot::host_with;

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/qd/project";
const ETS: &str = "/qd/project/entry/src/main/ets";
const MAIN: &str = "/qd/project/entry/src/main/ets/main.ets";
const LIB: &str = "/qd/project/entry/src/main/ets/lib.ets";
const CYCLE_A: &str = "/qd/project/entry/src/main/ets/cycle_a.ets";
const CYCLE_B: &str = "/qd/project/entry/src/main/ets/cycle_b.ets";
const OTHER: &str = "/qd/project/entry/src/main/ets/other.ets";

const MAIN_TEXT: &str = "\
import { helper } from './lib';
export function main(): number {
  return helper;
}
";
const LIB_TEXT: &str = "export const helper = 1;\n";
const CYCLE_A_TEXT: &str = "\
export { b } from './cycle_b';
export const a = 1;
";
const CYCLE_B_TEXT: &str = "\
export { a } from './cycle_a';
export const b = 2;
";
/// The unrelated file's text carries an astral character: an edit that moves
/// nothing but that file must not be treated as a whole-workspace change by any
/// UTF-16-sensitive comparison (a surrogate pair is two UTF-16 units, one
/// `char`).
const OTHER_TEXT: &str = "export const other = '😀';\n";
const OTHER_TEXT_EDITED: &str = "export const other = '😀😀';\n";
/// The edited text of `lib.ets`, astral character included.
const LIB_TEXT_EDITED: &str = "export const helper = 1;\nexport const extra = '😀';\n";

/// Every path this fixture publishes, in the order the sweep tests read them.
const PUBLISHED: [&str; 5] = [MAIN, LIB, CYCLE_A, CYCLE_B, OTHER];

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "request-dependencies".to_string(),
    })
}

/// A host whose provider holds every fixture file and whose closure loads have
/// published all of them as frozen inputs, so a query over the snapshot it
/// produces performs **no** provider read.
fn loaded_host() -> (Arc<MemLoaderIo>, arkts_lsp::analysis::AnalysisHost) {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT)
        .add_file(LIB, LIB_TEXT)
        .add_file(CYCLE_A, CYCLE_A_TEXT)
        .add_file(CYCLE_B, CYCLE_B_TEXT)
        .add_file(OTHER, OTHER_TEXT);
    let mut host = host_with(project(), Arc::clone(&io));
    let report = host.load_reachable(&[
        PathBuf::from(MAIN),
        PathBuf::from(CYCLE_A),
        PathBuf::from(OTHER),
    ]);
    assert!(
        report.failures.is_empty(),
        "the fixture loads without a failure: {:?}",
        report.failures
    );
    (io, host)
}

/// Read every path through the query parse entry, the way a capability's compute
/// does, and return how many the snapshot could answer. This is what records the
/// read set the freshness question is asked about.
fn read(snapshot: &AnalysisSnapshot, paths: &[&str]) -> usize {
    let mut answered = 0;
    for path in paths {
        let Some(file_id) = snapshot.file_id_for_path(Path::new(path)) else {
            continue;
        };
        if snapshot.parse_id(file_id).is_some() {
            answered += 1;
        }
    }
    answered
}

/// The verdict as a comparable value, so an assertion can name the reason.
fn verdict(snapshot: &AnalysisSnapshot) -> DependencyVerdict {
    snapshot.dependencies_are_fresh()
}

/// An overlay document for `path` at `text`, version 1.
fn document(path: &str, text: &str) -> Document {
    Document::from_path(path_to_uri(Path::new(path)), Path::new(path), 1, text)
}

/// Publish `text` for `path` the way a watcher batch or a save does.
fn publish(host: &mut arkts_lsp::analysis::AnalysisHost, path: &str, text: &str) {
    let mut transaction = InputTransaction::new();
    transaction.set_file(path, Arc::from(text), None, Some(LanguageKind::ArkTs));
    host.apply(transaction);
}

// -------------------------------------------------- dependencies: success

/// The whole point of the issue: a query that read `main.ets` and `lib.ets`
/// stays valid when an unrelated file is edited, while the **global** revision
/// does move — so this is the refinement, not a case where nothing happened.
///
/// The same test pins the other half of the success path: answering and
/// validating the read set performs no provider IO, because the load published
/// every input the query needs.
#[test]
fn an_unrelated_edit_does_not_stale_a_finished_answer() {
    let (io, mut host) = loaded_host();
    let snapshot = host.snapshot();
    io.clear_log();

    assert_eq!(
        read(&snapshot, &[MAIN, LIB]),
        2,
        "both inputs are published"
    );
    assert!(
        io.log().is_empty(),
        "a query over published inputs reads nothing: {:?}",
        io.log()
    );
    assert_eq!(
        snapshot.recorded_dependency_paths(),
        vec![PathBuf::from(LIB), PathBuf::from(MAIN)],
        "the read set is exactly the two files the query asked for, in path order"
    );

    // An unrelated file changes on disk: the global revision moves, which is
    // the only test that existed before.
    publish(&mut host, OTHER, OTHER_TEXT_EDITED);
    assert_ne!(
        host.revision(),
        snapshot.revision,
        "the edit really moved the global revision"
    );

    assert_eq!(
        verdict(&snapshot),
        DependencyVerdict::Fresh,
        "an edit outside the read set leaves the finished answer valid"
    );
    assert!(
        io.log().is_empty(),
        "validating a read set performs no provider IO: {:?}",
        io.log()
    );
}

/// The mirror of the test above: editing a file the answer **read** refuses it.
#[test]
fn an_edit_to_a_read_input_stales_the_answer() {
    let (_io, mut host) = loaded_host();
    let snapshot = host.snapshot();
    assert_eq!(read(&snapshot, &[MAIN, LIB]), 2);

    publish(&mut host, LIB, LIB_TEXT_EDITED);
    assert_ne!(host.revision(), snapshot.revision);

    assert_eq!(
        verdict(&snapshot),
        DependencyVerdict::Stale {
            reason: "an input this answer read moved"
        },
        "the answer read lib.ets, so its edit refuses the answer"
    );
}

/// An overlay edit (`didChange`) is attributed to exactly the edited path: the
/// second revision of an unrelated open document leaves the answer fresh, and
/// the same edit of a read document refuses it.
#[test]
fn an_overlay_edit_moves_exactly_its_own_path() {
    let (_io, mut host) = loaded_host();
    host.open(document(MAIN, MAIN_TEXT));
    host.open(document(LIB, LIB_TEXT));
    host.open(document(OTHER, OTHER_TEXT));
    let snapshot = host.snapshot();
    assert_eq!(read(&snapshot, &[MAIN, LIB]), 2);

    // The unrelated overlay is edited.
    host.change(
        &path_to_uri(Path::new(OTHER)),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: OTHER_TEXT_EDITED.to_string(),
        }],
    )
    .expect("the overlay is open");
    assert_ne!(host.revision(), snapshot.revision);
    assert_eq!(
        verdict(&snapshot),
        DependencyVerdict::Fresh,
        "editing another document does not refuse this answer"
    );

    // The read overlay is edited: refused.
    host.change(
        &path_to_uri(Path::new(LIB)),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: LIB_TEXT_EDITED.to_string(),
        }],
    )
    .expect("the overlay is open");
    assert_eq!(
        verdict(&snapshot),
        DependencyVerdict::Stale {
            reason: "an input this answer read moved"
        }
    );
}

/// Opening and closing an overlay nobody read is not a change to the read set.
#[test]
fn opening_and_closing_an_unread_overlay_leaves_the_answer_fresh() {
    let (_io, mut host) = loaded_host();
    let snapshot = host.snapshot();
    assert_eq!(read(&snapshot, &[MAIN]), 1);

    host.open(document(OTHER, OTHER_TEXT_EDITED));
    assert_ne!(host.revision(), snapshot.revision);
    assert_eq!(verdict(&snapshot), DependencyVerdict::Fresh);

    assert!(host.close(&path_to_uri(Path::new(OTHER))));
    assert_eq!(verdict(&snapshot), DependencyVerdict::Fresh);
}

// ------------------------------------------------ dependencies: boundary

/// A cyclic import/re-export pair is one read set: editing a member of the
/// cycle refuses the answer, editing a file outside it does not.
#[test]
fn a_cyclic_import_closure_is_still_a_precise_read_set() {
    let (_io, mut host) = loaded_host();
    let snapshot = host.snapshot();
    assert_eq!(read(&snapshot, &[CYCLE_A, CYCLE_B]), 2);

    publish(&mut host, OTHER, OTHER_TEXT_EDITED);
    assert_eq!(verdict(&snapshot), DependencyVerdict::Fresh);

    publish(
        &mut host,
        CYCLE_B,
        "export { a } from './cycle_a';\nexport const b = 3;\n",
    );
    assert_eq!(
        verdict(&snapshot),
        DependencyVerdict::Stale {
            reason: "an input this answer read moved"
        }
    );
}

/// A file's parse config is derived state, not that file's text: replacing it
/// through the source root moves no input revision of the file and no file
/// revision, so nothing path-attributed covers the change. The answer must be
/// refused conservatively.
#[test]
fn a_source_root_config_change_stales_the_answer_conservatively() {
    let (_io, mut host) = loaded_host();
    let snapshot = host.snapshot();
    assert_eq!(read(&snapshot, &[MAIN, LIB]), 2);

    let root = snapshot
        .source_root_for_path(Path::new(MAIN))
        .expect("the project plan owns main.ets");
    host.set_source_root_config(
        root,
        SourceRootConfig {
            api_level: Some(18),
            ..SourceRootConfig::arkts()
        },
    );
    assert_ne!(host.revision(), snapshot.revision);
    assert_eq!(
        verdict(&snapshot),
        DependencyVerdict::Stale {
            reason: "a configuration, project or SDK input moved"
        },
        "an unattributable derived input refuses the answer it could not prove"
    );
}

/// Replacing the SDK model is the same conservative case: the answer may have
/// resolved through a surface this snapshot cannot compare to the new one.
#[test]
fn an_sdk_replacement_stales_the_answer_conservatively() {
    let (_io, mut host) = loaded_host();
    let snapshot = host.snapshot();
    assert_eq!(read(&snapshot, &[MAIN]), 1);

    // A root the fixture never had: a model that is genuinely not the one the
    // answer read, unlike a re-discovery of the same SDK (next test).
    let replacement = SdkModel::load(&MemLoaderIo::new(), PathBuf::from("/qd/other-sdk"));
    host.set_sdk(Arc::new(replacement))
        .expect("the SDK generation publishes");
    assert_ne!(host.revision(), snapshot.revision);
    assert_eq!(
        verdict(&snapshot),
        DependencyVerdict::Stale {
            reason: "a configuration, project or SDK input moved"
        }
    );
}

/// The mirror of the refusal above: a **replacement** whose model equals the
/// one the answer read is not a change. `reload_project` re-discovers the SDK on
/// every watcher-driven reload, so it routinely hands the host an equal model
/// built from unchanged inputs; treating that as a move stales every in-flight
/// answer, discards a background build nothing invalidated
/// (`publish_background_build` compares the model by `Arc` identity), and
/// rebuilds the whole workspace index.
#[test]
fn an_equal_sdk_replacement_is_not_a_change() {
    let (_io, mut host) = loaded_host();
    let snapshot = host.snapshot();
    assert_eq!(read(&snapshot, &[MAIN]), 1);
    let index = host.workspace_index();
    let builds = host.workspace_index_builds();

    // A second `empty` model: equal by value, a different allocation, exactly
    // the shape a reload of unchanged inputs produces.
    host.set_sdk(Arc::new(SdkModel::empty()))
        .expect("the SDK generation publishes");

    assert_eq!(
        host.revision(),
        snapshot.revision,
        "an equal model moves no revision"
    );
    assert_eq!(
        verdict(&snapshot),
        DependencyVerdict::Fresh,
        "an equal model refuses nothing the answer read"
    );
    let rebuilt = host.workspace_index();
    assert!(
        Arc::ptr_eq(&index, &rebuilt),
        "an equal model must not rebuild the workspace index"
    );
    assert_eq!(host.workspace_index_builds(), builds);
}

/// The project half of the rule above: re-discovering unchanged manifests
/// produces an equal model, and `set_project` already returns without moving
/// anything. Pinned beside the SDK half so a future change to either entrance
/// cannot make one of them over-invalidate alone.
#[test]
fn an_equal_project_replacement_is_not_a_change() {
    let (_io, mut host) = loaded_host();
    host.preload_project();
    let snapshot = host.snapshot();
    assert_eq!(read(&snapshot, &[MAIN]), 1);
    let index = host.workspace_index();
    let builds = host.workspace_index_builds();

    host.set_project(project())
        .expect("the project generation publishes");

    assert_eq!(
        host.revision(),
        snapshot.revision,
        "an equal project moves no revision"
    );
    assert_eq!(verdict(&snapshot), DependencyVerdict::Fresh);
    let rebuilt = host.workspace_index();
    assert!(
        Arc::ptr_eq(&index, &rebuilt),
        "an equal project rebuilds no workspace index"
    );
    assert_eq!(host.workspace_index_builds(), builds);
}

/// A reload that re-discovers the same project and SDK and republishes the same
/// inputs is **not a change**: the equal SDK model is not a replacement
/// (`set_sdk`), and the configuration surface's loader-side reads (the SDK
/// system-resource table and the toolchain schemas) are fingerprinted. No
/// revision moves, no revision-keyed index rebuilds and the finished answer
/// stays fresh. A changed out-of-band read is the opposite case and does move
/// the revision (`resources/sys_table.rs::
/// an_out_of_band_table_change_moves_the_revision`,
/// `protocol/diagnostic_refresh.rs::an_out_of_band_schema_change_asks_for_a_refresh`).
#[test]
fn an_unchanged_reload_is_not_a_change() {
    let (_io, mut host) = loaded_host();
    // Settle the generation and the completeness claim first: `load_reachable`
    // publishes inputs but records no load, so its first reload is a real state
    // move. This test is about the second, no-op reload a watcher event causes.
    host.preload_project();
    let snapshot = host.snapshot();
    assert_eq!(read(&snapshot, &[MAIN]), 1);
    let before_revision = host.revision();
    let index = host.workspace_index();
    let builds = host.workspace_index_builds();

    let report = host
        .reload_project(project(), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    assert!(
        report.report.failures.is_empty(),
        "the unchanged fixture reloads: {:?}",
        report.report.failures
    );

    assert_eq!(
        host.revision(),
        before_revision,
        "an unchanged reload moves no revision"
    );
    assert_eq!(
        verdict(&snapshot),
        DependencyVerdict::Fresh,
        "a load that proved its configuration surface unchanged refuses nothing"
    );
    let rebuilt = host.workspace_index();
    assert!(
        Arc::ptr_eq(&index, &rebuilt),
        "an unchanged reload rebuilds no workspace index"
    );
    assert_eq!(host.workspace_index_builds(), builds);
}

/// A load that fails publishes nothing, so it moves nothing: the answer that
/// read the published inputs is still valid, and the failure is **reported**
/// rather than turned into either a wrong answer or a spurious refusal.
#[test]
fn a_failed_load_publishes_nothing_and_refuses_nothing() {
    let (io, mut host) = loaded_host();
    let snapshot = host.snapshot();
    assert_eq!(read(&snapshot, &[MAIN]), 1);

    io.fail(OTHER, "the file is unreadable");
    let report = host.load_reachable(&[PathBuf::from(OTHER)]);
    assert!(
        !report.failures.is_empty(),
        "the injected failure is reported: {report:?}"
    );
    assert_eq!(
        host.revision(),
        snapshot.revision,
        "a failed load publishes no input, so the host moves no revision"
    );
    assert_eq!(
        verdict(&snapshot),
        DependencyVerdict::Fresh,
        "the answer read only published inputs; nothing it read moved"
    );
}

/// Replacing the project withdraws the claim the answer was computed under, so
/// the answer is refused conservatively even though no input text moved.
#[test]
fn a_project_replacement_stales_the_answer_conservatively() {
    let (_io, mut host) = loaded_host();
    let snapshot = host.snapshot();
    assert_eq!(read(&snapshot, &[MAIN]), 1);

    let replacement = Arc::new(ProjectModel {
        effective: Default::default(),
        config_digest: "request-dependencies-replacement".to_string(),
        root: PathBuf::from("/qd/replacement"),
        workspace_uri: path_to_uri(Path::new("/qd/replacement")),
        ..(*project()).clone()
    });
    host.set_project(replacement)
        .expect("the project generation publishes");
    assert_ne!(host.revision(), snapshot.revision);
    assert_eq!(
        verdict(&snapshot),
        DependencyVerdict::Stale {
            reason: "a configuration, project or SDK input moved"
        },
        "a project the answer did not run under cannot license its answer"
    );
}

/// Cache eviction is a hit-rate decision and cannot change a verdict: a
/// snapshot whose parse cache is off reads the same set and answers the same
/// freshness question as one whose cache is warm.
#[test]
fn cache_eviction_does_not_change_the_verdict() {
    let (_io, host) = loaded_host();
    let mut host = host.with_parse_cache_budget(0);
    let snapshot = host.snapshot();
    assert_eq!(
        read(&snapshot, &[MAIN, LIB]),
        2,
        "a cold cache still answers"
    );
    assert_eq!(snapshot.parse_cache().len(), 0, "nothing is resident");

    publish(&mut host, OTHER, OTHER_TEXT_EDITED);
    assert_eq!(verdict(&snapshot), DependencyVerdict::Fresh);

    publish(
        &mut host,
        MAIN,
        "export function main(): number {\n  return 6;\n}\n",
    );
    assert_eq!(
        verdict(&snapshot),
        DependencyVerdict::Stale {
            reason: "an input this answer read moved"
        }
    );
}

/// A read set that recorded nothing is `Unproven`, and the consumer's answer to
/// that is the pre- refusal — never an answer over inputs nobody checked.
#[test]
fn a_read_set_that_recorded_nothing_cannot_be_proven() {
    let (_io, host) = loaded_host();
    let snapshot = host.snapshot();
    assert_eq!(snapshot.recorded_dependency_events(), 0);
    assert_eq!(verdict(&snapshot), DependencyVerdict::Unproven);
}

// ------------------------------------------------ cooperative cancellation

/// A sweep over the whole file table stops at the first file boundary after the
/// token is set — not at the end of the sweep — and the snapshot reports itself
/// cancelled.
///
/// The controllable checkpoint is the interesting half: the token is flipped
/// **during** the sweep, exactly where a `$/cancelRequest` lands, and the file
/// the sweep stopped before is never read (it is not in the recorded read set),
/// which is what "the cancellation is observed at the boundary" means.
#[test]
fn a_cancelled_sweep_stops_at_the_next_file_boundary() {
    let (io, host) = loaded_host();
    let token = CancelToken::new();
    let snapshot = host.snapshot().with_cancellation(token.clone());
    io.clear_log();

    let mut answered = 0;
    let mut stopped_on: Option<&str> = None;
    for path in PUBLISHED {
        // The cancellation arrives after the first file, while the sweep runs.
        if answered == 1 {
            token.cancel();
        }
        let file_id = snapshot
            .file_id_for_path(Path::new(path))
            .unwrap_or_else(|| panic!("{path} is published by the fixture"));
        if snapshot.parse_id(file_id).is_none() {
            stopped_on = Some(path);
            break;
        }
        answered += 1;
    }

    assert_eq!(
        answered, 1,
        "the sweep stopped one file after the cancellation"
    );
    assert_eq!(stopped_on, Some(LIB), "at the next file boundary");
    assert!(snapshot.cancelled());
    assert_eq!(
        snapshot.recorded_dependency_paths(),
        vec![PathBuf::from(MAIN)],
        "the file the sweep stopped before was never read"
    );
    assert!(
        io.log().is_empty(),
        "the sweep stopped before touching the provider: {:?}",
        io.log()
    );
}

/// A token nobody set changes nothing: the same sweep answers every file, with
/// the same query counts as a snapshot that was never stamped.
#[test]
fn an_uncancelled_token_changes_no_answer() {
    use arkts_lsp::analysis::query::QueryKind;

    // Two hosts, so both snapshots start with a cold parse cache: the
    // comparison is the token's effect, not a cache's.
    let (_plain_io, plain_host) = loaded_host();
    let (_stamped_io, stamped_host) = loaded_host();
    let plain = plain_host.snapshot();
    let stamped = stamped_host
        .snapshot()
        .with_cancellation(CancelToken::new());

    assert_eq!(read(&plain, &PUBLISHED), PUBLISHED.len());
    for path in PUBLISHED {
        let file_id = plain
            .file_id_for_path(Path::new(path))
            .unwrap_or_else(|| panic!("{path} is published by the fixture"));
        let stamped_id = stamped
            .file_id_for_path(Path::new(path))
            .unwrap_or_else(|| panic!("{path} is published by the fixture"));
        assert_eq!(
            plain.parse_id(file_id).is_some(),
            stamped.parse_id(stamped_id).is_some(),
            "{path} answers the same on both snapshots"
        );
    }
    assert!(!stamped.cancelled());
    assert_eq!(
        plain.query_executions(QueryKind::Parse),
        stamped.query_executions(QueryKind::Parse),
        "the token is an interruption channel, not a second analysis"
    );
}

/// A cancellation set before the sweep starts answers nothing at all, and the
/// first boundary observes it.
#[test]
fn a_pre_cancelled_snapshot_reads_no_file() {
    let (io, host) = loaded_host();
    let token = CancelToken::new();
    token.cancel();
    let snapshot = host.snapshot().with_cancellation(token);
    io.clear_log();

    assert_eq!(read(&snapshot, &PUBLISHED), 0);
    assert_eq!(snapshot.recorded_dependency_events(), 0);
    assert!(
        io.log().is_empty(),
        "a cancelled request touches no provider: {:?}",
        io.log()
    );
}

#[test]
fn saving_an_open_overlay_keeps_its_queries_fresh_and_persists_the_fallback() {
    let (_io, mut host) = loaded_host();
    let uri = path_to_uri(Path::new(MAIN));
    let root = host
        .snapshot()
        .file_input(Path::new(MAIN))
        .unwrap()
        .source_root;
    for text in [MAIN_TEXT, "export function main(): number { return 42; }\n"] {
        host.open(Document::from_path(uri.clone(), Path::new(MAIN), 2, text));
        let snapshot = host.snapshot();
        assert_eq!(
            snapshot.text_for_path(Path::new(MAIN)).as_deref(),
            Some(text)
        );
        for _ in 0..2 {
            assert!(host.save(&uri));
            assert_eq!(snapshot.dependencies_are_fresh(), DependencyVerdict::Fresh);
            assert_eq!(
                host.snapshot()
                    .file_input(Path::new(MAIN))
                    .unwrap()
                    .source_root,
                root
            );
        }
        host.close(&uri);
        assert_ne!(snapshot.dependencies_are_fresh(), DependencyVerdict::Fresh);
        assert_eq!(
            host.snapshot().text_for_path(Path::new(MAIN)).as_deref(),
            Some(text)
        );
    }
}
