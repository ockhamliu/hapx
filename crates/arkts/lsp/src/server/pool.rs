//! Bounded, priority-ordered task pool for read-only queries (design §14.1,
//!
//! # What the pool decides
//!
//! The pool is the one place a request waits, and it decides three things, each
//! a budget rather than a hope:
//!
//! * **How many queues there are, and how deep.** Two classes,
//!   [`JobClass::Interactive`] (navigation, completion, hover) and
//!   [`JobClass::Background`] (diagnostics and whole-project work), each with an
//!   explicit capacity ([`PoolBudget`]). A full queue **evicts its oldest queued
//!   job** instead of blocking the state owner on `send`, so the enqueue path is
//!   non-blocking whatever the queue holds. An evicted job is settled, never
//!   dropped silently.
//! * **Which queued job runs next.** Interactive first, but not
//!   unconditionally: after [`PoolBudget::background_quota`] consecutive
//!   interactive pickups a queued background job is served, so a stream of
//!   interactive requests cannot starve diagnostics. The quota is a share, not a
//!   promise — with both queues non-empty the background class gets one pickup in
//!   every `quota + 1`.
//! * **That every accepted job reaches exactly one end.** A job either runs
//!   (panic included: containment lives here, so the worker survives) or is
//!   evicted before it runs, or is removed by its key when the client cancels
//!   it while it is still queued. The eviction and cancellation paths ask the
//!   job's [`settlement`](TaskPool::spawn) for the answer the caller still owes.
//!   Nothing is dropped silently and nothing is retried.
//!
//! # Cancellation before a worker takes the job
//!
//! [`TaskPool::spawn_keyed`] lets the request layer attach a [`JobKey`] to one
//! queued job. When `$/cancelRequest` arrives before a worker picked it up,
//! [`TaskPool::cancel_queued`] removes **that** job and runs its settlement on
//! the state-owner thread: the request answers at the cancellation, the queue
//! slot is free for the next request, and the key cannot be reused to settle a
//! second answer. A job a worker already took is not pre-empted; the request's
//! own checkpoints observe the same token. The removed count is kept apart from
//! [`TaskPool::evictions`] so a cancel storm is not reported as capacity
//! pressure.
//!
//! # The gauge
//!
//! `pending` brackets one job's whole life: accepted → queued or running →
//! finished. `spawn` increments **before** the job becomes visible to a worker,
//! and the job's own `Drop` decrements, which also settles the evicted and
//! shutdown-drained job. The increment-before-publish order is load-bearing:
//! with the increment after publication a fast worker could settle a job whose
//! increment had not landed, wrapping the gauge to `usize::MAX` or panicking the
//! decrement out of the containment layer in debug.
//!
//! The **running** half ([`TaskPool::stats`]) counts jobs a worker took and has
//! not settled. It feeds the runtime memory-metrics contract, which
//! reports `queued` and `running` separately, and is decremented *before* the
//! job's `Drop` settles `pending`, so `pending >= running` holds and the
//! contract's `pending - running` subtraction cannot underflow.
//!
//! # What the pool deliberately does not do
//!
//! * **It adds no threads.** The worker count is the caller's
//!   ([`PoolBudget::workers`], `pool_workers()` in `dispatch`); every budget here
//!   is a queue or a share.
//! * **It does not pre-empt a running job.** Cancellation is cooperative and
//!   owned by the caller ([`crate::cancel::CancelToken`]); the pool only
//!   guarantees that a job which never started does not wait for a worker that
//!   will never be free, and that a job that started eventually answers.
//! * **It keeps no per-request state.** A queued job is one boxed closure plus
//!   its settlement; the queue holds no ids, revisions or computed answers.

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;

/// Which queue a job belongs to.
///
/// The class is a property of the **request**, not of the pool: the caller that
/// knows whether a user is waiting for the answer picks it. Interactive is the
/// default a caller should have to argue its way out of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobClass {
    /// A navigation, completion or hover answer a user is waiting for.
    Interactive,
    /// Diagnostics, whole-project work and indexing: the class that must never
    /// starve and must never delay the interactive class either.
    Background,
}

impl JobClass {
    /// The stable spelling the staged report groups by.
    pub fn as_str(self) -> &'static str {
        match self {
            JobClass::Interactive => "interactive",
            JobClass::Background => "background",
        }
    }
}

/// The caller-owned identity of one queued job, for cancellation before a
/// worker takes it.
///
/// The pool never interprets the value: the request layer allocates one key per
/// in-flight request and passes the same key when the client cancels, so the
/// pool can remove **that** job and settle it once. A key must be unique for the
/// life of the process; reuse would let a late cancellation hit a newer request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct JobKey(u64);

impl JobKey {
    /// A key no other [`TaskPool`] caller has used in this process.
    ///
    /// Monotone and lock-free; the counter is process-wide because a session
    /// may serve several pools (the broker) and a key is only meaningful to the
    /// pool it was spawned into.
    pub fn allocate() -> JobKey {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        JobKey(NEXT.fetch_add(1, Ordering::Relaxed) as u64)
    }
}

/// A pool's explicit budgets: worker count, one queue capacity per class, and
/// the fairness quota between them.
///
/// The defaults are derived, measured by this module's hermetic tests
/// (`a_full_queue_evicts_the_oldest_and_never_blocks`,
/// `the_fairness_quota_serves_background_after_interactive`,
/// `dropping_the_pool_drains_queued_jobs_and_releases_their_references`) and
/// recorded with their evidence in `docs/verification.md#lsp-request-pool`:
///
/// * `interactive` — `4 × workers`, floor `4`: shallower refuses work a bursting
///   client is entitled to have queued, deeper holds answers for a document the
///   client already moved past;
/// * `background` — `8 × workers`, floor `8`: diagnostics are issued per
///   revision, not per keystroke, and the class yields to interactive;
/// * `background_quota` — `3`: under a saturating interactive stream background
///   still gets one pickup in four.
///
/// The worker count is the caller's existing choice and this issue changes no
/// thread count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolBudget {
    pub workers: usize,
    pub interactive: usize,
    pub background: usize,
    pub background_quota: usize,
}

impl PoolBudget {
    /// How many interactive queue slots one worker earns.
    pub const INTERACTIVE_SLOTS_PER_WORKER: usize = 4;
    /// How many background queue slots one worker earns.
    pub const BACKGROUND_SLOTS_PER_WORKER: usize = 8;
    /// The floor a single-worker (or worker-count-less) session still gets.
    pub const MIN_INTERACTIVE: usize = 4;
    pub const MIN_BACKGROUND: usize = 8;
    /// Interactive pickups between two background pickups.
    pub const BACKGROUND_QUOTA: usize = 3;

    /// The documented defaults for `workers` workers.
    pub fn for_workers(workers: usize) -> PoolBudget {
        let workers = workers.max(1);
        PoolBudget {
            workers,
            interactive: (workers * Self::INTERACTIVE_SLOTS_PER_WORKER).max(Self::MIN_INTERACTIVE),
            background: (workers * Self::BACKGROUND_SLOTS_PER_WORKER).max(Self::MIN_BACKGROUND),
            background_quota: Self::BACKGROUND_QUOTA,
        }
    }
}

