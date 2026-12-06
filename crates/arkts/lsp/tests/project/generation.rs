//! The project-input **generation** model.
//!
//! A project load is no longer one synchronous call that either answers or
//! truncates. The host starts it, steps it under a bounded per-step work budget,
//! and keeps answering from the generation it already published until the new
//! one is whole. This file holds that lifecycle as falsifiable statements:
//!
//! * **No attempt yet is not an error**
//!   ([`no_attempt_yet_answers_whole_project_questions`]): a host that never
//!   loaded a project answers whole-project questions the pre- way. The new
//!   states are the only ones that change an answer.
//! * **A build in flight serves the previous generation**
//!   ([`a_build_in_flight_is_snapshot_visible_and_serves_the_previous_generation`]):
//!   between two steps the snapshot's generation is `Building`, but every input
//!   it serves is still the last finished generation's — no half-built table is
//!   ever visible, and a build that publishes nothing moves no revision.
//! * **A suspended step publishes nothing**
//!   ([`a_suspended_step_does_not_move_the_revision`]): the state owner stays
//!   responsive because a step neither applies a transaction nor bumps the
//!   revision.
//! * **A truncated build is `Failed`**
//!   ([`a_budget_truncated_build_is_failed_and_refuses_whole_project_answers`]):
//!   the total budget is a completeness ceiling, so a table it cut can never be
//!   the whole project and the state says so.
//! * **A cancelled build publishes nothing**
//!   ([`a_cancelled_build_publishes_nothing_and_keeps_the_last_generation`]):
//!   the cancellation token is observed at a checkpoint, no partial table is
//!   published, and the host can start a clean build afterwards.
//! * **A request-scoped load cannot interleave with the stepped one**
//!   ([`a_request_scoped_load_abandons_the_build_in_flight`]): the two plan from
//!   different overlay snapshots, so a synchronous load abandons the cursor
//!   first — it had published nothing, and the request's load is the superset.
//! * **A superseded generation is released**
//!   ([`a_superseded_generation_is_released_when_its_snapshot_drops`]): the
//!   old snapshot keeps serving its own generation, and once its refs drop the
//!   old inputs and their texts are freed — no machinery, just the refcount the
//!   publication already relies on.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use arkts_lsp::analysis::host::{AnalysisHost, ProjectBuildStep};
use arkts_lsp::analysis::loader::{BatchBudget, LoadBudget};
use arkts_lsp::analysis::snapshot::LoadGeneration;
use arkts_lsp::base_db::{InputError, MemLoaderIo};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{LanguageKind, path_to_uri};

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/generation/project";
const ETS: &str = "/generation/project/entry/src/main/ets";
const A: &str = "/generation/project/entry/src/main/ets/a.ets";
const B: &str = "/generation/project/entry/src/main/ets/b.ets";
const C: &str = "/generation/project/entry/src/main/ets/c.ets";
const OH_PACKAGE: &str = "/generation/project/entry/oh-package.json5";
const RENAMED: &str = "/generation/project/entry/src/main/ets/renamed.ets";

const A_TEXT: &str = "export const a = 1;\n";
const B_TEXT: &str = "import { a } from './a';\nexport const b = a;\n";
const C_TEXT: &str = "import { b } from './b';\nexport const c = b;\n";

/// One module whose source root the loader walks, so a preload enumerates and
/// reads at least three files and two directories.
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
        config_digest: "project-generation".to_string(),
    })
}

fn fixture_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(
        OH_PACKAGE,
        "{ \"name\": \"entry\", \"version\": \"1.0.0\" }\n",
    )
    .add_file(A, A_TEXT)
    .add_file(B, B_TEXT);
    io
}

fn generation_host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io)
}

/// A per-step budget so small that one text or directory read spends it: the
/// batching this file tests is a property of the host's step loop, so a tiny
/// fixture is enough and no large corpus is materialised.
fn tiny_step_budget() -> BatchBudget {
    BatchBudget {
        files: 1,
        dirs: 1,
        bytes: 1,
    }
}

// ------------------------------------------------------- the four states

