//! The background project build: file-system IO and project discovery on their
//! own thread, atomic publication on the state owner.
//!
//! # The problem this exists for
//!
//! A prepared capability (`textDocument/definition`, `hover`, `completion`,
//! `codeAction`, `rename`, `workspace/diagnostic`, …) may need inputs the
//! published table does not hold yet. Before this module the state owner ran
//! that load **inside the request**: `AnalysisHost::prepare_project_answer` and
//! [`prepare_import_surface`](crate::analysis::host::AnalysisHost::prepare_import_surface)
//! walked the project through the provider on the message-loop thread, and the
//! workspace pull's prepare step ran a whole
//! [`preload_project`](crate::analysis::host::AnalysisHost::preload_project)
//! there. The read budget bounded the *work*, but nothing bounded the *time*:
//! while the walk ran, no `$/cancelRequest`, no `didChange` and no `shutdown`
//! could be handled.
//!
//! # The shape
//!
//! One [`BackgroundBuild`] is a worker thread that owns a [`BuildPlan`] — every
//! input the load reads, captured as `Arc`s on the state-owner thread — runs one
//! [`ProjectLoader`](crate::analysis::loader::ProjectLoader) to completion on its
//! own stack, and hands the finished [`BuildOutcome`] back through a channel.
//! The state owner stays the only writer of
//! [`AnalysisHost`](crate::analysis::host::AnalysisHost): it applies the outcome
//! (or discards it) in
//! [`publish_background_build`](crate::analysis::host::AnalysisHost::publish_background_build),
//! which is one atomic publication step like every other load.
//!
//! Three properties follow from that split, and each is a contract rather than
//! an implementation detail:
//!
//! * **The state owner is never inside a provider read.** The stepped build
//!   ([`step_project_build`](crate::analysis::host::AnalysisHost::step_project_build))
//!   held the loop for one batch; a worker cannot hold it at all, however slow
//!   the IO is.
//! * **A build is coalescable.** Its plan is a value, so the state owner decides
//!   *once* per generation that a build is needed, hands that one build to every
//!   request that demands it, and adds seeds to it before it starts instead of
//!   starting one load per request.
//! * **A stale plan cannot overwrite newer state.** The plan records the
//!   dependency epoch it was taken at; at publication the host drops every change
//!   whose path the state owner has moved since (an overlay edit, a
//!   watcher-applied disk change, another publication), and discards the whole
//!   outcome when the project or SDK model was replaced.
//!
//! # What a build is not
//!
//! It is not a query and it reads nothing a query needs: the transaction it
//! produces is applied and then answered from by the ordinary pure compute. It
//! is not a second source of truth about the project either — the loader it runs
//! is the same one the one-call loads and the stepped build run, with the same
//! budget and the same overlay view.

use std::any::Any;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use crossbeam_channel::{Receiver, TryRecvError, unbounded};

use crate::analysis::dependencies::Epoch;
use crate::analysis::loader::{BatchBudget, LoadBudget, LoadReport, ProjectLoad, ProjectLoader};
use crate::analysis::retire::RetirementPermit;
use crate::base_db::{InputTransaction, InputView, Inputs, LoaderIo};
use crate::project::model::ProjectModel;
use crate::resolution::sdk::SdkModel;

/// Which preparation a build gathers.
///
/// Project and import-surface preparation are separate
/// jobs because they publish different things: a project build publishes the
/// project table and its completeness claim, an import-surface build publishes
/// the anchored closure and the SDK/package surface and claims nothing about the
/// project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BuildKind {
    /// The whole project table
    /// ([`ProjectLoader::load_project_with_resources`]), with the anchor closure
    /// gathered first.
    Project,
    /// The anchored import closure plus the SDK/package surface
    /// ([`ProjectLoader::load_import_surface`]).
    ImportSurface,
    /// The same SDK/package load started by startup, without consuming a
    /// foreground anchor's once-per-revision import top-up allowance.
    StartupImportSurface,
}

