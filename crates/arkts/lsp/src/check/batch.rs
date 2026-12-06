//! Bounded-parallel execution of one schedule group (architecture §13).
//!
//! [`crate::check::schedule`] answers *what* to check and in which order; this
//! module answers *how*: one group at a time, with the group's targets checked
//! on up to the session's scheduling bound of worker threads, and every
//! artifact the group produced released when the group completes.
//!
//! # Why the group is the unit of parallelism and not the target
//!
//! Two targets in different groups can depend on each other's group, so a
//! scheduler that ran targets out of group order would be reading a dependency
//! before the group it belongs to was released. Groups therefore run **in
//! order**, one after another, and parallelism lives strictly *inside* a
//! group: an SCC's members depend on each other, so nothing inside a group can
//! be ordered against anything else inside it, and they are exactly the
//! targets that may be checked at the same time.
//!
//! # The bound, and what is guaranteed about it
//!
//! Three things here are structural — true by construction rather than by
//! scheduling, and therefore the things a test can hold this module to:
//!
//! * **The bound is never exceeded.** A group spawns `min(bound, group size)`
//!   workers and no more; each occupies its slot once and checks at most one
//!   target at a time. Neither the number of workers that check something nor
//!   the in-flight high-water mark can pass `bound`.
//! * **Every worker of a group at least as wide as its worker set checks at
//!   least one target.** Each worker's *first* target is its own index, claimed
//!   without touching the shared queue, and the queue the workers then draw from
//!   starts after that first slice; no worker can be starved by a faster
//!   sibling, whatever the OS does with the threads.
//! * **The group is checked at its full width.** Each worker occupies its slot
//!   and then rendezvouses with the whole set ([`WorkerSetGate`]) *before* it
//!   claims the group's first target: the gate opens only once every worker of
//!   the set has arrived, so `min(bound, group size)` workers are in flight at
//!   the same instant by construction and not by the OS's cooperation.
//!   [`GroupOutcome::joined`] reports the width the gate released, which is
//!   therefore the same structural number `max_in_flight` reaches.
//! * **Every target is claimed exactly once.** Indices `0..workers` are claimed
//!   by their own worker, and every later ticket comes from one atomic counter.
//!
//! # Cancellation
//!
//! The group observes the run's [`CancelToken`] at three checkpoints: before it
//! opens (nothing is claimed and the whole group is
//! [`abandoned`](GroupOutcome::abandoned)), before each target is claimed (the
//! workers drain the queue and stop), and inside one claimed target's
//! diagnosis — the diagnostic pipeline reads the same token at its **stage**
//! boundaries, so a stop that arrives while one file is being checked is
//! answered between stages instead of after the whole file. The first two are
//! read through [`GroupWorkspace::cancelled`], so "a run with no token is never
//! cancelled" has one implementation; the third reads the token through the
//! snapshot the session stamped with that same flag
//! ([`crate::analysis::check::diagnostics`]).
//!
//! A target whose own pass was stopped is [`TargetAnswer::Cancelled`], which
//! the group turns into an **unclaimed** slot rather than a checked or
//! unreadable one: the file may have been perfectly readable, and the pass did
//! not finish, so neither "clean" nor "unreadable" is honest. Every slot says
//! which fact holds ([`SlotOutcome`]), so
//! [`GroupOutcome::retained`] and [`GroupOutcome::abandoned`] partition the
//! group *and* a partially-cancelled group still separates its claimed
//! unreadable targets from the targets nobody asked about. The session turns
//! an unclaimed slot into cancellation, never into a clean answer.
//!
//! # What a group releases
//!
//! [`GroupWorkspace`] is the ownership boundary §13 asks for. It is created
//! when its group starts, it owns the group's targets and every per-target
//! answer the group produced, and it is dropped — counted by
//! [`CheckSession::released_groups`](crate::check::CheckSession::released_groups)
//! — the moment the group is flushed into the report. Nothing
//! analysis-derived outlives it: `check_diagnostics` builds the CST, the bound
//! scope, the ItemTree and the DefMap for one target inside
//! [`GroupWorkspace::target_diagnostics`] and drops them before the answer is
//! stored, so what crosses the group boundary is a
//! [`CheckDiagnostic`] — a path, a line, a column, an offset, a severity, a
//! code and a message — and never a body or an inference.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::analysis::check::{CheckProfile, diagnostics_with_selection};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::cancel::CancelToken;
use crate::check::excerpt::{DiagnosticSpan, SourceExcerpt, position_1based};
use crate::check::observer::{TargetObserver, TargetOutcome};
use crate::check::session::CheckDiagnostic;
use crate::text::LineIndex;
use hapx_project::config::SelectionRequest;

/// The largest worker set a session uses when the caller configures no bound:
/// a batch check is a background CI job, and past a handful of workers the
/// parse-bound work stops scaling while the memory recorded by
/// [`CheckSession::peak_planning_modules`](crate::check::CheckSession::peak_planning_modules)
/// keeps growing.
pub const DEFAULT_PARALLELISM: usize = 8;

/// What one target's diagnosis produced.
///
/// [`Cancelled`](Self::Cancelled) is the third fact a target can carry: the
/// worker claimed it, but the token fired at one of the diagnostic pipeline's
/// stage boundaries (or before the snapshot could answer), so the pass did not
/// finish. It is deliberately **not** `Unreadable` — the snapshot may have been
/// able to answer — and it is not an empty diagnostic list — nothing was
/// concluded. The group turns it into an unclaimed slot, which is the same
/// fact the run-level checkpoint records for a target it never reached.
#[derive(Debug)]
enum TargetAnswer {
    /// The snapshot answered, possibly with an empty list (clean). The list is
    /// shared with the slot and the observation event, so a target's
    /// diagnostics are copied at most once (into the report).
    Checked(Arc<Vec<CheckDiagnostic>>),
    /// The snapshot could not answer: no text or no parse config.
    Unreadable,
    /// The token stopped the pass before it finished.
    Cancelled,
}

/// What one group's workers hand back: the ticket they drew, the worker that
/// drew it, and **the answer for a target that was claimed**. A
/// [`TargetAnswer::Cancelled`] is never stored: the ticket is given back, so
/// the slot stays [`SlotOutcome::Unclaimed`] and the target reads as
/// cancellation, never as a read failure.
type Collected = Vec<(usize, usize, TargetAnswer)>;

/// How the worker threads of a group are started.
///
/// Production always uses [`Threads`](Self::Threads): the OS is the only
/// authority on whether a worker can be created, and its error is what the run
/// reports. The seam exists so the failure path — an exhausted process refusing
/// a thread — is reachable in a unit test deterministically, without moving
/// `RLIMIT_NPROC` for the whole test process or exhausting the machine. The
/// test-only variant is compiled out of every non-test build, so no caller can
/// turn spawning off.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) enum WorkerSpawn {
    /// Start each worker with `Builder::spawn_scoped`, as production does.
    #[default]
    Threads,
    /// Start the first `after` workers, then refuse the next spawn exactly as
    /// an OS out of threads would. Test-only.
    #[cfg(test)]
    RefuseAfter(usize),
}