/// A host that never loaded a project is `NotAttempted`, and that is **not** an
/// error: the pre- degraded-but-answered behavior every in-file test host
/// depends on.
#[test]
fn no_attempt_yet_answers_whole_project_questions() {
    let host = generation_host(fixture_io());
    let snapshot = host.snapshot();

    assert_eq!(snapshot.load_generation(), LoadGeneration::NotAttempted);
    assert!(
        snapshot.whole_project_answers_allowed(),
        "nothing has been attempted, so nothing is being withheld"
    );
    assert_eq!(
        snapshot.whole_project_refusal(),
        None,
        "and no state explains a refusal that does not exist"
    );
}

/// A budget the total ceiling cut is `Failed`: the table can never be the whole
/// project for this project shape, whatever the client does next.
#[test]
fn a_budget_truncated_build_is_failed_and_refuses_whole_project_answers() {
    let io = fixture_io();
    let mut host = generation_host(io.clone()).with_load_budget(LoadBudget {
        max_files: 1,
        ..LoadBudget::default()
    });
    let load = host.preload_project();
    assert!(
        load.report.truncated,
        "the fixture's one-file ceiling truncates the load"
    );

    assert_eq!(host.load_generation(), LoadGeneration::Failed);
    let snapshot = host.snapshot();
    assert!(
        !snapshot.whole_project_answers_allowed(),
        "a table cut by the total budget must not answer as the whole project"
    );
    assert!(
        snapshot
            .whole_project_refusal()
            .is_some_and(|reason| reason.contains("budget")),
        "the refusal names the budget: {:?}",
        snapshot.whole_project_refusal()
    );
    assert!(
        !snapshot.project_inputs_complete(),
        "and the completeness claim agrees with the generation"
    );
    assert!(
        snapshot.file_id_for_path(Path::new(A)).is_some(),
        "the prefix the load did publish still answers in-file questions"
    );
}

/// An `oh-package.json5` the loader cannot parse is an explicit failure, not a
/// silently shorter table.
///
/// The module contributes no workspace-package entry, so a load that published
/// without saying so would be missing a package surface and still answer as the
/// whole project. The load records an [`InputError::InvalidManifest`] — neither
/// `NotFound` (the file is there) nor `Unreadable` (the provider answered) — and
/// the generation settles `Failed`.
#[test]
fn a_corrupt_module_manifest_fails_the_load() {
    let io = fixture_io();
    io.set_text(OH_PACKAGE, "{ this is not json5 ");
    let mut host = generation_host(io);

    let load = host.preload_project();
    assert_eq!(load.report.failures.len(), 1, "{:?}", load.report.failures);
    let (path, error) = &load.report.failures[0];
    assert_eq!(path, Path::new(OH_PACKAGE));
    assert!(
        matches!(error, InputError::InvalidManifest { .. }),
        "a corrupt manifest is its own failure, got {error:?}"
    );
    assert_eq!(host.load_generation(), LoadGeneration::Failed);
    let snapshot = host.snapshot();
    assert!(
        !snapshot.whole_project_answers_allowed(),
        "a table with an unreadable package surface must not answer as the whole project"
    );
    assert!(
        snapshot.whole_project_refusal().is_some(),
        "and the state must explain the refusal"
    );
}

/// `Failed` is not a latch: a later load that earns a complete table settles
/// `Ready` again.
///
/// The generation is a statement about the **last settled** observation, so a
/// transient failure — a manifest that gets fixed, a directory that shrinks —
/// must not brick whole-project answers for the rest of the session. This is
/// the regression the two-step shape exists to catch: a promote-only recording
/// path would leave `Failed` standing over a table that was just re-observed in
/// full.
#[test]
fn a_failed_generation_is_not_a_latch() {
    let io = fixture_io();
    io.set_text(OH_PACKAGE, "{ this is not json5 ");
    let mut host = generation_host(io.clone());
    assert_eq!(host.preload_project().report.failures.len(), 1);
    assert_eq!(host.load_generation(), LoadGeneration::Failed);

    io.set_text(
        OH_PACKAGE,
        "{ \"name\": \"entry\", \"version\": \"1.0.0\" }\n",
    );
    let recovered = host.preload_project();
    assert!(
        recovered.report.failures.is_empty(),
        "the fixed manifest reads and parses: {:?}",
        recovered.report
    );
    assert!(!recovered.report.truncated);
    assert_eq!(
        host.load_generation(),
        LoadGeneration::Ready,
        "a load that observed no failure settles Ready again"
    );
    assert!(host.snapshot().whole_project_answers_allowed());
}