/// The host state one build reads, captured on the state-owner thread.
///
/// Everything here is `Arc`-shared with the host, so the capture costs
/// refcounts — never a copy of the project, the SDK or the input store — and the
/// loader built from it is `Send`.
pub struct BuildInputs {
    io: Arc<dyn LoaderIo>,
    project: Arc<ProjectModel>,
    sdk: Arc<SdkModel>,
    documents: Arc<dyn InputView + Send + Sync>,
    declarations: Arc<Inputs>,
    budget: LoadBudget,
    batch: BatchBudget,
}

impl BuildInputs {
    /// Capture one build's inputs. Seven fields is the whole list; a builder
    /// would only spell the same names a second time.
    pub(crate) fn new(
        io: Arc<dyn LoaderIo>,
        project: Arc<ProjectModel>,
        sdk: Arc<SdkModel>,
        documents: Arc<dyn InputView + Send + Sync>,
        declarations: Arc<Inputs>,
        budget: LoadBudget,
        batch: BatchBudget,
    ) -> BuildInputs {
        BuildInputs {
            io,
            project,
            sdk,
            documents,
            declarations,
            budget,
            batch,
        }
    }
}

/// One build: the host inputs it reads, and what it was asked to gather.
///
/// A plan is a value: it can be built, handed to a thread and dropped without
/// touching the host.
pub struct BuildPlan {
    inputs: BuildInputs,
    kind: BuildKind,
    /// The paths the anchored first step gathers, in deterministic order: the
    /// declaring files the coalesced requests are about.
    seeds: Vec<PathBuf>,
    /// The open-document paths the project walk plans from.
    open: Vec<PathBuf>,
    /// The dependency epoch the plan was taken at. A publication may only write
    /// a path whose epoch has not moved past this.
    base_epoch: Epoch,
    cancel: Arc<AtomicBool>,
    retirement: RetirementPermit,
}

impl BuildPlan {
    /// Assemble a plan. The host owns the capture
    /// ([`AnalysisHost::background_build_plan`](crate::analysis::host::AnalysisHost::background_build_plan));
    /// the shape is here so this module owns what a build reads.
    pub(super) fn new(
        inputs: BuildInputs,
        kind: BuildKind,
        seeds: Vec<PathBuf>,
        open: Vec<PathBuf>,
        base_epoch: Epoch,
        retirement: RetirementPermit,
    ) -> BuildPlan {
        BuildPlan {
            inputs,
            kind,
            seeds,
            open,
            base_epoch,
            cancel: Arc::new(AtomicBool::new(false)),
            retirement,
        }
    }

    /// The kind of preparation this plan gathers.
    pub fn kind(&self) -> BuildKind {
        self.kind
    }
}

/// What one build gathered, ready to be published on the state owner.
pub struct BuildOutcome {
    pub kind: BuildKind,
    pub transaction: InputTransaction,
    pub result: BuildResult,
    /// The project and SDK the plan was taken from, held by identity: the host
    /// discards the outcome when either was replaced while the build ran.
    pub project: Arc<ProjectModel>,
    pub sdk: Arc<SdkModel>,
    /// [`BuildPlan::base_epoch`], carried to the publication.
    pub base_epoch: Epoch,
    pub(super) retirement: RetirementPermit,
}

/// The load a build ran, by kind.
pub enum BuildResult {
    /// A whole-project load: the report a publication records as its generation
    /// and completeness claim.
    Project(ProjectLoad),
    /// An import-surface load: SDK/package inputs, no completeness claim.
    ImportSurface(LoadReport),
}