impl WorkerSpawn {
    /// The error a refused spawn reports, in the wording the run's report and
    /// its stderr warning carry. The seam produces the same error shape as the
    /// OS path so the test exercises the real failure handling. Test-only: the
    /// production build has no refusing variant to reach this from.
    #[cfg(test)]
    fn refused() -> std::io::Error {
        std::io::Error::other("the worker spawn was refused")
    }
}

/// The hard ceiling on the scheduling bound, and therefore on the number of
/// worker threads one group may start.
///
/// [`DEFAULT_PARALLELISM`] is the default; this is the limit an explicit
/// `--max-parallel` is clamped to before the run uses it **or reports it**.
/// `64` is chosen deliberately:
///
/// * The width a group can use is bounded by the group size (the largest legal
///   group is one import cycle, i.e. one target per file), and each worker
///   holds one target's state while it runs. The group size, not the flag, is
///   the natural cap; the ceiling keeps the resource cost of a wide group
///   bounded.
/// * Every worker is an OS thread with a reserved stack. Without a ceiling, a
///   legal cycle of `n` files asks the OS for `n` threads, which is exactly the
///   condition — `RLIMIT_NPROC`, address-space pressure — under which
///   `spawn_scoped` starts failing. A ceiling turns "the process may die with
///   `n` threads" into "a wide group runs at 64", and it keeps the spawn
///   failure path a bounded edge rather than the normal case.
/// * 64 is the **largest group width the scheduling audit observed**, not a
///   measured performance saturation point: a 64-file cycle ran at 64 in
///   flight, while `512` and `100000` requested the same 64 because the group
///   width capped the run. The table therefore shows a resource ceiling at the
///   observed maximum usable width; it does not claim that fewer or more
///   workers would be faster. Choosing that width keeps the clamp a no-op for
///   every bound the scheduler was observed to use, and a bound only for the
///   requests above it.
///
/// A value above this is clamped, not rejected: the bound is a resource
/// policy, and a caller asking for more than the ceiling still wants a
/// complete report.
pub const MAX_PARALLELISM: usize = 64;

/// The scheduling bound a session uses when the caller configures none: the
/// machine's available parallelism, capped at [`DEFAULT_PARALLELISM`].
pub fn default_parallelism() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(DEFAULT_PARALLELISM)
}

/// A configured bound, with the degenerate `0` read as "one target at a time"
/// rather than as "no target at all", and every value above
/// [`MAX_PARALLELISM`] read as the ceiling.
///
/// The clamped value is what
/// [`CheckSession::parallelism`](crate::check::CheckSession::parallelism)
/// reports and what the run uses, so a caller that asks for `100000` is never
/// told `100000`:
/// [`max_in_flight`](crate::check::CheckSession::max_in_flight) is bounded by
/// the same number rather than by the request.
pub fn normalize_bound(bound: usize) -> usize {
    bound.clamp(1, MAX_PARALLELISM)
}

/// The rendezvous every worker of a group passes through before it claims a
/// target: the gate that makes the group's width a fact of this module rather
/// than a hope about the scheduler.
///
/// A worker **arrives** (one atomic increment) and then waits for the whole set
/// to arrive. The arrival that completes the set opens the gate, and every
/// worker the open gate releases counts itself as joined, so
/// [`joined`](Self::joined) is the width the gate really released: `width` for
/// every worker set whose threads run at all, and `0` for a build in which the
/// rendezvous call does not run. The number is produced by the rendezvous, so it
/// cannot report a width nothing ever observed — and because the gate holds the
/// first target until the set is complete, the width it reports is the width the
/// group was really checked at.
///
/// # Why waiting here cannot wedge a group
///
/// The wait has exactly two escapes, [`abandon`](Self::abandon) and the unwind
/// guard [`GateGuard`], and neither is a scheduling timeout: a wait measured in
/// spins or microseconds makes the released width depend on how loaded the
/// machine is, which is the flake this gate replaces.
///
/// * The **spawning thread** abandons the gate when the OS refuses to create one
///   of the set, so the workers that did arrive are released instead of waiting
///   for a sibling that will never exist; the spawn failure is then reported the
///   way `Scope::spawn` reported it.
/// * Every worker holds a [`GateGuard`] from before it can do anything that
///   might unwind until it has arrived. A worker that leaves the group before
///   the gate opened — panicking, or returning early — drops its guard, which
///   abandons the gate and releases its siblings. Nothing between the spawn and
///   the arrival can fail today (two infallible atomic operations), but that is
///   a property of two lines rather than a guarantee, and a spin cannot tell a
///   worker that unwound from one that is merely slow: without the guard the
///   waiters spin forever and `std::thread::scope` never returns.
///
/// A worker the OS accepts but never runs cannot wedge a group that would
/// otherwise finish: `std::thread::scope` joins every thread it spawned before
/// it returns, so such a run never completes with or without this gate.
pub(crate) struct WorkerSetGate {
    /// The number of workers in the set.
    width: usize,
    /// How many workers have arrived.
    arrived: AtomicUsize,
    /// Set once the whole set has arrived.
    open: AtomicBool,
    /// Set when the set will never be complete: a thread the OS refused to
    /// create, or a worker that left before it arrived.
    abandoned: AtomicBool,
    /// How many workers the gate released with the whole set present.
    joined: AtomicUsize,
}

impl WorkerSetGate {
    pub(crate) fn new(width: usize) -> WorkerSetGate {
        WorkerSetGate {
            width,
            arrived: AtomicUsize::new(0),
            open: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
            joined: AtomicUsize::new(0),
        }
    }

    /// Whether the whole set has arrived. The gate never closes again.
    fn is_open(&self) -> bool {
        self.open.load(Ordering::SeqCst)
    }

    /// Hand out one worker's guard.
    ///
    /// The pool hands it out before the worker starts and moves it into the
    /// worker, so the window it covers begins at the spawn (see
    /// [`GroupWorkspace::run`]); the worker keeps it until it is done. Dropping
    /// the guard while the gate is still closed means the worker left the group
    /// without arriving, and the guard releases the workers waiting for it.
    pub(crate) fn guard(&self) -> GateGuard<'_> {
        GateGuard { gate: self }
    }

    /// Arrive at the gate and wait for the whole worker set.
    pub(crate) fn join(&self) {
        if self.arrived.fetch_add(1, Ordering::SeqCst) + 1 >= self.width {
            // This arrival completes the set: every worker of the group is in
            // flight at this instant, which is what opens the gate.
            self.open.store(true, Ordering::SeqCst);
        } else {
            while !self.is_open() && !self.abandoned.load(Ordering::SeqCst) {
                std::thread::yield_now();
            }
        }
        if self.is_open() {
            self.joined.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Release the workers that arrived, because the set will never be complete:
    /// the OS refused to create one of its threads, or a worker left before it
    /// arrived (see [`GateGuard`]).
    pub(crate) fn abandon(&self) {
        self.abandoned.store(true, Ordering::SeqCst);
    }

    /// How many workers the gate released having arrived with the whole set.
    pub(crate) fn joined(&self) -> usize {
        self.joined.load(Ordering::SeqCst)
    }

    /// Whether the gate was ever abandoned. The pins in this module read it; the
    /// pool decides from the arrival itself, not from this flag.
    #[cfg(test)]
    pub(crate) fn is_abandoned(&self) -> bool {
        self.abandoned.load(Ordering::SeqCst)
    }
}

/// One worker's hold on the group's gate.
///
/// The guard is the gate's answer to a worker that never arrives: while the gate
/// is closed, dropping it means the worker left the group without completing the
/// set, and the guard abandons the gate so the workers already waiting for that
/// sibling are released instead of spinning forever. Dropping it after the gate
/// opened is a no-op — the width it released is a fact that already happened.
pub(crate) struct GateGuard<'a> {
    gate: &'a WorkerSetGate,
}