/// A job that has been accepted: its work, the one answer it still owes if it
/// is evicted before running, and its share of the gauge.
struct QueuedJob {
    /// The caller's cancellation key, when the job was spawned with one.
    key: Option<JobKey>,
    /// The work; `None` once a worker took it. Taking it is what disarms the
    /// settlement — a job that ran answers itself, exactly once.
    work: Option<Box<dyn FnOnce() + Send + 'static>>,
    /// The terminal answer a job that never runs still owes. See
    /// [`TaskPool::spawn`].
    settlement: Option<Box<dyn FnOnce() + Send + 'static>>,
    pending: Arc<AtomicUsize>,
}

impl QueuedJob {
    /// Take the work out of this job, disarming its settlement.
    fn take_work(&mut self) -> Option<Box<dyn FnOnce() + Send + 'static>> {
        self.work.take()
    }
}

impl Drop for QueuedJob {
    /// One job, one decrement — and, when the job never ran, its settlement.
    ///
    /// The decrement lives here rather than in the worker loop so it covers
    /// every way a job can end: run to completion, panicked inside the
    /// containment layer, evicted from a full queue, or drained by pool
    /// shutdown. The settlement fires only while the work is still in the job,
    /// so a job that ran (or panicked, which is a job that ran) settles nothing
    /// a second time.
    fn drop(&mut self) {
        self.pending.fetch_sub(1, Ordering::AcqRel);
        if self.work.is_some()
            && let Some(settle) = self.settlement.take()
        {
            settle();
        }
    }
}

/// The pool's shared state: two bounded queues, the fairness cursor, the
/// closing flag, and the gauges a report reads.
struct Shared {
    state: Mutex<QueueState>,
    /// Signalled on every push, on close, and on nothing else: a worker that
    /// finds both queues empty and the pool open sleeps here.
    ready: Condvar,
    /// Jobs accepted whose work has not finished: queued **and** running.
    /// See the module docs for the bracket.
    pending: Arc<AtomicUsize>,
    /// Jobs a worker has taken and not yet settled: the running half of
    /// [`pending`](Shared::pending), maintained so the runtime metrics contract
    ///  can report queued and running separately instead of one
    /// combined gauge. A worker increments it after taking the job out of the
    /// queue and decrements it before the job's `Drop` settles `pending`, which
    /// is what keeps `pending >= running` true for every interleaving.
    running: AtomicUsize,
    workers: usize,
    interactive_capacity: usize,
    background_capacity: usize,
    background_quota: usize,
    /// High-water marks of the queued depth, per class. Maintained in every
    /// profile (one `fetch_max` per enqueue) because the baseline report reads
    /// them; never read by an answer.
    interactive_peak: AtomicUsize,
    background_peak: AtomicUsize,
    /// Queued jobs evicted before they ran, per class — the count of requests
    /// the queue budget settled instead of running.
    evicted: AtomicUsize,
    /// Queued jobs a caller cancelled before a worker took them. Separate from
    /// [`evicted`](Self::evicted): a cancellation is not a capacity decision,
    /// and a report that folded the two would hide a cancel storm behind a
    /// full-queue reading.
    cancelled_before_start: AtomicUsize,
    /// Jobs this pool accepted across its task boundary: one `spawn` that was
    /// seated on a queue, whatever later ran, settled or drained it.
    ///
    /// Measurement only: it is the request-level, deterministic
    /// reading of "how often did this request cross into a scheduler task?" —
    /// one unit per pooled request, zero for a request the session answers in
    /// process. A refused `spawn` (a closed pool) is not counted, because no
    /// worker ever owned the job: the caller answers the request itself.
    /// Nothing consults it, so it cannot change what runs.
    task_boundaries: AtomicUsize,
}

struct QueueState {
    interactive: VecDeque<QueuedJob>,
    background: VecDeque<QueuedJob>,
    /// How many interactive jobs have been picked in a row. Reset by every
    /// background pickup, which is what bounds the interactive class's lead.
    interactive_streak: usize,
    /// Whether the pool has closed: workers drain what is queued and exit.
    closed: bool,
}

impl QueueState {
    /// The next job to run: interactive while the fairness quota allows it,
    /// otherwise a queued background job.
    ///
    /// With only one class queued this returns that class's job whatever the
    /// streak is — the quota bounds how long background waits, it does not
    /// hold workers idle.
    fn next(&mut self, background_quota: usize) -> Option<QueuedJob> {
        let background_waiting = !self.background.is_empty();
        if !self.interactive.is_empty()
            && (!background_waiting || self.interactive_streak < background_quota)
        {
            self.interactive_streak += 1;
            return self.interactive.pop_front();
        }
        if let Some(job) = self.background.pop_front() {
            self.interactive_streak = 0;
            return Some(job);
        }
        self.interactive.pop_front()
    }

    fn queue_mut(&mut self, class: JobClass) -> &mut VecDeque<QueuedJob> {
        match class {
            JobClass::Interactive => &mut self.interactive,
            JobClass::Background => &mut self.background,
        }
    }

    fn queue(&self, class: JobClass) -> &VecDeque<QueuedJob> {
        match class {
            JobClass::Interactive => &self.interactive,
            JobClass::Background => &self.background,
        }
    }
}

/// A fixed-size worker pool with two bounded queues and a fairness quota.
///
/// The pool holds its size: a job that panics is contained on the worker's own
/// frame, so the worker survives it and keeps serving (design §8.4 — a panic
/// must not cross the request boundary). The only way a worker leaves its loop
/// is the queue closing, which happens when the pool itself is dropped, so the
/// pool never has to notice or replace a lost worker.
pub struct TaskPool {
    shared: Arc<Shared>,
    _workers: Vec<thread::JoinHandle<()>>,
}

/// One point-in-time reading of a [`TaskPool`].
///
/// Every field is an atomic load of a gauge the pool already maintains; reading
/// it schedules nothing and settles nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolStats {
    /// Worker threads.
    pub workers: usize,
    /// Jobs accepted and not yet settled: queued plus running.
    pub pending: usize,
    /// Jobs a worker has taken and not yet settled.
    pub running: usize,
}

/// The pool's observable shape, without the job closures (they are opaque by
/// construction): the queues' budgets and the live gauges.
impl std::fmt::Debug for TaskPool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TaskPool")
            .field("interactive_capacity", &self.shared.interactive_capacity)
            .field("background_capacity", &self.shared.background_capacity)
            .field("background_quota", &self.shared.background_quota)
            .field("queued", &self.queued())
            .field("pending", &self.shared.pending.load(Ordering::Acquire))
            .field("running", &self.shared.running.load(Ordering::Acquire))
            .finish()
    }
}

impl TaskPool {
    /// A pool with the documented default budgets for `workers` workers.
    pub fn new(workers: usize) -> TaskPool {
        TaskPool::with_budget(PoolBudget::for_workers(workers))
    }

    /// A pool with explicit budgets.
    pub fn with_budget(budget: PoolBudget) -> TaskPool {
        let shared = Arc::new(Shared::new(budget));
        let mut handles = Vec::with_capacity(budget.workers.max(1));
        for _ in 0..budget.workers.max(1) {
            let shared = Arc::clone(&shared);
            handles.push(thread::spawn(move || worker_loop(&shared)));
        }
        TaskPool {
            shared,
            _workers: handles,
        }
    }