/// Why a background build ended with no outcome to publish.
///
/// A failure is a **terminal** state of a build, never one of "still running":
/// the state owner that could not tell the two apart kept the session's one
/// preparation slot occupied forever, so a single worker panic cost the session
/// every prepared capability it had. The two shapes are the two ways a worker
/// can end without reporting an outcome, and both are failures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildFailure {
    /// The worker completed its reads, but publication could not obtain the
    /// reclamation capacity reserved for it.
    AdmissionRefused {
        error: crate::analysis::host::GenerationPublishError,
    },
    /// The worker's load panicked. `message` is the panic payload's text when
    /// it was a string, or a description of what else it was.
    Panicked { message: String },
    /// The worker ended without reporting anything at all: the channel is
    /// disconnected and empty, so there is neither an outcome nor panic text.
    /// This is the shape the pre-container worker produced with a bare panic
    /// (the sender was dropped mid-unwind), and it stays a failure for the same
    /// reason: whatever else it is, it is not a build that is still reading.
    Vanished,
}

/// What one non-blocking poll of a [`BackgroundBuild`] found.
pub enum BuildSettlement {
    /// The worker is still reading: nothing to publish and nothing to answer.
    Running,
    /// The worker finished and produced the outcome this build was for.
    Finished(Box<BuildOutcome>),
    /// The worker ended without an outcome: the build failed and nothing will
    /// ever be published from it. Its waiters must be answered rather than left
    /// parked on a build that no longer exists.
    Failed(BuildFailure),
}

impl std::fmt::Debug for BuildSettlement {
    /// Written by hand, like [`BackgroundBuild`]'s: an outcome is a whole load's
    /// transaction and does not implement `Debug` itself, and a settlement only
    /// needs to say which of the three shapes it is.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BuildSettlement::Running => formatter.write_str("Running"),
            BuildSettlement::Finished(_) => formatter.write_str("Finished(..)"),
            BuildSettlement::Failed(failure) => {
                formatter.debug_tuple("Failed").field(failure).finish()
            }
        }
    }
}

/// What the worker thread sends back: its outcome, or why it has none.
///
/// The failure is carried through the channel rather than inferred from the
/// sender's drop alone so the panic's own text reaches the session's report;
/// the drop is still handled, because a worker that ends *without* reaching the
/// send is a failure too ([`BuildFailure::Vanished`]).
enum WorkerReport {
    Outcome(Box<BuildOutcome>),
    Failed(BuildFailure),
}

impl std::fmt::Debug for WorkerReport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkerReport::Outcome(_) => formatter.write_str("Outcome(..)"),
            WorkerReport::Failed(failure) => {
                formatter.debug_tuple("Failed").field(failure).finish()
            }
        }
    }
}

/// A project build running on its own thread.
///
/// The worker is fire-and-forget: dropping the handle cancels the build (so a
/// loader that has lost its last waiter stops reading) and **does not join**,
/// because the state owner must never block on IO — not even at shutdown. The
/// worker touches nothing the host owns; it only sends its report, and a send
/// whose receiver is gone is dropped.
///
/// # The panic container
///
/// [`spawn`](Self::spawn) wraps the worker body in
/// [`catch_unwind`](std::panic::catch_unwind): this is the crate's only
/// execution path that runs a load off the state owner, and before the
/// container a panic in it unwound past the send, leaving a channel that was
/// both empty and disconnected. The state owner read that as "still running"
/// forever. The container wraps **only** `run` — the worker owns
/// no host state — so a caught panic leaves the published generation exactly as
/// it was, and the failure below is the whole fault.
pub struct BackgroundBuild {
    kind: BuildKind,
    cancel: Arc<AtomicBool>,
    reports: Receiver<WorkerReport>,
    worker: thread::JoinHandle<()>,
}

impl BackgroundBuild {
    /// Start `plan` on a worker thread.
    pub fn spawn(plan: BuildPlan) -> BackgroundBuild {
        let kind = plan.kind;
        let cancel = Arc::clone(&plan.cancel);
        let (sender, reports) = unbounded();
        let worker = thread::spawn(move || {
            let report = contained_outcome(move || run(plan));
            // A closed receiver means the state owner dropped the handle
            // (shutdown, or the build was abandoned): the report is discarded.
            let _ = sender.send(report);
        });
        BackgroundBuild {
            kind,
            cancel,
            reports,
            worker,
        }
    }