impl Drop for GateGuard<'_> {
    fn drop(&mut self) {
        if !self.gate.is_open() {
            self.gate.abandon();
        }
    }
}

/// What one target of a group turned into.
///
/// A slot is exactly one of three facts, and they are kept apart because the
/// report counts them differently: a target nobody ever asked about
/// (cancellation, including a target whose own diagnosis was stopped) is not a
/// target the snapshot could not answer (a read failure), and neither is a
/// target that was checked and found clean. An `Option` cannot carry that
/// difference — `None` would stand for both "unreadable" and "never claimed" at
/// once — so the state is a closed enum and every consumer can attribute each
/// slot on its own.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SlotOutcome {
    /// The run's token stopped the group before this target was claimed, or
    /// stopped the target's own diagnosis before it finished: nothing produced
    /// an answer for it. Counted as cancellation, never as clean and never as
    /// unreadable.
    Unclaimed,
    /// The target was claimed and the snapshot could not answer for it: no
    /// published text or no parse config. A read failure that really happened,
    /// not a cancellation.
    Unreadable,
    /// The target was claimed and the snapshot answered with its diagnostics
    /// (an empty list is a checked target that is clean). The batch is an
    /// `Arc` so the observation event and the slot share it without copying.
    Checked(Arc<Vec<CheckDiagnostic>>),
}

impl SlotOutcome {
    /// The slot a target's answer becomes: diagnostics are a checked target,
    /// `Unreadable` a read failure, and a cancelled pass an unclaimed slot —
    /// the target's partial work is not an answer.
    fn of(answer: TargetAnswer) -> SlotOutcome {
        match answer {
            TargetAnswer::Checked(found) => SlotOutcome::Checked(found),
            TargetAnswer::Unreadable => SlotOutcome::Unreadable,
            TargetAnswer::Cancelled => SlotOutcome::Unclaimed,
        }
    }
}

/// What one group's workers produced.
pub(crate) struct GroupOutcome {
    /// One slot per target of the group, in the group's own path order, each
    /// carrying exactly which fact holds for that target: [`SlotOutcome::Unclaimed`]
    /// for a target the group's cancellation token stopped the run from
    /// claiming (or stopped the target's own diagnosis before it finished), or
    /// one a missing worker never attempted after a spawn failure,
    /// [`SlotOutcome::Unreadable`] for a claimed target the snapshot could not
    /// answer, and [`SlotOutcome::Checked`] for a claimed target's
    /// diagnostics.
    ///
    /// The states are per target on purpose: a group can be cancelled part-way,
    /// and then "I asked and could not read it" (an earlier slot) must still be
    /// separable from "I never finished asking" (a later slot). A spawn
    /// failure is a third case of the same partition — "no worker ever asked" —
    /// and [`spawn_failure`](Self::spawn_failure) is what tells the session
    /// which of the two an unclaimed slot means.
    /// [`abandoned`](Self::abandoned) and [`retained`](Self::retained) remain
    /// the group-level partition — `retained + abandoned == group size`, and
    /// `abandoned` is exactly the number of `Unclaimed` slots — but the session
    /// reads the slots to decide what each target was.
    pub(crate) results: Vec<SlotOutcome>,
    /// The high-water mark of targets this group had in flight at once.
    pub(crate) peak_in_flight: usize,
    /// How many distinct workers checked at least one target of this group.
    pub(crate) workers: usize,
    /// How many workers the group's rendezvous released with the whole worker
    /// set present, before the group's first target was claimed.
    ///
    /// `workers` for every group that spawned a worker set — the arrival that
    /// completes the set is what opens the gate, so no worker can be released
    /// early and none can be left behind — and `0` when no gate ran at all (a
    /// one-target group, the bound pinned to one, or a build in which the
    /// rendezvous call was removed).
    pub(crate) joined: usize,
    /// How many per-target answers the workspace held at once.
    pub(crate) retained: usize,
    /// Targets whose answer the group did not produce: never claimed, or
    /// claimed and stopped inside the target's own diagnosis. Zero for an
    /// uncancelled group, and `retained + abandoned == group size` always: a
    /// target either produced an answer or it did not.
    pub(crate) abandoned: usize,
    /// Why the group's worker set could not be started, if a spawn failed.
    ///
    /// `None` for every group whose set started. A failure leaves the targets
    /// the missing workers would have claimed [`SlotOutcome::Unclaimed`], and
    /// this field is what tells the session that those slots mean "never
    /// attempted" rather than "cancelled".
    pub(crate) spawn_failure: Option<String>,
}

/// One group's ownership scope: its targets, its workers and their answers.
///
/// Dropping the workspace is the release §13 asks for, and it is counted by
/// `releases` so that a caller can observe it rather than take it on faith.
pub(crate) struct GroupWorkspace<'a> {
    snapshot: &'a AnalysisSnapshot,
    root: &'a Path,
    profile: CheckProfile,
    /// The engineering selection (product/target/build mode) every target's
    /// API-applicability context reads; default for the LSP and test paths.
    selection: SelectionRequest,
    /// The group's targets, in path order.
    targets: Vec<PathBuf>,
    /// The run's cancellation flag. `None` is the run that cannot be
    /// cancelled: every checkpoint is then a no-op and the group checks every
    /// target, which is what a session built without
    /// [`with_cancellation`](crate::check::CheckSession::with_cancellation)
    /// does.
    cancel: Option<&'a CancelToken>,
    releases: &'a AtomicUsize,
    /// How the group's workers are started. Production is
    /// [`WorkerSpawn::Threads`]; the seam makes the OS's refusal testable.
    spawn: WorkerSpawn,
    /// The per-target completion seam, when a presentation is
    /// attached. Workers send one lightweight event here after a target's
    /// diagnosis returns and before its answer enters the result buffer; the
    /// sender is a bounded channel and holds no lock. `None` is the unchanged
    /// path: no event, no clone.
    observer: Option<&'a TargetObserver>,
}