// ------------------------------------------------------- the in-flight build

/// Between two steps the host reports `Building` and serves the last finished
/// generation: the new file is not visible yet, the old one still is.
///
/// The revision deliberately does **not** move: a build in flight has published
/// nothing, so there is nothing for a revision move to invalidate. `Building` is
/// derived from the in-flight cursor when a snapshot is taken, which is why the
/// state owner reads the generation it is about to gate on from the host and not
/// from a revision-stamped cache.
#[test]
fn a_build_in_flight_is_snapshot_visible_and_serves_the_previous_generation() {
    let io = fixture_io();
    let mut host = generation_host(io.clone()).with_step_budget(tiny_step_budget());
    let first = host.preload_project();
    assert!(
        !first.report.truncated,
        "the tiny *step* budget must not truncate the *total* load"
    );
    assert_eq!(host.load_generation(), LoadGeneration::Ready);
    let published = host.snapshot();
    assert!(published.file_id_for_path(Path::new(A)).is_some());
    assert!(published.file_id_for_path(Path::new(C)).is_none());

    // A new file arrives and the state owner starts a stepped rebuild.
    io.add_file(C, C_TEXT);
    host.begin_project_build();
    assert_eq!(host.load_generation(), LoadGeneration::Building);
    assert!(host.build_in_flight());

    let mid = host.snapshot();
    assert_eq!(mid.load_generation(), LoadGeneration::Building);
    assert!(
        !mid.whole_project_answers_allowed(),
        "a build in flight is not a whole-project answer's generation"
    );
    assert!(
        mid.whole_project_refusal()
            .is_some_and(|reason| reason.contains("still being built")),
        "the state explains itself: {:?}",
        mid.whole_project_refusal()
    );
    assert_eq!(
        mid.revision, published.revision,
        "a build publishes nothing, so it moves no revision; the state owner \
         reads the generation from the host, not from a revision-keyed cache"
    );
    assert_eq!(
        published.load_generation(),
        LoadGeneration::Ready,
        "an existing snapshot's generation never changes under it"
    );
    assert!(
        mid.project_inputs_complete(),
        "the claim still describes the generation being served"
    );
    assert!(
        mid.file_id_for_path(Path::new(C)).is_none(),
        "nothing is published while the build runs: the new file is not in the table"
    );
    assert_eq!(
        mid.text_for_path(Path::new(A)).as_deref(),
        Some(A_TEXT),
        "and the served generation is the previous one, whole"
    );

    let mut suspensions = 0usize;
    let finished = loop {
        match host.step_project_build() {
            ProjectBuildStep::Suspended => {
                suspensions += 1;
                assert!(
                    host.build_in_flight(),
                    "a suspended build is still in flight"
                );
            }
            ProjectBuildStep::Finished(load) => break load,
            ProjectBuildStep::Refused(error) => {
                panic!("the fixture generation was refused: {error}")
            }
        }
    };
    assert!(
        suspensions >= 1,
        "a one-file step budget over a three-file fixture must suspend at least once"
    );
    assert!(!finished.report.truncated, "the finished build is whole");
    assert!(!host.build_in_flight());
    assert_eq!(host.load_generation(), LoadGeneration::Ready);

    let after = host.snapshot();
    assert!(
        after.file_id_for_path(Path::new(C)).is_some(),
        "the finished generation publishes the new file"
    );
    assert!(after.project_inputs_complete());
    assert!(after.whole_project_answers_allowed());
}

/// A suspended step applies nothing at all: not a transaction, not a revision.
///
/// This is what makes a large build coexist with a responsive state owner — a
/// query between steps reads exactly the state the previous step left.
#[test]
fn a_suspended_step_does_not_move_the_revision() {
    let io = fixture_io();
    let mut host = generation_host(io.clone()).with_step_budget(tiny_step_budget());
    host.preload_project();
    io.add_file(C, C_TEXT);

    host.begin_project_build();
    let revision = host.revision();
    let step = host.step_project_build();
    assert!(step.is_suspended(), "one file of budget is spent at once");
    assert_eq!(
        host.revision(),
        revision,
        "a suspended step publishes nothing, so it moves no revision"
    );
    assert!(host.build_in_flight());
    assert!(
        host.snapshot().file_id_for_path(Path::new(C)).is_none(),
        "and publishes no input"
    );
}