    /// The kind of preparation this build is gathering.
    pub fn kind(&self) -> BuildKind {
        self.kind
    }

    /// The worker's report, when it has one; `Running` while it reads.
    ///
    /// A `try_recv` rather than a blocking receive: the state owner polls the
    /// build beside its other self-owned waits, and a build that is still
    /// reading must never hold the loop.
    pub fn try_settle(&self) -> BuildSettlement {
        match self.reports.try_recv() {
            Ok(WorkerReport::Outcome(outcome)) => BuildSettlement::Finished(outcome),
            Ok(WorkerReport::Failed(failure)) => BuildSettlement::Failed(failure),
            Err(TryRecvError::Empty) => {
                // The worker can end between the poll above and this check, so
                // a finished thread is not on its own evidence of a failure:
                // a worker that sent its report before exiting has that report
                // in the channel by the time this flag is set, and it must
                // never be read as a failed build.
                if !self.worker.is_finished() {
                    return BuildSettlement::Running;
                }
                match self.reports.try_recv() {
                    Ok(WorkerReport::Outcome(outcome)) => BuildSettlement::Finished(outcome),
                    Ok(WorkerReport::Failed(failure)) => BuildSettlement::Failed(failure),
                    // Empty (the worker sent nothing) or disconnected: the
                    // worker is gone and no report is coming.
                    Err(_) => BuildSettlement::Failed(BuildFailure::Vanished),
                }
            }
            Err(TryRecvError::Disconnected) => BuildSettlement::Failed(BuildFailure::Vanished),
        }
    }

    /// Whether the worker has settled: a non-consuming poll, so the loop can
    /// decide to take the settle step without stealing the report from it.
    ///
    /// A worker that ended is settled whatever it ended with — the report in
    /// the channel, or nothing at all. "Ended with nothing" is exactly the
    /// state the old `!reports.is_empty()` read as "still running", which is
    /// how one panicked worker used to cost the session every prepared
    /// capability it had.
    pub fn is_settled(&self) -> bool {
        !self.reports.is_empty() || self.worker.is_finished()
    }

    /// Ask the build to stop at its next checkpoint. Idempotent.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// Whether this build has been asked to stop.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }
}