impl<'a> GroupWorkspace<'a> {
    /// Open the workspace for one group.
    pub(crate) fn new(
        snapshot: &'a AnalysisSnapshot,
        root: &'a Path,
        profile: CheckProfile,
        targets: Vec<PathBuf>,
        cancel: Option<&'a CancelToken>,
        releases: &'a AtomicUsize,
        spawn: WorkerSpawn,
    ) -> GroupWorkspace<'a> {
        GroupWorkspace {
            snapshot,
            root,
            profile,
            selection: SelectionRequest::default(),
            targets,
            cancel,
            releases,
            spawn,
            observer: None,
        }
    }

    /// Use an explicit engineering selection for the API-applicability stage
    /// the default is the project's default selection.
    pub(crate) fn with_selection(mut self, selection: SelectionRequest) -> GroupWorkspace<'a> {
        self.selection = selection;
        self
    }

    /// Attach the per-target completion seam for this group.
    ///
    /// `None` is the unchanged path: no event, no clone, no coordinator. The
    /// session builds the handle once per run and borrows it into every group;
    /// a worker only sends through it and never formats.
    pub(crate) fn with_observer(
        mut self,
        observer: Option<&'a TargetObserver>,
    ) -> GroupWorkspace<'a> {
        self.observer = observer;
        self
    }

    /// Whether the run was cancelled at this checkpoint.
    ///
    /// One function so the "a run with no token is never cancelled" rule has
    /// exactly one implementation; every checkpoint in this module calls it.
    fn cancelled(&self) -> bool {
        self.cancel.is_some_and(CancelToken::is_cancelled)
    }

    /// Check every target of the group, on at most `bound` workers at once.
    pub(crate) fn run(&self, bound: usize) -> GroupOutcome {
        let count = self.targets.len();
        // The group-level checkpoint: a group cancelled before it opens checks
        // nothing at all, and says so by leaving every slot unclaimed rather
        // than by reporting zero diagnostics for each target.
        if self.cancelled() {
            return GroupOutcome {
                results: (0..count).map(|_| SlotOutcome::Unclaimed).collect(),
                peak_in_flight: 0,
                workers: 0,
                joined: 0,
                retained: 0,
                abandoned: count,
                spawn_failure: None,
            };
        }
        let workers = normalize_bound(bound).min(count.max(1));
        if workers <= 1 || count <= 1 {
            return self.run_serial();
        }

        // The queue the workers share after their first slice: each worker
        // claims its own first target from its index (see the loop below), and
        // every later ticket comes from this counter, so every target is handed
        // to exactly one worker and the order the tail is drawn in cannot reach
        // the report (the report is sorted on its own key below).
        let next = AtomicUsize::new(workers);
        let in_flight = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let gate = WorkerSetGate::new(workers);
        let results: Mutex<Collected> = Mutex::new(Vec::new());
        // Borrowed explicitly so the `move` worker closure captures the
        // counters by reference and every worker shares one queue, one
        // in-flight counter, one gate and one result buffer.
        let (next, in_flight, peak, gate, results) = (&next, &in_flight, &peak, &gate, &results);

        let mut spawn_failure = None;
        std::thread::scope(|scope| {
            for worker in 0..workers {
                // The guard is handed out *before* the worker starts and moved
                // into it, so the window it covers begins at the spawn. A worker
                // body that forgot to hold it would drop it immediately, which
                // abandons the gate loudly (the rendezvous pins turn red) instead
                // of leaving the hazard silent.
                let guard = gate.guard();
                // `Builder::spawn_scoped` rather than `Scope::spawn` so a thread
                // the OS refuses to create can release the workers that did
                // arrive instead of leaving them waiting at the gate; the error
                // is carried out of the scope and turned into the group's
                // `spawn_failure` term below, never into a panic.
                let body = move || {
                    // Hold the guard for the whole worker: from here to the end
                    // of this closure, leaving the group before the gate opened
                    // — by unwinding or otherwise — releases its waiters.
                    let _guard = guard;
                    // Join the group: the slot is occupied from here until the
                    // group's queue is drained.
                    let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    // Rendezvous with the whole set before the group's first
                    // target is claimed, and be counted as one of the workers
                    // that did. The gate releases nobody until every worker of
                    // the set has arrived, so `joined` is the width the group
                    // was really checked at.
                    gate.join();
                    // The worker's own first target, then the shared tail. The
                    // first slice is what guarantees that every worker of a
                    // group at least as wide as the worker set checks something
                    // — structurally, not because the scheduler happened to
                    // share the queue evenly.
                    let mut index = worker;
                    while index < count {
                        // The per-target checkpoint: a cancelled run stops
                        // claiming targets, so the group's queue drains instead
                        // of being walked to the end. The unclaimed tickets are
                        // what `abandoned` counts below.
                        if self.cancelled() {
                            break;
                        }
                        let answer = self.target_diagnostics(&self.targets[index]);
                        let stopped = matches!(answer, TargetAnswer::Cancelled);
                        // The real completion boundary: one event per claimed
                        // target, after its diagnosis returned and before the
                        // answer takes the result-buffer lock. The worker does
                        // not format or write; the coordinator thread does.
                        self.notify(index, &answer);
                        if !stopped {
                            results
                                .lock()
                                .expect("group result buffer")
                                .push((index, worker, answer));
                        }
                        // A stop inside this target's own diagnosis leaves the
                        // ticket unclaimed: the target is cancellation, not a
                        // read failure, and the worker stops claiming more.
                        if stopped {
                            break;
                        }
                        index = next.fetch_add(1, Ordering::SeqCst);
                    }
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                };
                let spawned = match self.spawn {
                    WorkerSpawn::Threads => std::thread::Builder::new().spawn_scoped(scope, body),
                    #[cfg(test)]
                    WorkerSpawn::RefuseAfter(after) if worker >= after => {
                        // The refused body is dropped with its guard, which
                        // abandons the gate and releases the workers that did
                        // start; the synthetic error then takes the same path
                        // the OS's error takes.
                        drop(body);
                        Err(WorkerSpawn::refused())
                    }
                    #[cfg(test)]
                    WorkerSpawn::RefuseAfter(_) => {
                        std::thread::Builder::new().spawn_scoped(scope, body)
                    }
                };
                if let Err(error) = spawned {
                    // The closure that failed to spawn was dropped with its
                    // guard, which already abandoned the gate; the explicit
                    // release says so where the failure is handled, and is
                    // idempotent.
                    gate.abandon();
                    spawn_failure = Some(error);
                    break;
                }
            }
        });

        let collected = std::mem::take(&mut *results.lock().expect("group result buffer"));
        // The door out of the group: a slot starts `Unclaimed` and only a
        // ticket a worker really claimed overwrites it, so an unclaimed slot
        // can never be mistaken for a claimed one the snapshot could not read.
        let mut ordered: Vec<SlotOutcome> = (0..count).map(|_| SlotOutcome::Unclaimed).collect();
        let mut claimed = 0usize;
        let mut workers_seen: Vec<usize> = Vec::new();
        for (index, worker, answer) in collected {
            // A cancelled answer is never stored, but keeping the match total
            // makes the invariant explicit: it contributes no claim and no
            // worker, and its slot stays `Unclaimed`.
            if matches!(answer, TargetAnswer::Cancelled) {
                continue;
            }
            claimed += 1;
            if let Some(slot) = ordered.get_mut(index) {
                *slot = SlotOutcome::of(answer);
            }
            if !workers_seen.contains(&worker) {
                workers_seen.push(worker);
            }
        }
        // Every ticket in `0..count` is either claimed or left unclaimed by a
        // cancellation — nothing is claimed twice and nothing is lost — so the
        // two counts partition the group, and the per-slot states agree with
        // them. The assertions are the invariant, not checks the caller has to
        // survive.
        debug_assert!(
            claimed <= count,
            "a group never claims more targets than it has"
        );
        debug_assert_eq!(
            ordered
                .iter()
                .filter(|slot| **slot == SlotOutcome::Unclaimed)
                .count(),
            count - claimed,
            "the unclaimed slots are exactly the targets the group abandoned"
        );
        GroupOutcome {
            results: ordered,
            peak_in_flight: peak.load(Ordering::SeqCst),
            workers: workers_seen.len(),
            joined: gate.joined(),
            retained: claimed,
            abandoned: count - claimed,
            spawn_failure: spawn_failure
                .map(|error| format!("worker thread could not be started: {error}")),
        }
    }

    /// The group with the bound pinned to one: the same work, in the group's
    /// own path order, on the calling thread.
    ///
    /// This is not a fallback for a broken pool: a one-target group — by far
    /// the common case, since most modules are not in a cycle — has nothing to
    /// parallelise, and paying for a thread (let alone a worker set) to check
    /// one file would make the schedule slower than the serial walk it
    /// replaces. There is no worker set to rendezvous, so `joined` is zero.
    ///
    /// The checkpoint applies here exactly as it does on the pooled path: the
    /// serial walk claims targets in the group's own order and stops at the
    /// first one the token cancelled, so a cancellation stops the run the same
    /// way whatever the bound is.
    fn run_serial(&self) -> GroupOutcome {
        let mut results: Vec<SlotOutcome> = Vec::with_capacity(self.targets.len());
        for (index, path) in self.targets.iter().enumerate() {
            if self.cancelled() {
                break;
            }
            match self.target_diagnostics(path) {
                // The pass did not finish: the target stays unclaimed, and the
                // tail (including this one) is filled by the resize below.
                TargetAnswer::Cancelled => {
                    self.notify(index, &TargetAnswer::Cancelled);
                    break;
                }
                answer => {
                    self.notify(index, &answer);
                    results.push(SlotOutcome::of(answer));
                }
            }
        }
        let retained = results.len();
        let abandoned = self.targets.len() - retained;
        // The unclaimed tail: the slots the checkpoint stopped the walk before
        // it could fill are `Unclaimed`, not an empty answer.
        results.resize_with(self.targets.len(), || SlotOutcome::Unclaimed);
        GroupOutcome {
            results,
            peak_in_flight: usize::from(retained > 0),
            workers: usize::from(retained > 0),
            joined: 0,
            retained,
            abandoned,
            spawn_failure: None,
        }
    }

    /// Announce one completed target to the attached observer, if any.
    ///
    /// The display path is the same project-root-relative spelling the final
    /// report uses ([`display_path`]). The diagnostic batch is an `Arc` shared
    /// with the slot, so the worker holds no lock, copies no diagnostics and
    /// the final report keeps its copy in the slot.
    fn notify(&self, index: usize, answer: &TargetAnswer) {
        let Some(observer) = self.observer else {
            return;
        };
        let Some(path) = self.targets.get(index) else {
            return;
        };
        let display = display_path(self.root, path);
        match answer {
            TargetAnswer::Checked(found) => {
                observer.target_finished(&display, TargetOutcome::Checked, found);
            }
            TargetAnswer::Unreadable => {
                observer.target_finished(&display, TargetOutcome::Unreadable, &empty_batch());
            }
            TargetAnswer::Cancelled => {
                observer.target_finished(&display, TargetOutcome::Cancelled, &empty_batch());
            }
        }
    }

    /// Every diagnostic of one target, [`Unreadable`](TargetAnswer::Unreadable)
    /// when the snapshot cannot answer for it (no text or no parse config: an
    /// unreadable file, or a budget stop that left the input unpublished), or
    /// [`Cancelled`](TargetAnswer::Cancelled) when the token fired before the
    /// pass finished.
    ///
    /// A `None` is deliberately never reported as an empty diagnostic list:
    /// "I could not read this file" and "this file is clean" must not be the
    /// same answer (`docs/arkts-lsp.md`; gap plan §9.23 three). A cancellation is
    /// neither of those, and it is also not an unreadable target: the snapshot
    /// may have been able to answer, but the run stopped asking. The snapshot's
    /// own reads refuse while the token is set
    /// ([`AnalysisSnapshot::text`](crate::analysis::snapshot::AnalysisSnapshot::text)),
    /// so every refusal below is classified by asking the **same** flag whether
    /// the refusal was a stop or a real read failure.
    ///
    /// Everything this function allocates from the target's text — the CST,
    /// the bound module scope, the ItemTree and the DefMap inside
    /// `check_diagnostics` — is dropped before it returns. What it hands back
    /// is the extracted [`CheckDiagnostic`] list and nothing else.
    fn target_diagnostics(&self, path: &Path) -> TargetAnswer {
        if self.cancelled() {
            return TargetAnswer::Cancelled;
        }
        let Some(file_id) = self.snapshot.file_id_for_path(path) else {
            return self.unreadable_or_cancelled();
        };
        let Some(text) = self.snapshot.text(file_id) else {
            return self.unreadable_or_cancelled();
        };
        if self.snapshot.parse_config(file_id).is_none() {
            return self.unreadable_or_cancelled();
        }
        let index = LineIndex::new(&text);
        let display = display_path(self.root, path);
        let found =
            diagnostics_with_selection(self.snapshot, file_id, self.profile, &self.selection);
        // The pipeline itself returns the empty list when its stage checkpoint
        // fired, so this second read is what distinguishes "stopped" from "a
        // clean file". Both are cheap; only a stop pays it on a normal run.
        if self.cancelled() || self.snapshot.cancelled() {
            return TargetAnswer::Cancelled;
        }
        let mut diagnostics = found
            .into_iter()
            .map(|diagnostic| {
                // The kernel's range is captured here, while the snapshot text
                // and its index are still in hand: the renderer must never
                // re-read a file whose content may already have changed.
                let span = DiagnosticSpan::from_range(&text, &index, diagnostic.range);
                let (line, column) = match span {
                    Some(span) => (span.start.line, span.start.column),
                    // An invalid range degrades to the position the report
                    // has always carried; it never becomes a success or a
                    // panic, and it never yields a guessed source slice.
                    None => position_1based(&text, &index, diagnostic.range.start()),
                };
                CheckDiagnostic {
                    path: display.clone(),
                    line,
                    column,
                    offset: u32::from(diagnostic.range.start()),
                    severity: diagnostic.severity,
                    code: diagnostic.code,
                    message: diagnostic.message,
                    span,
                    excerpt: None,
                }
            })
            .collect::<Vec<_>>();
        // One immutable excerpt table per target, shared by every diagnostic
        // of that target. Overlapping context windows merge, so a hundred
        // diagnostics do not copy a hundred times the same source lines.
        if let Some(excerpt) = SourceExcerpt::build(
            &display,
            &text,
            &index,
            diagnostics.iter().filter_map(|diagnostic| diagnostic.span),
        ) {
            let excerpt = Arc::new(excerpt);
            for diagnostic in &mut diagnostics {
                diagnostic.excerpt = Some(Arc::clone(&excerpt));
            }
        }
        TargetAnswer::Checked(Arc::new(diagnostics))
    }

    /// The answer a failed snapshot read becomes: a cancellation when the flag
    /// is set, a read failure otherwise.
    fn unreadable_or_cancelled(&self) -> TargetAnswer {
        if self.cancelled() || self.snapshot.cancelled() {
            TargetAnswer::Cancelled
        } else {
            TargetAnswer::Unreadable
        }
    }
}