    /// Spawn one job, together with the terminal answer it still owes if the
    /// queue evicts it before a worker runs it.
    ///
    /// The settlement is the caller's guarantee that "every received request
    /// has exactly one legal end" survives a full queue: a job that is evicted
    /// (or drained at shutdown) calls `settle` exactly once, and a job that
    /// runs (panic included) never calls it. The pool does not inspect what the
    /// settlement does — that keeps the protocol out of the scheduler — which
    /// is why a request's caller must pass a settlement that closes the
    /// request's cancellation entry and sends its refusal, and a job that owes
    /// no answer passes a no-op.
    pub fn spawn<F, E>(&self, class: JobClass, work: F, settle: E) -> Result<(), PoolUnavailable>
    where
        F: FnOnce() + Send + 'static,
        E: FnOnce() + Send + 'static,
    {
        self.accept(None, class, Box::new(work), Some(Box::new(settle)))
    }

    /// Spawn one job with a cancellation key, so [`cancel_queued`](Self::cancel_queued)
    /// can settle it before a worker runs it.
    ///
    /// The key is only an address: a job that is already running (or already
    /// ended) is not found and the caller's cancellation has to reach it through
    /// the computation's own checkpoints. That is the same division of labour
    /// [`spawn`](Self::spawn) documents, with one more terminal path.
    pub fn spawn_keyed<F, E>(
        &self,
        key: JobKey,
        class: JobClass,
        work: F,
        settle: E,
    ) -> Result<(), PoolUnavailable>
    where
        F: FnOnce() + Send + 'static,
        E: FnOnce() + Send + 'static,
    {
        self.accept(Some(key), class, Box::new(work), Some(Box::new(settle)))
    }

    /// Remove and settle a queued job before any worker runs it.
    ///
    /// Returns `true` when the job was still queued: its settlement runs at this
    /// call, exactly once, and the queue slot it held is free for the next
    /// request. Returns `false` when a worker already took it (or it already
    /// ended), in which case the caller must rely on the computation's own
    /// checkpoints — the pool never pre-empts running work.
    ///
    /// The scan is bounded by the two queue capacities (both explicit budgets),
    /// and the job is dropped outside the queue lock because its settlement
    /// answers a request.
    pub fn cancel_queued(&self, key: JobKey) -> bool {
        let removed = {
            let mut state = lock(&self.shared);
            take_keyed(&mut state.interactive, key)
                .or_else(|| take_keyed(&mut state.background, key))
        };
        let Some(job) = removed else {
            return false;
        };
        self.shared
            .cancelled_before_start
            .fetch_add(1, Ordering::AcqRel);
        drop(job);
        true
    }

    /// Accept one job: count it, seat it, wake a worker.
    ///
    /// Never blocks on the queue's depth. A class at its capacity evicts its
    /// **oldest** queued job — the one the client is least likely to still be
    /// waiting for — and the eviction's own `Drop` settles it. The new job is
    /// always accepted; the only refusal is a pool with no worker left.
    fn accept(
        &self,
        key: Option<JobKey>,
        class: JobClass,
        work: Box<dyn FnOnce() + Send + 'static>,
        settlement: Option<Box<dyn FnOnce() + Send + 'static>>,
    ) -> Result<(), PoolUnavailable> {
        // Count first, publish second: the worker's decrement (through the
        // job's `Drop`) only has this job's `+1` to settle against once the
        // queue's lock edge carries the job to it. See the module docs.
        self.shared.pending.fetch_add(1, Ordering::AcqRel);
        let job = QueuedJob {
            key,
            work: Some(work),
            settlement,
            pending: Arc::clone(&self.shared.pending),
        };
        let mut state = lock(&self.shared);
        if state.closed {
            drop(state);
            // The rollback: no worker can ever run this job, so it must not
            // leave its count behind (and its settlement is not owed: the
            // caller gets the refusal and answers the request itself).
            let mut job = job;
            job.work = None;
            job.settlement = None;
            drop(job);
            return Err(PoolUnavailable);
        }
        let capacity = self.shared.capacity(class);
        let evicted = {
            let queue = state.queue_mut(class);
            let evicted = if queue.len() >= capacity {
                queue.pop_front()
            } else {
                None
            };
            queue.push_back(job);
            evicted
        };
        let depth = state.queue(class).len();
        self.shared.record_depth(class, depth);
        drop(state);
        // The job is seated, so it crossed the task boundary. Counted once per
        // accepted spawn, never per pickup or settlement.
        self.shared.task_boundaries.fetch_add(1, Ordering::Relaxed);
        if evicted.is_some() {
            self.shared.evicted.fetch_add(1, Ordering::AcqRel);
        }
        // `Drop` of the evicted job runs outside the lock: its settlement
        // answers a request (a send on the connection channel), and the pool's
        // own lock must never be held across another thread's work.
        drop(evicted);
        self.shared.ready.notify_one();
        Ok(())
    }

    /// The queue-depth gauge: jobs accepted by `spawn` whose work has not
    /// finished — queued and running alike. Handed out as a handle because a
    /// job closure cannot borrow `self` from inside the pool, and the stage
    /// trace reads it at every observation. The gauge itself is
    /// maintained in every profile (a two-instruction pair per job), but only
    /// the recorder ever asks for it.
    #[cfg(any(debug_assertions, test))]
    pub fn pending_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.shared.pending)
    }

    /// One point-in-time reading of the pool's gauges.
    ///
    /// Two relaxed atomic loads and one stored constant: the call schedules
    /// nothing, blocks on nothing, and cannot change what any job computes.
    ///
    /// `pending` and `running` are the two halves of the queue accounting the
    /// metrics contract consumes: `pending - running`, saturating, is the
    /// `queued` value [`crate::metrics::collect::RequestGauges`] reports. That
    /// contract is why the pool maintains the running gauge in every profile
    /// rather than only where the stage trace asks for a depth.
    pub fn stats(&self) -> PoolStats {
        PoolStats {
            workers: self.shared.workers,
            pending: self.shared.pending.load(Ordering::Relaxed),
            running: self.shared.running.load(Ordering::Relaxed),
        }
    }

    /// The highest number of interactive jobs ever **queued** at once. Never
    /// above [`interactive_capacity`](Self::interactive_capacity): the enqueue
    /// path evicts instead of growing past its budget, and this is the number
    /// the baseline report checks that against.
    pub fn interactive_peak(&self) -> usize {
        self.shared.interactive_peak.load(Ordering::Acquire)
    }

    /// [`interactive_peak`](Self::interactive_peak) for the background class.
    pub fn background_peak(&self) -> usize {
        self.shared.background_peak.load(Ordering::Acquire)
    }

    /// How many workers the pool was built with. Reported (never decided) by
    /// the session's pool-budget line; the pool adds no threads of its own.
    pub fn workers(&self) -> usize {
        self.shared.workers
    }

    pub fn interactive_capacity(&self) -> usize {
        self.shared.interactive_capacity
    }

    /// Interactive pickups between two background pickups.
    pub fn background_quota(&self) -> usize {
        self.shared.background_quota
    }

    pub fn background_capacity(&self) -> usize {
        self.shared.background_capacity
    }

    /// The depth right now: queued jobs only, never the running ones.
    pub fn queued(&self) -> usize {
        let state = lock(&self.shared);
        state.interactive.len() + state.background.len()
    }

    /// How many queued jobs were evicted before running, over both classes.
    pub fn evictions(&self) -> usize {
        self.shared.evicted.load(Ordering::Acquire)
    }

    /// How many queued jobs a caller cancelled before a worker took them.
    ///
    /// Distinct from [`evictions`](Self::evictions): these slots were released
    /// by the client, not by a capacity decision, and the count is what makes a
    /// cancel storm visible instead of looking like ordinary queue pressure.
    pub fn cancelled_before_start(&self) -> usize {
        self.shared.cancelled_before_start.load(Ordering::Acquire)
    }

    /// How many jobs this pool has accepted across its task boundary: one per
    /// successful [`spawn`](Self::spawn), whatever later ran, settled or was
    /// evicted, and zero for a request the session answers in process.
    ///
    /// Measurement only: the deterministic, request-level
    /// "task boundary" counter the ordinary-CI work gate reads. It is a
    /// monotone count, not a latency and not a gauge; a refused spawn (closed
    /// pool) does not move it, because no worker ever owned that job.
    pub fn task_boundaries(&self) -> usize {
        self.shared.task_boundaries.load(Ordering::Relaxed)
    }

    /// The state a pool reaches only when no worker can take a job: a closed
    /// queue. Only a test builds one through this constructor, because
    /// containment keeps a live pool's workers alive; the request path's answer
    /// to this state is what the tests pin.
    #[cfg(test)]
    pub(super) fn disconnected() -> TaskPool {
        // A closed queue and no worker: the state a pool reaches only after
        // every worker has exited. Built directly rather than through
        // `with_budget`, which always spawns at least one worker.
        let shared = Arc::new(Shared::new(PoolBudget::for_workers(1)));
        lock(&shared).closed = true;
        TaskPool {
            shared,
            _workers: Vec::new(),
        }
    }
}