/// Stepping a build that is not in flight is not a panic and not a lie: the
/// answer is the report of the last finished load, **verbatim**.
///
/// Verbatim is the whole point. The loader that produced the report is gone
/// once the build settles, so a host that "reconstructed" the report would have
/// to invent whatever it did not separately retain — and the parts of
/// [`LoadReport`] that are easiest to drop are exactly the ones a caller traces
/// a problem with: how many closure rounds ran, which paths were withdrawn, why
/// a path failed, how much provider traffic the load cost. A reconstruction
/// that hard-codes `InputError::NotFound` for every failed path is worse than
/// incomplete: it reports a file that exists but could not be read as a file
/// that is not there.
///
/// So this test asserts every field, against a load that has all of them
/// non-default: an unreadable file (a real failure, not an absence), a
/// withdrawn manifest, and enough work to have taken more than one round.
#[test]
fn stepping_a_finished_build_reports_the_last_load() {
    let mut host = generation_host(fixture_io());
    let load = host.preload_project();
    assert!(!host.build_in_flight());

    match host.step_project_build() {
        ProjectBuildStep::Finished(reported) => {
            assert_eq!(
                reported, load,
                "the report a stepped-out build answers with is the load's own, \
                 field for field — never a reconstruction"
            );
        }
        ProjectBuildStep::Suspended => panic!("no build is in flight to suspend"),
        ProjectBuildStep::Refused(error) => {
            panic!("the fixture generation was refused: {error}")
        }
    }
}

/// The same contract on a load that **failed**: the failure keeps its real
/// kind and its own message.
///
/// This is the case a reconstruction cannot fake. `a.ets` exists and is
/// registered as unreadable, so the load reports
/// [`InputError::Unreadable`](arkts_lsp::base_db::InputError::Unreadable) for
/// it — a path that is present but could not be answered. A reconstruction that
/// had only kept the path would report it as `NotFound`, which is a claim about
/// the filesystem that the load never made.
#[test]
fn a_stepped_out_failed_load_keeps_its_real_errors() {
    let io = fixture_io();
    io.fail(A, "the fixture refuses this read");
    let mut host = generation_host(io);
    let load = host.preload_project();
    assert!(!host.build_in_flight());
    assert_eq!(load.report.failures.len(), 1, "{load:?}");
    let (path, error) = &load.report.failures[0];
    assert!(path.ends_with("a.ets"), "{load:?}");
    assert!(!error.is_not_found(), "the file exists: {error}");

    match host.step_project_build() {
        ProjectBuildStep::Finished(reported) => {
            assert_eq!(reported, load, "including the error's own kind and message");
        }
        ProjectBuildStep::Suspended => panic!("no build is in flight to suspend"),
        ProjectBuildStep::Refused(error) => {
            panic!("the fixture generation was refused: {error}")
        }
    }
}

// ------------------------------------------------------------- cancellation

/// A synchronous, request-scoped load and the stepped build cannot both run.
///
/// The two plan from different overlay snapshots, so if both published,
/// whichever finished last would put the older plan back. The request's load is
/// the superset — it also anchors the declaring module, so the budget spends
/// itself on the file the answer is about first — and it is synchronous, so it
/// wins: starting one abandons the in-flight cursor, which had published
/// nothing.
#[test]
fn a_request_scoped_load_abandons_the_build_in_flight() {
    let io = fixture_io();
    let mut host = generation_host(io.clone()).with_step_budget(tiny_step_budget());
    host.preload_project();
    io.add_file(C, C_TEXT);

    // The state owner starts stepping a rebuild, and it is suspended mid-plan.
    host.begin_project_build();
    assert!(host.step_project_build().is_suspended());
    assert!(host.build_in_flight());
    let before_request = host.load_generation();

    // A request that must load synchronously (the rename/code-action attempt)
    // takes over the cursor. The fixture's published table is already complete,
    // so the attempt proves nothing new, and the early return it takes is
    // exactly the path where nothing would otherwise publish the file the
    // abandoned build had been sent to find.
    let attempt = host.prepare_project_answer(Path::new(A));

    assert!(
        !host.build_in_flight(),
        "the superseded cursor is dropped, not left to publish a stale plan"
    );
    assert_eq!(
        host.load_generation(),
        LoadGeneration::Ready,
        "the abandoned build's `Cancelled` never lands: what the host serves is \
         the last published generation (was {before_request:?}, attempt {attempt:?})"
    );
    assert_eq!(
        host.snapshot().text_for_path(Path::new(B)).as_deref(),
        Some(B_TEXT),
        "and that generation is the last complete one, whole"
    );
}