impl Drop for GroupWorkspace<'_> {
    fn drop(&mut self) {
        self.releases.fetch_add(1, Ordering::SeqCst);
    }
}

/// The empty batch an unreadable or cancelled target carries.
fn empty_batch() -> Arc<Vec<CheckDiagnostic>> {
    Arc::new(Vec::new())
}

/// The display path of a target: project-root relative with `/` separators, so
/// the report never leaks an absolute path the user did not type and never
/// depends on where the process was started.
pub(crate) fn display_path(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(relative) => relative
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
    use std::thread::JoinHandle;
    use std::time::Duration;

    use super::*;
    use crate::analysis::host::AnalysisHost;
    use crate::project::model::ProjectModel;
    use crate::resolution::sdk::SdkModel;

    /// A workspace over a snapshot that publishes no target: every target is
    /// unreadable, which is what these checkpoint tests need — the checkpoint,
    /// not the answer, is what decides how many slots are claimed.
    ///
    /// The snapshot is leaked on purpose: this module's workspace borrows it,
    /// the fixture is one host per test, and reclaiming a few hundred bytes at
    /// the end of a test process is not worth a lifetime dance.
    fn empty_workspace<'a>(
        host: &AnalysisHost,
        targets: &[&str],
        cancel: Option<&'a CancelToken>,
        releases: &'a AtomicUsize,
    ) -> GroupWorkspace<'a> {
        empty_workspace_with_spawn(host, targets, cancel, releases, WorkerSpawn::Threads)
    }

    /// The same workspace, with the spawn seam set by the test.
    fn empty_workspace_with_spawn<'a>(
        host: &AnalysisHost,
        targets: &[&str],
        cancel: Option<&'a CancelToken>,
        releases: &'a AtomicUsize,
        spawn: WorkerSpawn,
    ) -> GroupWorkspace<'a> {
        GroupWorkspace::new(
            Box::leak(Box::new(host.snapshot())),
            Path::new("/fixture/project"),
            CheckProfile::SyntaxOnly,
            targets.iter().map(PathBuf::from).collect(),
            cancel,
            releases,
            spawn,
        )
    }

    fn empty_host() -> AnalysisHost {
        AnalysisHost::new(
            Arc::new(ProjectModel {
                effective: Default::default(),
                root: PathBuf::from("/fixture/project"),
                workspace_uri: "file:///fixture/project".to_string(),
                modules: Vec::new(),
                products: Vec::new(),
                sdk: crate::project::SdkVersions::default(),
                issues: Vec::new(),
                config_digest: "cancel-fixture".to_string(),
            }),
            Arc::new(SdkModel::empty()),
        )
    }

    /// The cancellation checkpoints are a partition, and they are honest about
    /// it: an uncancelled group claims every target, and a group cancelled
    /// before it opens claims none and says so instead of reporting an empty
    /// diagnostic list for each one.
    #[test]
    fn a_cancelled_group_claims_no_target_and_says_so() {
        let host = empty_host();
        let releases = AtomicUsize::new(0);
        let cancel = CancelToken::new();
        cancel.cancel();

        let workspace = empty_workspace(
            &host,
            &["a.ets", "b.ets", "c.ets"],
            Some(&cancel),
            &releases,
        );
        let outcome = workspace.run(3);

        assert_eq!(outcome.retained, 0, "a cancelled group claims nothing");
        assert_eq!(outcome.abandoned, 3, "and every target is accounted for");
        assert_eq!(outcome.workers, 0);
        assert_eq!(outcome.joined, 0, "no worker set ran for the group");
        assert!(
            outcome
                .results
                .iter()
                .all(|slot| *slot == SlotOutcome::Unclaimed),
            "an unclaimed target is not an empty diagnostic list"
        );
        drop(workspace);
        assert_eq!(
            releases.load(Ordering::SeqCst),
            1,
            "the group still releases its workspace"
        );
    }

    /// The same partition on the serial path, which a bound of one and a
    /// one-target group take: the checkpoint is reached there too.
    #[test]
    fn the_serial_path_stops_at_the_same_checkpoint() {
        let host = empty_host();
        let releases = AtomicUsize::new(0);
        let cancel = CancelToken::new();
        cancel.cancel();

        let workspace = empty_workspace(&host, &["a.ets"], Some(&cancel), &releases);
        let outcome = workspace.run(1);

        assert_eq!(outcome.retained, 0);
        assert_eq!(outcome.abandoned, 1);
        assert_eq!(
            outcome.workers, 0,
            "nothing was checked on this path either"
        );
        assert_eq!(outcome.results, vec![SlotOutcome::Unclaimed]);
    }

    /// A token nobody cancelled changes nothing: the group claims its targets
    /// and reports no cancellation — the "a run with no token is never
    /// cancelled" rule seen from the group. The group with no token at all
    /// behaves identically, by construction.
    #[test]
    fn an_uncancelled_group_claims_every_target() {
        let host = empty_host();
        let releases = AtomicUsize::new(0);
        let cancel = CancelToken::new();

        for token in [Some(&cancel), None] {
            let workspace = empty_workspace(&host, &["a.ets", "b.ets"], token, &releases);
            let outcome = workspace.run(2);

            assert_eq!(outcome.retained, 2, "every target is claimed");
            assert_eq!(outcome.abandoned, 0, "nothing is abandoned");
            assert_eq!(outcome.workers, 2);
            assert_eq!(outcome.joined, 2, "the whole worker set rendezvoused");
            // Both targets are claimed and unreadable in this snapshot, so both
            // slots are `Unreadable` — the same group size as the cancelled case
            // above, but a different fact in every slot.
            assert_eq!(
                outcome.results,
                vec![SlotOutcome::Unreadable, SlotOutcome::Unreadable]
            );
        }
    }

    /// The two facts a slot can carry are not the same slot: a claimed target
    /// the snapshot cannot answer is [`SlotOutcome::Unreadable`], while a
    /// target the token stopped the run from claiming is
    /// [`SlotOutcome::Unclaimed`]. Reading both out of one `None` is the
    /// ambiguity this enum removes; the group-level counts stay the partition
    /// of the same two sets.
    #[test]
    fn a_claimed_unreadable_slot_is_not_an_unclaimed_one() {
        let host = empty_host();
        let releases = AtomicUsize::new(0);
        let cancel = CancelToken::new();

        // Uncancelled: both targets are claimed, so both slots are the empty
        // snapshot's read failure, and nothing is abandoned.
        let workspace = empty_workspace(&host, &["a.ets", "b.ets"], Some(&cancel), &releases);
        let claimed = workspace.run(1);
        assert_eq!(
            claimed.results,
            vec![SlotOutcome::Unreadable, SlotOutcome::Unreadable]
        );
        assert_eq!(claimed.retained, 2);
        assert_eq!(claimed.abandoned, 0);

        // Cancelled: the same group is never asked, so both slots are
        // `Unclaimed` — a different state for the same `retained`-plus-
        // `abandoned` group size, and never a read failure.
        cancel.cancel();
        let workspace = empty_workspace(&host, &["a.ets", "b.ets"], Some(&cancel), &releases);
        let unclaimed = workspace.run(1);
        assert_eq!(
            unclaimed.results,
            vec![SlotOutcome::Unclaimed, SlotOutcome::Unclaimed]
        );
        assert_eq!(unclaimed.retained, 0);
        assert_eq!(unclaimed.abandoned, 2);
    }

    /// The reached set is a function of the token and the group's own path
    /// order, never of how the machine scheduled the workers.
    #[test]
    fn the_reached_set_is_deterministic() {
        let host = empty_host();
        let releases = AtomicUsize::new(0);
        let mut seen: Vec<usize> = Vec::new();
        for _ in 0..8 {
            let cancel = CancelToken::new();
            let workspace = empty_workspace(
                &host,
                &["a.ets", "b.ets", "c.ets"],
                Some(&cancel),
                &releases,
            );
            seen.push(workspace.run(2).retained);
        }
        assert_eq!(
            seen,
            vec![3; 8],
            "an uncancelled group claims the same targets every run"
        );
    }

    /// How long a pin here waits for a gate release before declaring the
    /// rendezvous wedged.
    ///
    /// This is not a coordination mechanism and nothing sleeps to make a green
    /// case pass: the channel is signalled by the waiting worker itself, in the
    /// instruction after `join()` returns, so a released worker signals in
    /// microseconds and `recv_timeout` returns immediately. The duration is only
    /// the **red-case cut-off** — a wedged pin must fail in bounded time instead
    /// of hanging the suite — and five seconds is several orders of magnitude
    /// above the release it waits for, so it cannot flake on a loaded machine.
    const GATE_RELEASE_TIMEOUT: Duration = Duration::from_secs(5);

    /// One worker of a test set: hold the guard, arrive at the gate, and signal
    /// once released.
    fn arriving_worker(gate: Arc<WorkerSetGate>, released: Sender<()>) -> JoinHandle<()> {
        std::thread::spawn(move || {
            let _guard = gate.guard();
            gate.join();
            // The signal is only an observation aid: a listener that has already
            // given up must not turn this thread into a second panic.
            let _ = released.send(());
        })
    }

    /// Assert that one worker was released, failing — never hanging — when the
    /// gate is wedged.
    fn wait_for_release(released: &Receiver<()>, what: &str) {
        match released.recv_timeout(GATE_RELEASE_TIMEOUT) {
            Ok(()) => {}
            Err(RecvTimeoutError::Timeout) => panic!(
                "{what}: no worker was released within {GATE_RELEASE_TIMEOUT:?}; the gate is \
                 wedged (a worker that left the group without arriving did not release it)"
            ),
            Err(RecvTimeoutError::Disconnected) => {
                panic!("{what}: every releasing thread is gone")
            }
        }
    }

    /// The normal path: every worker arrives, the last arrival opens the gate,
    /// and every worker is released and counted — with nothing abandoned.
    #[test]
    fn every_arrival_is_released_with_the_whole_set_present() {
        let gate = Arc::new(WorkerSetGate::new(3));
        let (released, waiting) = channel();
        let workers: Vec<JoinHandle<()>> = (0..3)
            .map(|_| arriving_worker(Arc::clone(&gate), released.clone()))
            .collect();

        for _ in 0..3 {
            wait_for_release(&waiting, "the whole set arrived");
        }
        for worker in workers {
            worker.join().expect("a worker of the set");
        }
        assert_eq!(gate.joined(), 3, "every worker left with the set complete");
        assert!(
            !gate.is_abandoned(),
            "nothing abandons a gate the whole set opened"
        );
    }

    /// The hazard the guard closes: a worker that unwinds **before** it arrives
    /// must release the workers already waiting for it, and must not be counted
    /// as one of them.
    ///
    /// This pin fails — never hangs — on a build whose guard does not abandon:
    /// the waiters stay at the closed gate, nothing signals the channel, and
    /// [`wait_for_release`] fails after [`GATE_RELEASE_TIMEOUT`].
    #[test]
    fn a_worker_that_unwinds_before_arriving_releases_the_waiters() {
        let gate = Arc::new(WorkerSetGate::new(3));
        let (released, waiting) = channel();

        // Two of the three workers arrive and wait: the set is one short.
        let waiters: Vec<JoinHandle<()>> = (0..2)
            .map(|_| arriving_worker(Arc::clone(&gate), released.clone()))
            .collect();

        // The third unwinds before it arrives, holding the guard the pool hands
        // out before the worker starts.
        let unwinding = {
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                let _guard = gate.guard();
                panic!("a worker unwinds before it reaches the rendezvous");
            })
        };
        assert!(
            unwinding.join().is_err(),
            "the third worker must have unwound"
        );

        for _ in 0..2 {
            wait_for_release(&waiting, "a worker unwound before arriving");
        }
        for waiter in waiters {
            waiter.join().expect("a waiting worker");
        }
        assert!(
            gate.is_abandoned(),
            "the unwinding worker's guard abandons the gate"
        );
        assert_eq!(
            gate.joined(),
            0,
            "a worker released by an abandoned gate was never joined"
        );
    }

    /// `abandon` is the second escape, and it is honest about what it means: a
    /// closed gate releases its waiters without counting them as joined, and an
    /// open gate cannot be un-joined by a later abandon — the width it released
    /// is a fact that already happened.
    #[test]
    fn abandon_releases_a_closed_gate_and_leaves_an_open_one_alone() {
        // A closed gate: the set is short, so only `abandon` can release it.
        let closed = Arc::new(WorkerSetGate::new(2));
        let (released, waiting) = channel();
        let waiter = arriving_worker(Arc::clone(&closed), released);
        closed.abandon();
        wait_for_release(&waiting, "abandon released the waiting worker");
        waiter.join().expect("the waiting worker");
        assert!(closed.is_abandoned(), "abandon is what released it");
        assert_eq!(closed.joined(), 0, "the whole set never arrived");

        // An open gate: the release stands, and the guard of an open gate does
        // not abandon anything on its way out.
        let open = WorkerSetGate::new(1);
        let open_guard = open.guard();
        open.join();
        assert_eq!(open.joined(), 1, "the arrival completed the set");
        open.abandon();
        assert_eq!(open.joined(), 1, "an open gate cannot be un-joined");
        drop(open_guard);
        assert_eq!(
            open.joined(),
            1,
            "dropping a guard after the gate opened changes nothing"
        );
    }

    // ------------------------------------- cancellation inside one target

    const STAGE_ROOT: &str = "/stage-cancel/project";
    const STAGE_ETS: &str = "/stage-cancel/project/entry/src/main/ets";

    /// A host that published one broken page, so the diagnostic pipeline
    /// really runs its syntax stage for the target.
    fn stage_fixture() -> (AnalysisHost, PathBuf) {
        let io = Arc::new(crate::base_db::MemLoaderIo::new());
        io.add_file(
            format!("{STAGE_ROOT}/entry/oh-package.json5"),
            "{ \"name\": \"entry\", \"version\": \"1.0.0\" }\n",
        );
        io.add_file(
            format!("{STAGE_ETS}/broken.ets"),
            "const broken: number = ;\n",
        );
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from(STAGE_ROOT),
            workspace_uri: crate::text::path_to_uri(Path::new(STAGE_ROOT)),
            modules: vec![crate::project::model::ModuleModel {
                name: "entry".to_string(),
                root: PathBuf::from(STAGE_ROOT).join("entry"),
                source_root: PathBuf::from(STAGE_ETS),
                language: crate::text::LanguageKind::ArkTs,
                dependencies: std::collections::BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: crate::project::SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "stage-cancel".to_string(),
        });
        let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io);
        host.preload_project();
        (host, PathBuf::from(format!("{STAGE_ETS}/broken.ets")))
    }

    /// The pipeline's stage boundary is a real checkpoint: a token whose
    /// **last** read lands there leaves the file with no diagnostics, not with
    /// the prefix the earlier stages produced.
    ///
    /// The stop is a counting token, not a clock: the baseline run records how
    /// many reads a full `SyntaxOnly` pass makes, and the second token answers
    /// `true` on exactly that read — the checkpoint before the stage that would
    /// produce the diagnostic. A token that fired only after the pipeline would
    /// return the diagnostic, so the empty list is the discriminating fact.
    #[test]
    fn a_token_set_inside_one_file_stops_at_a_stage_boundary() {
        let (host, page) = stage_fixture();
        let snapshot = host.snapshot();
        let file_id = snapshot
            .file_id_for_path(&page)
            .expect("the fixture's page is published");

        let baseline = CancelToken::after(usize::MAX);
        let baseline_snapshot = snapshot.clone().with_cancellation(baseline.clone());
        let full = crate::analysis::check::diagnostics(
            &baseline_snapshot,
            file_id,
            CheckProfile::SyntaxOnly,
        );
        assert!(
            !full.is_empty(),
            "the fixture's syntax error is the diagnostic the stopped run must not see"
        );
        let reads = baseline.reads();
        assert!(reads > 1, "a stage boundary is read after the parse");

        let stop = CancelToken::after(reads);
        let stopped_snapshot = snapshot.with_cancellation(stop.clone());
        let stopped = crate::analysis::check::diagnostics(
            &stopped_snapshot,
            file_id,
            CheckProfile::SyntaxOnly,
        );
        assert!(
            stop.is_cancelled(),
            "the counting token reached its stage-boundary read"
        );
        assert!(
            stopped.is_empty(),
            "the stage checkpoint returns no partial file: {stopped:?}"
        );
    }

    /// A target whose own diagnosis was stopped is cancellation, never an
    /// unreadable target: the snapshot's refusal under a stamped token is asked
    /// which fact it is, and the slot stays unclaimed.
    #[test]
    fn a_target_stopped_inside_its_own_diagnosis_is_not_unreadable() {
        let (host, page) = stage_fixture();
        let releases = AtomicUsize::new(0);
        let cancel = CancelToken::new();
        cancel.cancel();
        // The group's own token is deliberately absent: the stop arrives only
        // through the snapshot the session stamps, which is the wiring this
        // test pins. A group check that assumed the two were the same value
        // would classify this readable target as a read failure.
        let snapshot = host.snapshot().with_cancellation(cancel);
        let workspace = GroupWorkspace::new(
            &snapshot,
            Path::new(STAGE_ROOT),
            CheckProfile::SyntaxOnly,
            vec![page],
            None,
            &releases,
            WorkerSpawn::Threads,
        );
        let outcome = workspace.run(1);

        assert_eq!(
            outcome.results,
            vec![SlotOutcome::Unclaimed],
            "a stopped file is cancellation, not an empty or unreadable answer"
        );
        assert_eq!(outcome.retained, 0);
        assert_eq!(outcome.abandoned, 1);
    }

    /// A refused worker spawn is a value, not a panic: the group returns the
    /// workers that did start, the slots they claimed, and the failure that
    /// stopped the set. A panic here would take the whole checker process down
    /// with exit 101 — the contract's code 3 is reserved for exactly this kind
    /// of internal shortfall, and only the report can carry it.
    ///
    /// The seam refuses the second spawn, so this case also pins what happens
    /// to a **partial** worker set: the gate is abandoned, the two workers that
    /// arrived are released and finish their own targets, and no thread is left
    /// waiting. A gate that stayed shut would deadlock this test rather than
    /// pass it.
    #[test]
    fn a_refused_worker_spawn_is_reported_as_a_value_and_releases_the_gate() {
        let host = empty_host();
        let releases = AtomicUsize::new(0);
        let workspace = empty_workspace_with_spawn(
            &host,
            &["a.ets", "b.ets", "c.ets", "d.ets"],
            None,
            &releases,
            WorkerSpawn::RefuseAfter(2),
        );
        let outcome = workspace.run(4);

        let failure = outcome
            .spawn_failure
            .as_deref()
            .expect("a refused spawn must be reported, not panic");
        assert!(
            failure.contains("worker thread could not be started"),
            "the report names the failed resource: {failure}"
        );
        assert_eq!(
            outcome.retained, 2,
            "the workers that did start still check their own first targets"
        );
        assert_eq!(outcome.abandoned, 2);
        assert_eq!(outcome.workers, 2);
        assert_eq!(
            outcome.joined, 0,
            "the gate never opened, so no worker claims to have rendezvoused"
        );
        assert_eq!(
            outcome.results,
            vec![
                SlotOutcome::Unreadable,
                SlotOutcome::Unreadable,
                SlotOutcome::Unclaimed,
                SlotOutcome::Unclaimed,
            ],
            "the slots of the missing workers were never attempted, not failed"
        );
        drop(workspace);
        assert_eq!(
            releases.load(Ordering::SeqCst),
            1,
            "the group still releases its workspace after a spawn failure"
        );
    }
}