impl std::fmt::Debug for BackgroundBuild {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BackgroundBuild")
            .field("kind", &self.kind)
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl Drop for BackgroundBuild {
    /// Cancelling on drop is the default because the owner drops the handle
    /// exactly when it no longer waits for the outcome: shutdown, or a demand
    /// that was abandoned. The worker stops at its next checkpoint and its send
    /// finds no receiver.
    fn drop(&mut self) {
        self.cancel();
    }
}

/// The worker body: one loader, one kind of load, one finished outcome.
fn run(plan: BuildPlan) -> BuildOutcome {
    let BuildPlan {
        inputs,
        kind,
        seeds,
        open,
        base_epoch,
        cancel,
        retirement,
    } = plan;
    let BuildInputs {
        io,
        project,
        sdk,
        documents,
        declarations,
        budget,
        batch,
    } = inputs;
    // The owned loader is `Send` (pinned by
    // `analysis::loader::tests::an_owned_loader_can_cross_to_a_thread`), which
    // is what lets the whole walk happen on this thread.
    let mut loader = ProjectLoader::owned(io, Arc::clone(&project), Arc::clone(&sdk))
        .with_owned_documents(documents)
        .with_owned_declarations(declarations)
        .with_budget(budget)
        .with_batch(batch)
        .with_owned_cancellation(Arc::new(move || cancel.load(Ordering::SeqCst)));
    let result = match kind {
        BuildKind::Project => {
            // The anchored closure first, exactly like the synchronous attempt:
            // the file an answer is about is in the table before the
            // whole-project walk can spend the budget.
            if !seeds.is_empty() {
                loader.load_reachable(&seeds);
            }
            BuildResult::Project(loader.load_project_with_resources(&open))
        }
        BuildKind::ImportSurface | BuildKind::StartupImportSurface => {
            if !seeds.is_empty() {
                loader.load_reachable(&seeds);
            }
            BuildResult::ImportSurface(loader.load_import_surface())
        }
    };
    BuildOutcome {
        kind,
        transaction: loader.transaction(),
        result,
        project,
        sdk,
        base_epoch,
        retirement,
    }
}

/// One worker body under the panic container: the outcome, or the failure that
/// explains why there is none.
///
/// [`catch_unwind`](std::panic::catch_unwind) is asserted over a body that owns
/// every input it touches and shares no state with the host, so catching its
/// panic cannot leave a half-updated value for the state owner to read: the
/// only fault is the missing outcome, and the failure names it.
fn contained_outcome(body: impl FnOnce() -> BuildOutcome) -> WorkerReport {
    match catch_unwind(AssertUnwindSafe(body)) {
        Ok(outcome) => WorkerReport::Outcome(Box::new(outcome)),
        Err(payload) => WorkerReport::Failed(BuildFailure::Panicked {
            message: panic_message(payload),
        }),
    }
}

/// The text of one caught panic, for the failure the session reports.
///
/// [`catch_unwind`](std::panic::catch_unwind) hands back whatever the panic was
/// raised with. The two shapes a `panic!` produces are the only ones this code
/// can describe faithfully; anything else is reported as itself rather than
/// guessed at.
fn panic_message(payload: Box<dyn Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&'static str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "the panic carried no string payload".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A worker that ends **without reporting** is a failed build, not a build
    /// that is still running: the channel is empty and disconnected, which is
    /// the shape the pre-container worker left behind on a bare panic and the
    /// one `is_settled`/`try_settle` must classify as terminal.
    #[test]
    fn a_worker_that_reports_nothing_is_a_failed_build() {
        let (sender, reports) = unbounded::<WorkerReport>();
        let worker = thread::spawn(move || {
            drop(sender);
        });
        let build = BackgroundBuild {
            kind: BuildKind::Project,
            cancel: Arc::new(AtomicBool::new(false)),
            reports,
            worker,
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while !build.is_settled() {
            assert!(
                std::time::Instant::now() < deadline,
                "a worker that returned is settled"
            );
            std::thread::yield_now();
        }
        match build.try_settle() {
            BuildSettlement::Failed(BuildFailure::Vanished) => {}
            other => panic!("a worker that reported nothing is a failed build: {other:?}"),
        }
        // Settlement is a terminal state: the second poll of a failed build is
        // still that failure, never `Running`.
        assert!(matches!(
            build.try_settle(),
            BuildSettlement::Failed(BuildFailure::Vanished)
        ));
    }

    /// The panic container turns one panicking load into a failure the session
    /// can report, and the panic's own text travels with it.
    #[test]
    fn a_panicking_body_is_reported_as_a_failed_build() {
        match contained_outcome(|| panic!("the injected loader panic")) {
            WorkerReport::Failed(BuildFailure::Panicked { message }) => {
                assert_eq!(message, "the injected loader panic");
            }
            other => panic!("a panicking body is a failed build: {other:?}"),
        }
    }

    #[test]
    fn the_panic_payload_becomes_the_failure_text() {
        let payload: Box<dyn Any + Send> = Box::new("the injected loader panic");
        assert_eq!(panic_message(payload), "the injected loader panic");
        let payload: Box<dyn Any + Send> = Box::new("the owned load panicked".to_string());
        assert_eq!(panic_message(payload), "the owned load panicked");
        let payload: Box<dyn Any + Send> = Box::new(7u8);
        assert_eq!(
            panic_message(payload),
            "the panic carried no string payload"
        );
    }
}