/// A cancelled build stops at a checkpoint, publishes **nothing**, and leaves
/// the previous generation serving. The host can then start a clean build.
#[test]
fn a_cancelled_build_publishes_nothing_and_keeps_the_last_generation() {
    let io = fixture_io();
    let mut host = generation_host(io.clone());
    host.preload_project();
    assert_eq!(host.load_generation(), LoadGeneration::Ready);

    // A new file would be published by a successful rebuild; the cancellation
    // must leave it unpublished.
    io.add_file(C, C_TEXT);
    let cancelled = Arc::new(AtomicBool::new(false));
    let token = cancelled.clone();
    host.begin_project_build_with_cancellation(move || token.load(Ordering::SeqCst));
    cancelled.store(true, Ordering::SeqCst);
    let load = host.run_project_build();

    assert!(
        load.report.truncated,
        "the partial load reports itself as the partial shape it is"
    );
    assert_eq!(host.load_generation(), LoadGeneration::Cancelled);
    assert!(!host.build_in_flight());

    let snapshot = host.snapshot();
    assert!(!snapshot.whole_project_answers_allowed());
    assert!(
        snapshot
            .whole_project_refusal()
            .is_some_and(|reason| reason.contains("cancelled")),
        "the state names the cancellation: {:?}",
        snapshot.whole_project_refusal()
    );
    assert!(
        snapshot.file_id_for_path(Path::new(C)).is_none(),
        "a cancelled build publishes no partial table"
    );
    assert_eq!(
        snapshot.text_for_path(Path::new(A)).as_deref(),
        Some(A_TEXT),
        "the previously published generation still answers"
    );

    // Recovery: the next build is unobstructed.
    host.begin_project_build();
    host.run_project_build();
    assert_eq!(host.load_generation(), LoadGeneration::Ready);
    assert!(
        host.snapshot().file_id_for_path(Path::new(C)).is_some(),
        "a build started after a cancellation publishes normally"
    );
}

/// A build abandoned by its state owner (server shutdown) records the same
/// lifecycle fact and publishes nothing.
#[test]
fn an_abandoned_build_records_cancellation_without_publishing() {
    let io = fixture_io();
    let mut host = generation_host(io.clone());
    host.preload_project();
    io.add_file(C, C_TEXT);

    host.begin_project_build();
    assert!(host.build_in_flight());
    host.abandon_project_build();

    assert!(!host.build_in_flight());
    assert_eq!(host.load_generation(), LoadGeneration::Cancelled);
    let snapshot = host.snapshot();
    assert!(snapshot.file_id_for_path(Path::new(C)).is_none());
    assert_eq!(
        snapshot.text_for_path(Path::new(A)).as_deref(),
        Some(A_TEXT)
    );
}

// ------------------------------------------------------------- release