impl Shared {
    fn new(budget: PoolBudget) -> Shared {
        Shared {
            state: Mutex::new(QueueState {
                interactive: VecDeque::new(),
                background: VecDeque::new(),
                interactive_streak: 0,
                closed: false,
            }),
            ready: Condvar::new(),
            pending: Arc::new(AtomicUsize::new(0)),
            running: AtomicUsize::new(0),
            workers: budget.workers.max(1),
            interactive_capacity: budget.interactive.max(1),
            background_capacity: budget.background.max(1),
            background_quota: budget.background_quota.max(1),
            interactive_peak: AtomicUsize::new(0),
            background_peak: AtomicUsize::new(0),
            evicted: AtomicUsize::new(0),
            cancelled_before_start: AtomicUsize::new(0),
            task_boundaries: AtomicUsize::new(0),
        }
    }

    fn capacity(&self, class: JobClass) -> usize {
        match class {
            JobClass::Interactive => self.interactive_capacity,
            JobClass::Background => self.background_capacity,
        }
    }

    fn record_depth(&self, class: JobClass, depth: usize) {
        let gauge = match class {
            JobClass::Interactive => &self.interactive_peak,
            JobClass::Background => &self.background_peak,
        };
        gauge.fetch_max(depth, Ordering::AcqRel);
    }
}

impl Drop for TaskPool {
    /// Close the pool: refuse later jobs, drain what is queued, wake the
    /// workers.
    ///
    /// The drain is what makes "queued references reach zero when the session
    /// ends" structural rather than eventual: every queued job is dropped here,
    /// on the dropping thread, so the snapshot `Arc` each one holds is released
    /// (and its settlement answers the request) before `drop` returns. The
    /// drain runs **outside** the lock, because a settlement is another
    /// thread's work and the pool's lock must not be held across it.
    fn drop(&mut self) {
        let (interactive, background) = {
            let mut state = lock(&self.shared);
            state.closed = true;
            (
                std::mem::take(&mut state.interactive),
                std::mem::take(&mut state.background),
            )
        };
        self.shared.ready.notify_all();
        drop(interactive);
        drop(background);
    }
}

/// Lock the queue, recovering from poisoning: the state holds two job queues, a
/// fairness cursor and a closing flag, and every access is a single operation on
/// one of them, so a panic in another thread cannot make it inconsistent. A
/// settlement runs **outside** this lock, but a panic there would still poison
/// it unless the lock recovered: refusing every job because one request's
/// settlement failed would turn a request's failure into a session-ending
/// outage.
fn lock(shared: &Shared) -> std::sync::MutexGuard<'_, QueueState> {
    shared.state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Remove the first job with `key` from one class's queue.
///
/// The caller holds the queue lock; the returned job is dropped after it is
/// released, so its settlement never runs under the pool's own lock.
fn take_keyed(queue: &mut VecDeque<QueuedJob>, key: JobKey) -> Option<QueuedJob> {
    let position = queue.iter().position(|job| job.key == Some(key))?;
    queue.remove(position)
}

/// One worker: take the next job, run it inside the containment layer, settle
/// its gauge.
fn worker_loop(shared: &Arc<Shared>) {
    loop {
        let job = {
            let mut state = lock(shared);
            loop {
                if let Some(job) = state.next(shared.background_quota) {
                    break Some(job);
                }
                if state.closed {
                    break None;
                }
                state = shared
                    .ready
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        let Some(mut job) = job else { return };
        if let Some(work) = job.take_work() {
            // The taken half of the gauge: `pending` was already incremented at
            // accept, before the job became visible to this worker, so
            // `pending >= running` holds from here on.
            shared.running.fetch_add(1, Ordering::AcqRel);
            // Containment layer 1: a job's panic must not cost its worker.
            // Without this, N panicking jobs cost N workers, the pool walks
            // down to zero and every later `spawn` fails — and a request that
            // was never scheduled has no answer at all. Nothing is reported
            // from here, because a job need not be a request and only the
            // request layer knows who to answer; the panic hook has already
            // written the panic and its location to stderr.
            //
            // `Box<dyn FnOnce()>` is not `UnwindSafe`, so the assertion is
            // explicit. It is sound for these jobs: what a job captures is
            // moved in, and it is shared with the rest of the server only
            // through immutable views (`AnalysisSnapshot`), an atomic revision
            // counter, and mutex-guarded state whose own accessors recover from
            // poisoning (`analysis::query::ParseCache`, `Cancellation`,
            // `DependencyEpochs`). A panic can therefore end a job early, but it
            // cannot leave a value half-updated for another thread to observe.
            let _ = catch_unwind(AssertUnwindSafe(work));
            // The job has finished its work — answered or panicked, the work
            // having been taken disarmed the settlement. The taken gauge is
            // decremented **first**: the window between the two decrements then
            // leaves `pending` above `running`, so a metrics reading taken
            // inside it cannot see `running > pending`.
            shared.running.fetch_sub(1, Ordering::AcqRel);
        }
        // Dropping the job is the one place the whole-life gauge goes.
        drop(job);
    }
}

/// Why [`TaskPool::spawn`] refused a job: the queue has no receiver left, so no
/// worker can ever pick the job up.
///
/// A live pool does not report this: its workers contain a job's panic instead
/// of dying of it, they leave the loop only when the pool itself is dropped,
/// and a full queue evicts rather than refusing. The refusal is therefore the
/// closed-pool state alone.
#[derive(Debug)]
pub struct PoolUnavailable;

impl std::fmt::Display for PoolUnavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the request pool has no worker left to run it")
    }
}