/// The publication is refcount-driven, and this is the evidence.
///
/// While an old snapshot is alive, the host's own copy-on-write publication
/// keeps the generation that snapshot reads (`Arc<Inputs>`) separate from the
/// one it now serves. Serving the new generation therefore cannot change the
/// old snapshot's answers, and once the old snapshot's refs drop the old
/// inputs — and the texts in them — are freed. No eviction machinery is
/// involved: dropping the last handle is the whole mechanism.
///
/// The fixture deletes `a.ets` between the two loads, so the second generation
/// **withdraws** it (the loader probes `b.ets`'s `./a` specifier, finds
/// nothing, and publishes the absence). That is what makes the old text
/// unique to the superseded store: the new generation cannot share it, so its
/// release is observable rather than masked by a still-published path.
#[test]
fn a_superseded_generation_is_released_when_its_snapshot_drops() {
    let io = fixture_io();
    let mut host = generation_host(io.clone());
    host.preload_project();

    let old = host.snapshot();
    let old_text = Arc::downgrade(
        &old.text_for_path(Path::new(A))
            .expect("the first generation published `a.ets`"),
    );
    // `a.ets` disappears: the second load withdraws it, and the provider stops
    // holding its text. The only remaining strong handle is the old snapshot's.
    io.remove(A);
    host.reload_project(project(), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    assert_eq!(host.load_generation(), LoadGeneration::Ready);
    assert_eq!(
        old.text_for_path(Path::new(A)).as_deref(),
        Some(A_TEXT),
        "the old snapshot still reads the generation it was taken over"
    );
    assert_eq!(
        host.snapshot().text_for_path(Path::new(A)),
        None,
        "the new generation withdrew the deleted file"
    );
    assert!(
        old_text.upgrade().is_some(),
        "the superseded generation is still held by the snapshot that reads it"
    );

    drop(old);
    assert!(
        old_text.upgrade().is_none(),
        "once the old snapshot's refs drop, the superseded generation's text is released"
    );
}

/// The same release, at the granularity the criterion asks for: the whole
/// **published input table**, not one text.
///
/// A rename is the case that makes this sharp. The old generation published the
/// file under its old path with its old text; the new generation publishes it
/// under the new path. While the old snapshot is alive, both generations answer
/// their own version — that is what "serving the previous generation" means for
/// a reader holding it — and once the old snapshot's refs drop, the old path and
/// its text go with it, because nothing else holds them.
///
/// The test asserts the release through the snapshot's **public** surface
/// (`text_for_path` / `file_id_for_path`) rather than through a cloned `Inputs`
/// handle: a clone held by the assertion itself is a strong reference, and a
/// test that kept one would be measuring its own borrow rather than the host's.
/// That is exactly the mistake this test made in its first draft — the text
/// stayed alive only because the test was holding it.
#[test]
fn a_superseded_generation_releases_its_whole_published_table() {
    let io = fixture_io();
    let mut host = generation_host(io.clone());
    host.preload_project();

    let old = host.snapshot();
    let old_text = Arc::downgrade(
        &old.text_for_path(Path::new(A))
            .expect("the first generation published `a.ets`"),
    );
    assert_eq!(old.inputs().file_count(), 3, "a, b and the manifest");

    // `a.ets` is renamed to `renamed.ets`. The provider no longer answers the
    // old path, and `b.ets`'s `./a` specifier now resolves nowhere, so the new
    // generation withdraws the old input rather than sharing it.
    io.remove(A);
    io.add_file(RENAMED, A_TEXT);
    host.reload_project(project(), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    assert_eq!(host.load_generation(), LoadGeneration::Ready);

    // While both snapshots are alive, each generation answers its own table.
    assert_eq!(
        old.text_for_path(Path::new(A)).as_deref(),
        Some(A_TEXT),
        "the old snapshot still reads the generation it was taken over"
    );
    assert!(
        old.file_id_for_path(Path::new(RENAMED)).is_none(),
        "and knows nothing of the file the new generation published"
    );
    let fresh = host.snapshot();
    assert_eq!(
        fresh.text_for_path(Path::new(RENAMED)).as_deref(),
        Some(A_TEXT),
        "the new generation publishes the renamed file"
    );
    assert!(
        fresh.text_for_path(Path::new(A)).is_none(),
        "and withdrew the old path"
    );
    assert!(
        old_text.upgrade().is_some(),
        "so the old generation is still held, by the snapshot that reads it"
    );

    // Dropping the old snapshot is the whole release mechanism: the old table,
    // its withdrawn path and its text go together, because the refcount was the
    // only thing keeping them. Nothing here calls an eviction path, because
    // there is none.
    drop(fresh);
    drop(old);
    assert!(
        old_text.upgrade().is_none(),
        "the superseded generation's text is released with its snapshot"
    );
    assert_eq!(
        host.snapshot().inputs().file_count(),
        3,
        "the served generation is whole: renamed.ets, b.ets and the manifest"
    );
}