impl std::error::Error for PoolUnavailable {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;
    use std::sync::mpsc as std_mpsc;
    use std::time::{Duration, Instant};

    /// How long a queued job is given before the test calls the pool dead.
    ///
    /// This is a failure detector, not a synchronisation delay: a live worker
    /// picks the job up as soon as it is queued, and only a pool with no worker
    /// left waits at all.
    const JOB_WAIT: Duration = Duration::from_secs(30);

    /// Poll `counter` to zero within the failure detector, and say which phase
    /// timed out when it does not.
    fn wait_for_zero(counter: &AtomicUsize, what: &str) {
        let deadline = Instant::now() + JOB_WAIT;
        while counter.load(Ordering::Acquire) != 0 {
            assert!(Instant::now() < deadline, "{what}: gauge never settled");
            thread::yield_now();
        }
    }

    /// A panicking job must not cost the pool a worker: after as many panics as
    /// the pool has workers, it still runs a job and still accepts one.
    ///
    /// Mutation evidence: without the worker's `catch_unwind`, every worker
    /// dies of its panic, the last `spawn` fails and the sentinel job never
    /// runs — this test reddens either way.
    #[test]
    fn panicking_jobs_leave_every_worker_alive() {
        let workers = 2;
        let pool = TaskPool::new(workers);
        for _ in 0..workers {
            assert!(
                pool.spawn(JobClass::Interactive, || panic!("job panic"), || {})
                    .is_ok(),
                "a live pool accepts a job"
            );
        }
        let (ran, ran_rx) = std_mpsc::channel();
        assert!(
            pool.spawn(
                JobClass::Interactive,
                move || {
                    let _ = ran.send(());
                },
                || {},
            )
            .is_ok(),
            "the pool still accepts a job after {workers} panicking jobs"
        );
        ran_rx
            .recv_timeout(JOB_WAIT)
            .expect("the pool still runs a job after every worker served a panic");
        // The panic path settles the gauge too (, finding
        // D2): the decrement lives in the job's `Drop`, behind `catch_unwind`,
        // so a job that unwound is still a job that finished. A placement that
        // decremented only on the non-panicking path leaves this gauge high
        // forever, and this is what reddens it.
        wait_for_zero(&pool.pending_counter(), "after contained panics");
    }

    /// The task-boundary counter is one per accepted spawn, and a refused spawn
    /// never crosses a boundary.
    ///
    /// It is the reading the ordinary-CI work gate budgets, so it must be a
    /// count of **accepted** jobs: a request the pool refused was answered by
    /// the caller and never entered a worker, and counting it would let a
    /// regression that double-spawns look like normal scheduling.
    #[test]
    fn task_boundaries_count_accepted_spawns_only() {
        let pool = TaskPool::new(1);
        assert_eq!(pool.task_boundaries(), 0, "a fresh pool crossed none");
        let (ran_tx, ran_rx) = std_mpsc::channel();
        pool.spawn(
            JobClass::Interactive,
            move || {
                let _ = ran_tx.send(());
            },
            || {},
        )
        .expect("a live pool accepts a job");
        ran_rx.recv_timeout(JOB_WAIT).expect("the job runs");
        assert_eq!(
            pool.task_boundaries(),
            1,
            "one accepted spawn is one boundary, whatever the job did"
        );
        let disconnected = TaskPool::disconnected();
        assert!(
            disconnected
                .spawn(JobClass::Interactive, || {}, || {})
                .is_err()
        );
        assert_eq!(
            disconnected.task_boundaries(),
            0,
            "a refused spawn never crossed the boundary"
        );
    }

    /// The unavailable state the request path has to answer rather than die of.
    #[test]
    fn a_pool_without_workers_refuses_jobs() {
        let pool = TaskPool::disconnected();
        let error = pool
            .spawn(JobClass::Interactive, || {}, || {})
            .expect_err("a pool no worker can serve refuses a job");
        assert!(
            error.to_string().contains("no worker"),
            "the refusal says why: {error}"
        );
        // A refused job rolls its increment back before the error leaves: the
        // refusal settles the gauge on its own path (,
        // finding D2). Without the rollback this gauge stays high by one for
        // every refusal the session ever takes.
        assert_eq!(
            pool.pending_counter().load(Ordering::Acquire),
            0,
            "a refused spawn leaves no count behind"
        );
    }

    /// The gauge brackets a job's whole in-flight window — accept to finish —
    /// so it never reads zero while work is outstanding (,
    /// finding D2).
    ///
    /// Mutation evidence: with the job's decrement before its work runs, the
    /// running job has already left the count: the `== 1` assertion here fails
    /// with `0`, deterministically — this test is that mutation's red.
    #[test]
    fn gauge_counts_a_running_job_until_it_finishes() {
        let pool = TaskPool::new(1);
        let depth = pool.pending_counter();
        let (started_tx, started_rx) = std_mpsc::channel();
        let (finish_tx, finish_rx) = std_mpsc::channel::<()>();
        pool.spawn(
            JobClass::Interactive,
            move || {
                started_tx.send(()).expect("test still watching");
                let _ = finish_rx.recv();
            },
            || {},
        )
        .expect("a live pool accepts the job");
        started_rx
            .recv_timeout(JOB_WAIT)
            .expect("the single worker is inside the job");
        assert_eq!(
            depth.load(Ordering::Acquire),
            1,
            "the running job is still counted: its work has not finished"
        );
        let (queued_tx, _queued_rx) = std_mpsc::channel::<()>();
        pool.spawn(
            JobClass::Interactive,
            move || {
                let _ = queued_tx.send(());
            },
            || {},
        )
        .expect("a live pool accepts a second job");
        assert_eq!(
            depth.load(Ordering::Acquire),
            2,
            "queued and running are both counted until each finishes"
        );
        drop(finish_tx);
        wait_for_zero(&depth, "after both jobs settled");
    }

    /// The two gauges the runtime metrics contract reads, over the bounded
    /// queue.
    ///
    /// The contract reports `queued` as `pending - running`, so the rewrite of
    /// the worker loop has to keep both halves: a job a worker has taken is
    /// `running`, a job still in a queue is only `pending`, and the two must
    /// disagree in exactly that way while a worker is busy.
    ///
    /// Mutation evidence: with the running increment left out of `worker_loop`,
    /// the first `running == 1` reading is `0` and this test reddens there
    /// (verified). The decrement's placement — before the job's `Drop` settles
    /// `pending` — is what the contract's `pending >= running` bound needs; that
    /// ordering is stated where the worker loop maintains it rather than pinned
    /// here, because a reading taken inside the two-decrement window is a race a
    /// test cannot schedule.
    #[test]
    fn stats_report_queued_and_running_apart() {
        let pool = TaskPool::with_budget(PoolBudget {
            workers: 1,
            interactive: 4,
            background: 4,
            background_quota: 3,
        });
        assert_eq!(
            pool.stats(),
            PoolStats {
                workers: 1,
                pending: 0,
                running: 0,
            },
            "an idle pool leaves both gauges at zero"
        );
        let (started_tx, started_rx) = std_mpsc::channel();
        let (finish_tx, finish_rx) = std_mpsc::channel::<()>();
        pool.spawn(
            JobClass::Interactive,
            move || {
                started_tx.send(()).expect("test still watching");
                let _ = finish_rx.recv();
            },
            || {},
        )
        .expect("a live pool accepts the job");
        started_rx
            .recv_timeout(JOB_WAIT)
            .expect("the single worker is inside the job");
        let taken = pool.stats();
        assert_eq!(taken.running, 1, "the taken job is the running half");
        assert_eq!(taken.pending, 1, "and it is still the whole gauge as well");
        // The one worker is inside the first job, so the second job cannot be
        // taken: it is queued, which is the reading the contract's subtraction
        // has to reproduce.
        let (queued_tx, _queued_rx) = std_mpsc::channel::<()>();
        pool.spawn(
            JobClass::Interactive,
            move || {
                let _ = queued_tx.send(());
            },
            || {},
        )
        .expect("a live pool accepts a second job");
        let split = pool.stats();
        assert_eq!(
            split.pending, 2,
            "pending counts queued and running together"
        );
        assert_eq!(split.running, 1, "only the taken job is running");
        assert_eq!(pool.queued(), 1, "the second job is still queued");
        assert_eq!(
            split.pending.saturating_sub(split.running),
            pool.queued(),
            "the contract's subtraction is the pool's own queued depth"
        );
        drop(finish_tx);
        wait_for_zero(&pool.pending_counter(), "after both gauges were read apart");
        let drained = pool.stats();
        assert_eq!(drained.running, 0, "no job is left running");
        assert_eq!(drained.pending, 0, "no job is left counted at all");
    }

    /// A worker hot on the queue must never be able to run a job's decrement
    /// before that job's own increment landed — because in the fixed order the
    /// increment precedes the publication that makes the job visible, and the
    /// queue's lock edge carries it to the worker (,
    /// finding D2).
    ///
    /// Mutation evidence: with `spawn` counting *after* the push (the shape this
    /// review blocks), every burst that empties the queue puts the two threads
    /// in a real contest on the same atomic, and the debug build's overflow
    /// check turns a lost contest into a panicked decrement that ends the
    /// worker: this test then stops at the first burst whose jobs stop being
    /// run, or at the settle check. The contest is won by the increment on any
    /// correct build, so the test is green-fast rather than timing-sensitive
    /// for the fixed code; it is the mutation's death-by-a-thousand-frontiers
    /// that this pins, not a wall-clock promise.
    #[test]
    fn a_hot_worker_never_outruns_a_spawns_increment() {
        const BURSTS: usize = 2_000;
        const JOBS_PER_BURST: usize = 50;
        // The whole point is the bracket, not the budget: a queue deep enough
        // to hold a burst whole keeps this test about the race and makes the
        // eviction path unobservable here (it has its own test).
        let pool = TaskPool::with_budget(PoolBudget {
            workers: 1,
            interactive: JOBS_PER_BURST,
            background: 8,
            background_quota: 3,
        });
        let depth = pool.pending_counter();
        let ran = Arc::new(AtomicUsize::new(0));
        for burst in 0..BURSTS {
            for _ in 0..JOBS_PER_BURST {
                let ran = Arc::clone(&ran);
                pool.spawn(
                    JobClass::Interactive,
                    move || {
                        ran.fetch_add(1, Ordering::AcqRel);
                    },
                    || {},
                )
                .expect("a live pool accepts the job");
            }
            // Drain the burst completely: the next burst starts with an idle
            // worker, so every burst recreates the frontier where an
            // after-publish increment could lose the race.
            let want = (burst + 1) * JOBS_PER_BURST;
            let deadline = Instant::now() + JOB_WAIT;
            while ran.load(Ordering::Acquire) < want {
                assert!(
                    Instant::now() < deadline,
                    "burst {burst}: a worker died taking a job whose increment had not landed — {} of {want} jobs ran",
                    ran.load(Ordering::Acquire)
                );
                thread::yield_now();
            }
        }
        wait_for_zero(&depth, "after the hot-worker storm settled");
    }

    /// The gauge bracket is a source-order fact, and it is the one the
    /// happens-before argument rests on: `accept` must increment **before** it
    /// makes the job visible to a worker (the queue push), and a job's
    /// decrement lives in its `Drop`, which the worker runs only after the work
    /// it took returned.
    ///
    /// Why a textual pin next to the behavioural ones: both halves of the
    /// bracket are races, not values. A build that counts after the push
    /// differs from this one only when a hot worker wins a nanoseconds-wide
    /// contest — itself could not provoke that contest in 300k
    /// spawned jobs — so no test running the pool can promise a red. Reading the
    /// source is the promise: moving either atomic operation across its boundary
    /// is this test's mutation, and it reddens every time. The behavioural tests
    /// above (`gauge_counts_a_running_job_until_it_finishes`, and the settle
    /// checks in the panic and refusal tests) are what make the pinned order
    /// semantically load-bearing rather than merely spelled in one place.
    #[test]
    fn accept_counts_before_publishing_and_drop_settles_after_the_job() {
        let source = include_str!("./pool.rs");

        let accept_body = source
            .split("fn accept(")
            .nth(1)
            .and_then(|rest| rest.split("/// The queue-depth gauge").next())
            .expect("accept's body is readable in this file");
        let counted_at = accept_body
            .find("self.shared.pending.fetch_add")
            .expect("accept counts the job");
        let seated_at = accept_body
            .find("queue.push_back(job)")
            .expect("accept seats the job");
        assert!(
            counted_at < seated_at,
            "accept must increment the gauge before the push that makes the \
             job visible, or a hot worker can settle a job that was never counted"
        );

        let drop_body = source
            .split("impl Drop for QueuedJob")
            .nth(1)
            .and_then(|rest| rest.split("/// The pool's shared state").next())
            .expect("the job's Drop is readable in this file");
        let settled_at = drop_body
            .find("self.pending.fetch_sub")
            .expect("the job's Drop settles the gauge");
        let answered_at = drop_body
            .find("settle();")
            .expect("the job's Drop answers an evicted request");
        assert!(
            settled_at < answered_at,
            "the gauge must settle before the settlement runs: the settlement \
             sends a response and may unwind the request's own bookkeeping"
        );

        let worker_body = source
            .split("fn worker_loop(")
            .nth(1)
            .and_then(|rest| rest.split("/// Why [`TaskPool::spawn`] refused").next())
            .expect("the worker loop is readable in this file");
        let contained_at = worker_body
            .find("catch_unwind(AssertUnwindSafe(work))")
            .expect("the worker contains the job's panic");
        let dropped_at = worker_body
            .find("drop(job);")
            .expect("the worker drops the taken job to settle the gauge");
        assert!(
            contained_at < dropped_at,
            "the gauge decrement (the job's Drop) must live behind \
             `catch_unwind` — before it, a panicked job settles nothing"
        );
    }

    /// A full interactive queue neither blocks the enqueue path nor loses the
    /// oldest answer: the oldest queued job is evicted and settled, the new one
    /// is accepted, and the queued depth stays at the configured capacity.
    ///
    /// Mutation evidence: replacing the eviction with a blocking send or with a
    /// silent drop reddens either the settlement count (a request with no
    /// answer), the depth check (the queue growing past its budget), or both.
    #[test]
    fn a_full_queue_evicts_the_oldest_and_never_blocks() {
        // One worker, held inside the first job, so everything else queues.
        let pool = TaskPool::with_budget(PoolBudget {
            workers: 1,
            interactive: 4,
            background: 4,
            background_quota: 3,
        });
        let (hold_tx, hold_rx) = std_mpsc::channel::<()>();
        let running = Arc::new(AtomicBool::new(false));
        let running_flag = Arc::clone(&running);
        pool.spawn(
            JobClass::Interactive,
            move || {
                running_flag.store(true, Ordering::Release);
                let _ = hold_rx.recv();
            },
            || {},
        )
        .expect("the pool accepts the blocking job");
        // The worker must be *inside* the blocking job before the burst starts:
        // while the job is still queued it is the oldest entry and would be the
        // one the first full-queue offer evicts.
        let deadline = Instant::now() + JOB_WAIT;
        while !running.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "the worker entered the job");
            thread::yield_now();
        }
        let settled = Arc::new(AtomicUsize::new(0));
        const OFFERED: usize = 8;
        for _ in 0..OFFERED {
            let settled = Arc::clone(&settled);
            let accepted = pool
                .spawn(
                    JobClass::Interactive,
                    || {},
                    move || {
                        settled.fetch_add(1, Ordering::AcqRel);
                    },
                )
                .is_ok();
            assert!(accepted, "the enqueue path never blocks and never refuses");
        }
        assert_eq!(
            pool.queued(),
            pool.interactive_capacity(),
            "the queue at its capacity stays at its capacity"
        );
        assert!(
            pool.interactive_peak() <= pool.interactive_capacity(),
            "the high-water mark never exceeds the configured capacity"
        );
        assert_eq!(
            settled.load(Ordering::Acquire),
            OFFERED - pool.interactive_capacity(),
            "every job the capacity could not hold was settled exactly once"
        );
        assert_eq!(pool.evictions(), OFFERED - pool.interactive_capacity());
        drop(hold_tx);
        wait_for_zero(&pool.pending_counter(), "after the queue drained");
    }

    /// With both classes queued, the fairness quota decides the order exactly:
    /// `background_quota` interactive pickups, then one background pickup, then
    /// the interactive class again.
    ///
    /// This is the deterministic half of "diagnostics must not starve": a
    /// continuous interactive stream can always be interleaved this way, and
    /// the saturation test above (`a_full_queue_evicts_the_oldest_and_never_blocks`)
    /// pins that the interactive queue cannot grow past its budget to make the
    /// wait unbounded.
    ///
    /// Both queues are **full before the worker is released**: a background hold
    /// job occupies the single worker while the measured jobs are enqueued (it
    /// is picked while the interactive queue is empty, so it leaves the fairness
    /// streak at zero), and the order below is then the cursor's decision
    /// alone. Without that handshake the assertion would also measure whether
    /// the spawning thread happens to outrun the worker's first pickup: the
    /// worker can legitimately drain the interactive queue before the background
    /// job is enqueued, and the run order is then `i,i,i,i,b` (reproduced: 1 red
    /// run in 640 under load, and 3 in 3200).
    ///
    /// Every measured job's *completion* is observed on a channel, so a class
    /// that never gets its turn is reported as such instead of surfacing as an
    /// ordering mismatch.
    ///
    /// Mutation evidence: an unconditional "interactive first" puts every
    /// interactive job before the background one — the run order here is then
    /// `i,i,i,i,b`; every job still completes and still reports already, so the
    /// red is the ordering and not the wait.
    #[test]
    fn the_fairness_quota_serves_background_after_interactive() {
        let quota = 3;
        let pool = TaskPool::with_budget(PoolBudget {
            workers: 1,
            interactive: 64,
            background: 64,
            background_quota: quota,
        });
        let order = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, done_rx) = std_mpsc::channel::<&'static str>();
        // Hold the single worker: while the hold job runs, nothing the test
        // spawns can be picked, so the fairness decision below is taken with
        // both queues already populated.
        let (hold_tx, hold_rx) = std_mpsc::channel::<()>();
        let (holding_tx, holding_rx) = std_mpsc::channel::<()>();
        pool.spawn(
            JobClass::Background,
            move || {
                let _ = holding_tx.send(());
                let _ = hold_rx.recv();
            },
            || {},
        )
        .expect("a live pool accepts the hold job");
        holding_rx
            .recv_timeout(JOB_WAIT)
            .expect("the single worker entered the hold job");
        // Seed the interactive class with a full quota (plus one), then the
        // background job: the quota allows `quota` interactive pickups before
        // the background class is served, so the background job is reached at
        // index `quota`.
        for _ in 0..=quota {
            let order = Arc::clone(&order);
            let done = done_tx.clone();
            pool.spawn(
                JobClass::Interactive,
                move || {
                    order
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .push("interactive");
                    let _ = done.send("interactive");
                },
                || {},
            )
            .expect("a live pool accepts the job");
        }
        let background_order = Arc::clone(&order);
        let background_done = done_tx.clone();
        pool.spawn(
            JobClass::Background,
            move || {
                background_order
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push("background");
                let _ = background_done.send("background");
            },
            || {},
        )
        .expect("a live pool accepts the job");
        drop(done_tx);
        // Only now may the worker move: every measured job is queued, and the
        // order that follows is the fairness cursor's own decision.
        hold_tx.send(()).expect("the hold job is still waiting");
        // The observable end: one completion event per measured job. A job the
        // quota never serves cannot be mistaken for a mis-ordered run.
        for completed in 0..(quota + 2) {
            done_rx.recv_timeout(JOB_WAIT).unwrap_or_else(|error| {
                panic!(
                    "only {completed} of {} jobs completed, so the quota never \
                     reached the background class: {error}",
                    quota + 2
                )
            });
        }
        wait_for_zero(&pool.pending_counter(), "after every job settled");
        let order = order.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(
            order.as_slice(),
            &[
                "interactive",
                "interactive",
                "interactive",
                "background",
                "interactive"
            ],
            "the quota bounds how long the background class waits"
        );
    }

    /// Closing the pool releases every queued job — and therefore every
    /// snapshot `Arc` those jobs held — before `drop` returns, and settles each
    /// one exactly once.
    ///
    /// This is acceptance criterion 5's "pending references reach zero after
    /// shutdown", made structural: the drain happens on the dropping thread,
    /// not as a side effect of some later worker wakeup.
    #[test]
    fn dropping_the_pool_drains_queued_jobs_and_releases_their_references() {
        let pool = TaskPool::with_budget(PoolBudget {
            workers: 1,
            interactive: 4,
            background: 4,
            background_quota: 3,
        });
        // The worker is held, so the rest of the burst can only queue.
        let (hold_tx, hold_rx) = std_mpsc::channel::<()>();
        let running = Arc::new(AtomicBool::new(false));
        let running_flag = Arc::clone(&running);
        pool.spawn(
            JobClass::Interactive,
            move || {
                running_flag.store(true, Ordering::Release);
                let _ = hold_rx.recv();
            },
            || {},
        )
        .expect("the pool accepts the blocking job");
        let deadline = Instant::now() + JOB_WAIT;
        while !running.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "the worker entered the job");
            thread::yield_now();
        }
        // Two queued jobs, each holding a reference the caller still has.
        let held = Arc::new(());
        let settled = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let held = Arc::clone(&held);
            let settled = Arc::clone(&settled);
            pool.spawn(
                JobClass::Background,
                move || {
                    let _ = Arc::strong_count(&held);
                },
                move || {
                    settled.fetch_add(1, Ordering::AcqRel);
                },
            )
            .expect("the pool accepts a queued job");
        }
        assert_eq!(pool.queued(), 2, "both jobs are queued behind the worker");
        assert_eq!(
            Arc::strong_count(&held),
            3,
            "the caller and the two queued jobs hold the reference"
        );
        drop(pool);
        assert_eq!(
            Arc::strong_count(&held),
            1,
            "the drain released every queued job's reference before drop returned"
        );
        assert_eq!(
            settled.load(Ordering::Acquire),
            2,
            "each drained job settled exactly once"
        );
        drop(hold_tx);
    }

    /// The documented defaults are exactly what a session runs with: the worker
    /// count is the caller's, the two queue budgets are the documented
    /// per-worker slots with their floors, and the fairness quota is the
    /// documented share. A change to any
    /// number here is a change to the contract, not an implementation detail.
    #[test]
    fn the_documented_budgets_are_what_a_pool_is_built_with() {
        for workers in [1usize, 2, 8] {
            let budget = PoolBudget::for_workers(workers);
            assert_eq!(budget.workers, workers.max(1));
            assert_eq!(
                budget.interactive,
                (workers.max(1) * PoolBudget::INTERACTIVE_SLOTS_PER_WORKER)
                    .max(PoolBudget::MIN_INTERACTIVE)
            );
            assert_eq!(
                budget.background,
                (workers.max(1) * PoolBudget::BACKGROUND_SLOTS_PER_WORKER)
                    .max(PoolBudget::MIN_BACKGROUND)
            );
            assert_eq!(budget.background_quota, PoolBudget::BACKGROUND_QUOTA);

            let pool = TaskPool::new(workers);
            assert_eq!(pool.workers(), workers.max(1));
            assert_eq!(pool.interactive_capacity(), budget.interactive);
            assert_eq!(pool.background_capacity(), budget.background);
            assert_eq!(pool.background_quota(), budget.background_quota);
            assert_eq!(pool.queued(), 0, "a fresh pool has nothing queued");
            assert_eq!(pool.evictions(), 0);
        }
    }

    /// A cancellation that arrives while a job is still queued settles that job
    /// at the cancellation, frees its slot and never runs its work.
    ///
    /// This is the stale-request half of the interactive budget: a cancelled
    /// request must not keep waiting behind (or ahead of) live work, and it owes
    /// exactly one terminal answer. The work flag is the negative control — a
    /// pool that only marked the job would still run it here and redden the
    /// `ran` assertion.
    #[test]
    fn cancelling_a_queued_job_settles_it_before_a_worker_runs_it() {
        let pool = TaskPool::with_budget(PoolBudget {
            workers: 1,
            interactive: 4,
            background: 4,
            background_quota: 3,
        });
        let (hold_tx, hold_rx) = std_mpsc::channel::<()>();
        let (holding_tx, holding_rx) = std_mpsc::channel::<()>();
        pool.spawn(
            JobClass::Background,
            move || {
                let _ = holding_tx.send(());
                let _ = hold_rx.recv();
            },
            || {},
        )
        .expect("a live pool accepts the hold job");
        holding_rx
            .recv_timeout(JOB_WAIT)
            .expect("the single worker is inside the hold job");

        let key = JobKey::allocate();
        let ran = Arc::new(AtomicBool::new(false));
        let settled = Arc::new(AtomicUsize::new(0));
        let held = Arc::new(());
        let ran_flag = Arc::clone(&ran);
        let settled_flag = Arc::clone(&settled);
        let held_flag = Arc::clone(&held);
        pool.spawn_keyed(
            key,
            JobClass::Interactive,
            move || {
                let _ = Arc::strong_count(&held_flag);
                ran_flag.store(true, Ordering::Release);
            },
            move || {
                settled_flag.fetch_add(1, Ordering::AcqRel);
            },
        )
        .expect("a live pool accepts the keyed job");
        assert_eq!(pool.queued(), 1, "the keyed job is waiting for the worker");
        assert_eq!(
            Arc::strong_count(&held),
            2,
            "the queued job pins its own reference"
        );

        assert!(pool.cancel_queued(key), "the queued job is found");
        assert_eq!(
            settled.load(Ordering::Acquire),
            1,
            "the cancellation is the job's one terminal answer"
        );
        assert_eq!(pool.queued(), 0, "the cancelled job released its slot");
        assert_eq!(pool.cancelled_before_start(), 1);
        assert_eq!(
            pool.evictions(),
            0,
            "a client cancellation is not a capacity eviction"
        );
        assert_eq!(
            Arc::strong_count(&held),
            1,
            "the cancelled job's pinned reference is released at the cancellation"
        );
        assert!(
            !pool.cancel_queued(key),
            "the same key cannot settle a second answer"
        );

        drop(hold_tx);
        wait_for_zero(&pool.pending_counter(), "after the cancellation drained");
        assert!(
            !ran.load(Ordering::Acquire),
            "the cancelled job's work never ran"
        );
        assert_eq!(
            settled.load(Ordering::Acquire),
            1,
            "the job was settled exactly once"
        );
    }

    /// Only a job still in a queue can be cancelled through its key: a job a
    /// worker has taken is running, and the pool never pre-empts it. Its own
    /// checkpoints observe the token instead.
    #[test]
    fn cancelling_a_key_never_preempts_a_running_job() {
        let pool = TaskPool::with_budget(PoolBudget {
            workers: 1,
            interactive: 4,
            background: 4,
            background_quota: 3,
        });
        let key = JobKey::allocate();
        let (started_tx, started_rx) = std_mpsc::channel::<()>();
        let (release_tx, release_rx) = std_mpsc::channel::<()>();
        let ran = Arc::new(AtomicBool::new(false));
        let settled = Arc::new(AtomicUsize::new(0));
        let ran_flag = Arc::clone(&ran);
        let settled_flag = Arc::clone(&settled);
        pool.spawn_keyed(
            key,
            JobClass::Interactive,
            move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                ran_flag.store(true, Ordering::Release);
            },
            move || {
                settled_flag.fetch_add(1, Ordering::AcqRel);
            },
        )
        .expect("a live pool accepts the keyed job");
        started_rx
            .recv_timeout(JOB_WAIT)
            .expect("the worker took the job");

        assert!(
            !pool.cancel_queued(key),
            "a running job is not in either queue"
        );
        assert_eq!(pool.cancelled_before_start(), 0);
        release_tx.send(()).expect("the job is still waiting");
        wait_for_zero(&pool.pending_counter(), "after the running job finished");
        assert!(ran.load(Ordering::Acquire), "the running job ran to an end");
        assert_eq!(
            settled.load(Ordering::Acquire),
            0,
            "a job that ran never calls its settlement"
        );
    }
}
