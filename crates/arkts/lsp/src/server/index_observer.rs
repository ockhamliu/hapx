//! Persistent-index observation off the state-owner thread.
//!
//! The persistent surface index is derived state: one observation
//! per terminal project publication may load a store, rebuild every module,
//! hash every source and encode every shard. Doing that on the state owner made
//! a publication — and therefore every message behind it — wait for the whole
//! index, which is exactly the interactive-thread heavy work forbids
//! ("不在交互线程重哈希/编码全部索引").
//!
//! [`IndexObserver`] moves that work to one dedicated thread:
//!
//! * the state owner **hands over** an immutable [`AnalysisSnapshot`] and
//!   returns; it never observes, hashes or encodes;
//! * a publication that arrives while an observation is still queued replaces
//!   the queued one (the index is derived state, so only the newest snapshot
//!   matters); the replaced snapshots are handed to the observer, and the
//!   bounded overflow is dropped **outside the queue lock** and counted so a
//!   publication storm cannot pin generations without bound;
//! * the observer publishes the generation's posting and copied stats only
//!   after `observe` returned, so a consumer never sees a posting paired with a
//!   revision the observation did not finish;
//! * the old generation is replaced and reclaimed inside the observation, on
//!   this thread, so a huge retired generation is not freed on the interactive
//!   thread either;
//! * shutdown closes the queue and joins the thread, so the last observation's
//!   store publication completes before the session is gone.
//!
//! Nothing here changes an answer: the posting is an optimisation and the stats
//! are a report. A panicking observation is contained, the previous stats stay
//! published, and the session keeps serving — a measurement must never become
//! a new failure. The observer is only constructed when the persistent-index
//! switch is on (the default is off).

use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;

use crate::analysis::snapshot::AnalysisSnapshot;
use crate::index::persistent_host::{PersistentIndex, PersistentIndexStats, PostingSnapshot};

/// The posting slot the request table clones once per request.
pub(super) type PostingSlot = Arc<Mutex<Option<PostingSnapshot>>>;

/// What the observer thread does with one snapshot.
///
/// Production is [`PersistentIndex`]; the test seam lets a unit test hold the
/// observation open, count replacements and panic on purpose, none of which a
/// real cold rebuild can be made to do deterministically.
pub(super) trait Observer: Send + 'static {
    /// Observe one snapshot and return its copied stats, or `None` when the
    /// observation produced no shape to publish.
    fn observe(&mut self, snapshot: &AnalysisSnapshot) -> Option<PersistentIndexStats>;

    /// The generation's posting, when an observation produced one.
    fn posting(&self) -> Option<PostingSnapshot>;

    #[cfg(debug_assertions)]
    fn observation_work(&self) -> Option<serde_json::Value> {
        None
    }

    /// Whether a generation is already held, making this observation warm.
    ///
    /// The default is `false`, so a stand-in observer reports the cold label it
    /// cannot know better than; production answers from the held generation.
    #[cfg(debug_assertions)]
    fn warm(&self) -> bool {
        false
    }
}

impl Observer for PersistentIndex {
    fn observe(&mut self, snapshot: &AnalysisSnapshot) -> Option<PersistentIndexStats> {
        PersistentIndex::observe(self, snapshot);
        Some(self.stats())
    }

    fn posting(&self) -> Option<PostingSnapshot> {
        self.posting().cloned()
    }

    #[cfg(debug_assertions)]
    fn warm(&self) -> bool {
        self.stats().available
    }

    #[cfg(debug_assertions)]
    fn observation_work(&self) -> Option<serde_json::Value> {
        Some(PersistentIndex::observation_work(self))
    }
}

/// One handed-over observation: the snapshot to observe and where to publish
/// its posting.
struct Observation {
    snapshot: AnalysisSnapshot,
    revision: u64,
    #[cfg(debug_assertions)]
    tap: Option<crate::trace::Tap>,
    /// Test-only drop evidence: the thread that dropped this capture.
    #[cfg(test)]
    dropped_on: Option<Arc<Mutex<Vec<std::thread::ThreadId>>>>,
    /// Test-only drop cost, to prove the hand-over does not wait for a drop.
    #[cfg(test)]
    drop_delay: Option<std::time::Duration>,
    /// Test-only panicking drop, for the reclaimer's containment path.
    #[cfg(test)]
    panic_on_drop: bool,
}

impl Drop for Observation {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some(dropped_on) = &self.dropped_on
            && let Ok(mut threads) = dropped_on.lock()
        {
            threads.push(std::thread::current().id());
        }
        #[cfg(test)]
        if let Some(delay) = self.drop_delay {
            let deadline = std::time::Instant::now() + delay;
            while std::time::Instant::now() < deadline {
                std::hint::spin_loop();
            }
        }
        #[cfg(test)]
        assert!(!self.panic_on_drop, "injected drop panic");
    }
}

/// How many replaced captures are kept in the hand-over queue.
pub(super) const RETIRED_CAPTURES: usize = 4;

/// How many replaced captures the hand-over queue may hold before a publisher
/// waits for the taker to move them aside.
pub(super) const RECLAIM_CAPTURES: usize = 8;

/// How many captures the taker may hold "taken, not yet dropped".
///
/// This is the decoupling budget: the taker moves hand-over captures here and
/// immediately frees the hand-over slot, so a publisher never waits for the
/// dropper's `Drop`. A storm larger than this budget eventually back-pressures
/// the hand-over queue; that bound is explicit and counted
/// (`taken_peak`/`forgotten`).
pub(super) const TAKEN_CAPTURES: usize = 64;

/// The queue state the state owner and the observer share.
#[derive(Default)]
struct Queue {
    /// The newest snapshot, when one is waiting.
    pending: Option<Observation>,
    /// Snapshots replaced before they were observed. Kept for the **observer**
    /// to drop; bounded by [`RETIRED_CAPTURES`].
    retired: Vec<Observation>,
    /// Shutdown: the observer drains `retired` and exits.
    closed: bool,
    /// The observer thread could not be started. Hand-overs are refused and
    /// counted instead of accumulating a queue nobody drains.
    disabled: bool,
}

/// The observer's explicit counters.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ObserverCounters {
    /// Hand-overs that replaced a still-queued capture.
    pub replaced: u64,
    /// Retired captures dropped by the caller because no reclaimer exists.
    pub discarded: u64,
    /// Hand-overs refused because the observer was closed or disabled.
    pub refused: u64,
    /// The highest `retired` length reached.
    pub retired_peak: usize,
    /// Captures the reclaimer thread dropped.
    pub reclaimed: u64,
    /// Captures the reclaimer had to forget after a panic/shutdown overflow.
    pub forgotten: u64,
    /// The highest "taken, not yet dropped" length reached.
    pub taken_peak: usize,
}

struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
    /// The newest revision a caller asked to observe.
    requested: AtomicU64,
    /// The newest revision an observation completed for.
    observed: AtomicU64,
    /// The last successfully observed shape. It starts as the empty shape, so
    /// a report says "enabled, no generation held yet" instead of claiming the
    /// switch is off while the first observation is still queued.
    stats: Mutex<PersistentIndexStats>,
    /// Replaced hand-overs.
    replaced: AtomicU64,
    /// Retired captures the caller had to drop (no reclaimer).
    discarded: AtomicU64,
    /// Hand-overs refused because no observer can run.
    refused: AtomicU64,
    /// The highest number of retired captures retained at once.
    retired_peak: AtomicUsize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The two-stage drop pipeline that owns retired-generation reclamation.
///
/// * The **hand-over** queue is what the publisher writes; its capacity bounds
///   how many captures a publisher may have waiting.
/// * The **taker** thread moves hand-over captures into the drop queue and
///   frees the hand-over slot immediately, so a publisher waits for a *take*,
///   never for a `Drop`.
/// * The **dropper** thread owns the actual `Drop`. Its queue is the explicit
///   "taken, not yet dropped" budget ([`TAKEN_CAPTURES`]).
///
/// A `Drop` panic closes the pipeline and notifies every waiter; captures then
/// presented are forgotten and counted instead of being dropped on the state
/// owner. Shutdown joins the taker (which only moves references) and detaches
/// the dropper, so a huge in-progress `Drop` cannot make session shutdown wait
/// on it; the detached thread finishes reclamation in the background and the
/// count is visible in the observer's stats.
struct ReclaimerShared {
    handover: Mutex<VecDeque<Observation>>,
    handover_ready: Condvar,
    handover_space: Condvar,
    drop_queue: Mutex<VecDeque<Observation>>,
    drop_ready: Condvar,
    drop_space: Condvar,
    /// Shutdown: take what is left and exit.
    closed: AtomicBool,
    /// A `Drop` panicked: stop accepting and forget rather than touch the
    /// state owner.
    panicked: AtomicBool,
    /// Captures actually dropped.
    reclaimed: AtomicU64,
    /// Captures intentionally forgotten after a panic or shutdown overflow.
    forgotten: AtomicU64,
    /// The highest "taken, not yet dropped" length.
    taken_peak: AtomicUsize,
    /// The trace tap carried by the first overflow capture.
    #[cfg(debug_assertions)]
    tap: Mutex<Option<crate::trace::Tap>>,
}

impl ReclaimerShared {
    fn handover(&self) -> MutexGuard<'_, VecDeque<Observation>> {
        self.handover.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn drop_queue(&self) -> MutexGuard<'_, VecDeque<Observation>> {
        self.drop_queue
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.handover_ready.notify_all();
        self.handover_space.notify_all();
        self.drop_ready.notify_all();
        self.drop_space.notify_all();
    }
}

struct Reclaimer {
    shared: Arc<ReclaimerShared>,
    taker: Option<JoinHandle<()>>,
    dropper: Option<JoinHandle<()>>,
}

impl Reclaimer {
    fn start() -> Option<Reclaimer> {
        let shared = Arc::new(ReclaimerShared {
            handover: Mutex::new(VecDeque::new()),
            handover_ready: Condvar::new(),
            handover_space: Condvar::new(),
            drop_queue: Mutex::new(VecDeque::new()),
            drop_ready: Condvar::new(),
            drop_space: Condvar::new(),
            closed: AtomicBool::new(false),
            panicked: AtomicBool::new(false),
            reclaimed: AtomicU64::new(0),
            forgotten: AtomicU64::new(0),
            taken_peak: AtomicUsize::new(0),
            #[cfg(debug_assertions)]
            tap: Mutex::new(None),
        });
        let taker_shared = Arc::clone(&shared);
        let dropper_shared = Arc::clone(&shared);
        let taker = std::thread::Builder::new()
            .name("arkts-index-taker".to_owned())
            .spawn(move || take_loop(taker_shared))
            .ok();
        let dropper = std::thread::Builder::new()
            .name("arkts-index-dropper".to_owned())
            .spawn(move || drop_loop(dropper_shared))
            .ok();
        if taker.is_none() || dropper.is_none() {
            shared.close();
            if let Some(taker) = taker {
                let _ = taker.join();
            }
            return None;
        }
        Some(Reclaimer {
            shared,
            taker,
            dropper,
        })
    }

    /// Hand a batch to the taker. Waits only while the bounded hand-over queue
    /// is full; the taker frees it by moving captures into the drop side.
    fn submit(
        &self,
        overflow: Vec<Observation>,
        #[cfg(debug_assertions)] tap: Option<crate::trace::Tap>,
    ) {
        if overflow.is_empty() {
            return;
        }
        #[cfg(debug_assertions)]
        if let Some(tap) = tap {
            let mut held = self
                .shared
                .tap
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if held.is_none() {
                *held = Some(tap);
            }
        }
        for observation in overflow {
            let mut queue = self.shared.handover();
            while queue.len() >= RECLAIM_CAPTURES && !self.shared.closed.load(Ordering::Acquire) {
                queue = self
                    .shared
                    .handover_space
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if self.shared.closed.load(Ordering::Acquire) {
                drop(queue);
                forget(observation, &self.shared);
                continue;
            }
            queue.push_back(observation);
            self.shared.handover_ready.notify_one();
        }
    }

    #[cfg(test)]
    fn reclaimed(&self) -> u64 {
        self.shared.reclaimed.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn forgotten(&self) -> u64 {
        self.shared.forgotten.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn taken_peak(&self) -> usize {
        self.shared.taken_peak.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn handover_len(&self) -> usize {
        self.shared.handover().len()
    }

    #[cfg(test)]
    fn pending_drops(&self) -> usize {
        self.shared.drop_queue().len()
    }

    #[cfg(test)]
    fn panicked(&self) -> bool {
        self.shared.panicked.load(Ordering::Acquire)
    }
}

fn forget(observation: Observation, shared: &ReclaimerShared) {
    // A panicked/closed pipeline must not drop a generation on the state
    // owner; forgetting is the explicit, counted last resort.
    shared.forgotten.fetch_add(1, Ordering::AcqRel);
    std::mem::forget(observation);
}

impl Drop for Reclaimer {
    fn drop(&mut self) {
        self.shared.close();
        if let Some(taker) = self.taker.take() {
            let _ = taker.join();
        }
        // The dropper may be inside a huge `Drop`. Detach it rather than make
        // session shutdown wait for the reclaim; the thread is bounded by the
        // drop queue it already owns and finishes in the background.
        drop(self.dropper.take());
    }
}

fn take_loop(shared: Arc<ReclaimerShared>) {
    loop {
        let batch = {
            let mut queue = shared.handover();
            while queue.is_empty() && !shared.closed.load(Ordering::Acquire) {
                queue = shared
                    .handover_ready
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            let batch: Vec<Observation> = queue.drain(..).collect();
            if batch.is_empty() && shared.closed.load(Ordering::Acquire) {
                return;
            }
            shared.handover_space.notify_all();
            batch
        };
        for observation in batch {
            let mut drop_queue = shared.drop_queue();
            while drop_queue.len() >= TAKEN_CAPTURES && !shared.closed.load(Ordering::Acquire) {
                drop_queue = shared
                    .drop_space
                    .wait(drop_queue)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if shared.closed.load(Ordering::Acquire) || shared.panicked.load(Ordering::Acquire) {
                drop(drop_queue);
                forget(observation, &shared);
                continue;
            }
            drop_queue.push_back(observation);
            let peak = drop_queue.len();
            shared.taken_peak.fetch_max(peak, Ordering::AcqRel);
            shared.drop_ready.notify_one();
        }
    }
}

fn drop_loop(shared: Arc<ReclaimerShared>) {
    loop {
        let batch = {
            let mut queue = shared.drop_queue();
            while queue.is_empty() && !shared.closed.load(Ordering::Acquire) {
                queue = shared
                    .drop_ready
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            let batch: Vec<Observation> = queue.drain(..).collect();
            if batch.is_empty() && shared.closed.load(Ordering::Acquire) {
                return;
            }
            shared.drop_space.notify_all();
            batch
        };
        #[cfg(debug_assertions)]
        let tap = shared
            .tap
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        #[cfg(debug_assertions)]
        if let Some(tap) = &tap {
            tap.record(crate::trace::record::stage_with_context(
                "reclaim_start",
                &serde_json::Value::Null,
                &crate::trace::record::StageContext {
                    method: "arkts/indexReclaim",
                    revision: 0,
                    queue_depth: shared.drop_queue().len(),
                    class: Some("background"),
                    temperature: Some("cold"),
                    gate: None,
                },
            ));
        }
        let mut iterator = batch.into_iter();
        while let Some(observation) = iterator.next() {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(observation))).is_err()
            {
                shared.panicked.store(true, Ordering::Release);
                shared.close();
                // The remaining captures are not dropped on a thread that just
                // panicked; leak them deliberately and count it.
                for remaining in iterator {
                    forget(remaining, &shared);
                }
                break;
            }
            shared.reclaimed.fetch_add(1, Ordering::AcqRel);
        }
        #[cfg(debug_assertions)]
        if let Some(tap) = &tap {
            tap.record(crate::trace::record::stage_with_context(
                "reclaim_end",
                &serde_json::Value::Null,
                &crate::trace::record::StageContext {
                    method: "arkts/indexReclaim",
                    revision: 0,
                    queue_depth: 0,
                    class: Some("background"),
                    temperature: Some("cold"),
                    gate: None,
                },
            ));
        }
    }
}

/// One session's persistent-index observer thread./// One session's persistent-index observer thread.
pub(super) struct IndexObserver {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    reclaimer: Option<Reclaimer>,
}

impl IndexObserver {
    /// Start the observer over `index`, publishing postings into `posting`.
    ///
    /// A failed thread spawn is not a session failure: the index is derived
    /// state, so the observer is simply absent and the session reports no
    /// observation instead of refusing to start.
    pub(super) fn new(index: PersistentIndex, posting: PostingSlot) -> IndexObserver {
        IndexObserver::with_observer(Box::new(index), posting)
    }

    pub(super) fn with_observer(
        observer: Box<dyn Observer>,
        posting: PostingSlot,
    ) -> IndexObserver {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            ready: Condvar::new(),
            requested: AtomicU64::new(0),
            observed: AtomicU64::new(0),
            stats: Mutex::new(PersistentIndexStats::default()),
            replaced: AtomicU64::new(0),
            discarded: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            retired_peak: AtomicUsize::new(0),
        });
        let worker_shared = Arc::clone(&shared);
        let worker_posting = Arc::clone(&posting);
        let worker = std::thread::Builder::new()
            .name("arkts-index-observer".to_owned())
            .spawn(move || observe_loop(observer, worker_posting, worker_shared))
            .ok();
        if worker.is_none() {
            // No thread to drain a queue: refuse hand-overs instead of growing
            // pending/retired until the session ends.
            shared.lock().disabled = true;
        }
        let reclaimer = worker.as_ref().and_then(|_| Reclaimer::start());
        IndexObserver {
            shared,
            worker,
            reclaimer,
        }
    }

    /// Hand over one published snapshot. Non-blocking: the newest snapshot
    /// replaces any still-queued one and the replaced snapshot is retired to
    /// the observer thread.
    pub(super) fn request(
        &self,
        snapshot: &AnalysisSnapshot,
        #[cfg(debug_assertions)] tap: Option<crate::trace::Tap>,
    ) {
        let observation = Observation {
            snapshot: snapshot.clone(),
            revision: snapshot.revision,
            #[cfg(debug_assertions)]
            tap,
            #[cfg(test)]
            dropped_on: None,
            #[cfg(test)]
            drop_delay: None,
            #[cfg(test)]
            panic_on_drop: false,
        };
        self.enqueue(observation);
    }

    /// Queue one capture, keeping the retained set bounded.
    ///
    /// The replaced capture is normally dropped by the observer. If a
    /// publication storm outruns a long observation, the oldest retained
    /// captures are dropped **after the lock is released** and counted, so the
    /// queue itself can never grow without bound and the state owner never
    /// drops a retired generation while holding the queue lock.
    fn enqueue(&self, observation: Observation) {
        let revision = observation.revision;
        let mut overflow = Vec::new();
        {
            let mut queue = self.shared.lock();
            if queue.closed || queue.disabled {
                self.shared.refused.fetch_add(1, Ordering::AcqRel);
                return;
            }
            if let Some(replaced) = queue.pending.replace(observation) {
                self.shared.replaced.fetch_add(1, Ordering::AcqRel);
                queue.retired.push(replaced);
                while queue.retired.len() > RETIRED_CAPTURES {
                    overflow.push(queue.retired.remove(0));
                }
            }
            let peak = queue.retired.len();
            self.shared.retired_peak.fetch_max(peak, Ordering::AcqRel);
            self.shared.requested.fetch_max(revision, Ordering::AcqRel);
        }
        if !overflow.is_empty() {
            // Outside the lock: a retired generation may be large and the
            // state owner must not hold up the observer's next dequeue. The
            // dedicated reclaimer owns the drop; only a failed reclaimer thread
            // falls back to the publisher, and that fallback is counted.
            #[cfg(debug_assertions)]
            let tap = overflow
                .first()
                .and_then(|observation| observation.tap.clone());
            match &self.reclaimer {
                Some(reclaimer) => {
                    #[cfg(debug_assertions)]
                    reclaimer.submit(overflow, tap);
                    #[cfg(not(debug_assertions))]
                    reclaimer.submit(overflow);
                }
                None => {
                    self.shared
                        .discarded
                        .fetch_add(overflow.len() as u64, Ordering::AcqRel);
                    drop(overflow);
                }
            }
        }
        self.shared.ready.notify_one();
    }

    /// [`request`](Self::request) that reports where the handed-over capture
    /// was eventually dropped.
    ///
    /// Test seam for the "reclaim happens on the observer, not the state
    /// owner" contract: the returned token records every drop of the
    /// observation, including the replacement path.
    #[cfg(test)]
    pub(super) fn request_counted(
        &self,
        snapshot: &AnalysisSnapshot,
    ) -> Arc<Mutex<Vec<std::thread::ThreadId>>> {
        let dropped_on = Arc::new(Mutex::new(Vec::new()));
        let observation = Observation {
            snapshot: snapshot.clone(),
            revision: snapshot.revision,
            #[cfg(debug_assertions)]
            tap: None,
            dropped_on: Some(Arc::clone(&dropped_on)),
            #[cfg(test)]
            drop_delay: None,
            #[cfg(test)]
            panic_on_drop: false,
        };
        self.enqueue(observation);
        dropped_on
    }

    /// [`request`](Self::request) whose capture burns `delay` in `Drop`.
    ///
    /// Test seam for "the queue lock is not held across a retired generation's
    /// drop": a slow drop must not block another thread's queue access.
    #[cfg(test)]
    pub(super) fn request_with_drop_delay(
        &self,
        snapshot: &AnalysisSnapshot,
        delay: std::time::Duration,
    ) {
        let observation = Observation {
            snapshot: snapshot.clone(),
            revision: snapshot.revision,
            #[cfg(debug_assertions)]
            tap: None,
            #[cfg(test)]
            dropped_on: None,
            #[cfg(test)]
            drop_delay: Some(delay),
            #[cfg(test)]
            panic_on_drop: false,
        };
        self.enqueue(observation);
    }

    /// [`request`](Self::request) whose capture panics in `Drop` (test seam).
    #[cfg(test)]
    pub(super) fn request_with_panic_drop(&self, snapshot: &AnalysisSnapshot) {
        let observation = Observation {
            snapshot: snapshot.clone(),
            revision: snapshot.revision,
            #[cfg(debug_assertions)]
            tap: None,
            #[cfg(test)]
            dropped_on: None,
            #[cfg(test)]
            drop_delay: None,
            #[cfg(test)]
            panic_on_drop: true,
        };
        self.enqueue(observation);
    }

    /// An observer whose reclaimer thread could not start (test seam).
    #[cfg(test)]
    pub(super) fn without_reclaimer_for_test(
        observer: Box<dyn Observer>,
        posting: PostingSlot,
    ) -> IndexObserver {
        let mut observer = IndexObserver::with_observer(observer, posting);
        observer.reclaimer = None;
        observer
    }

    /// The observer's explicit counters (test seam).
    #[cfg(test)]
    pub(super) fn counters(&self) -> ObserverCounters {
        ObserverCounters {
            replaced: self.shared.replaced.load(Ordering::Acquire),
            discarded: self.shared.discarded.load(Ordering::Acquire),
            refused: self.shared.refused.load(Ordering::Acquire),
            retired_peak: self.shared.retired_peak.load(Ordering::Acquire),
            reclaimed: self
                .reclaimer
                .as_ref()
                .map_or(0, |reclaimer| reclaimer.reclaimed()),
            forgotten: self
                .reclaimer
                .as_ref()
                .map_or(0, |reclaimer| reclaimer.forgotten()),
            taken_peak: self
                .reclaimer
                .as_ref()
                .map_or(0, |reclaimer| reclaimer.taken_peak()),
        }
    }

    /// Captures already dropped by the reclaimer (test seam).
    #[cfg(test)]
    pub(super) fn reclaimed(&self) -> u64 {
        self.reclaimer
            .as_ref()
            .map_or(0, |reclaimer| reclaimer.reclaimed())
    }

    /// Captures waiting in the reclaimer's hand-over queue (test seam).
    #[cfg(test)]
    pub(super) fn reclaim_queue_len(&self) -> usize {
        self.reclaimer
            .as_ref()
            .map_or(0, |reclaimer| reclaimer.handover_len())
    }

    /// Captures taken but not yet dropped (test seam).
    #[cfg(test)]
    pub(super) fn pending_reclaim_drops(&self) -> usize {
        self.reclaimer
            .as_ref()
            .map_or(0, |reclaimer| reclaimer.pending_drops())
    }

    /// Whether the reclaimer contained a drop panic (test seam).
    #[cfg(test)]
    pub(super) fn reclaimer_panicked(&self) -> bool {
        self.reclaimer
            .as_ref()
            .is_some_and(|reclaimer| reclaimer.panicked())
    }

    /// Retained captures right now (test seam).
    #[cfg(test)]
    pub(super) fn retired_len(&self) -> usize {
        self.shared.lock().retired.len()
    }

    /// Pending captures right now (test seam).
    #[cfg(test)]
    pub(super) fn pending_len(&self) -> usize {
        usize::from(self.shared.lock().pending.is_some())
    }

    /// An observer whose worker could not be started, for the refusal path
    /// (test seam).
    #[cfg(test)]
    pub(super) fn disabled_for_test() -> IndexObserver {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                disabled: true,
                ..Queue::default()
            }),
            ready: Condvar::new(),
            requested: AtomicU64::new(0),
            observed: AtomicU64::new(0),
            stats: Mutex::new(PersistentIndexStats::default()),
            replaced: AtomicU64::new(0),
            discarded: AtomicU64::new(0),
            refused: AtomicU64::new(0),
            retired_peak: AtomicUsize::new(0),
        });
        IndexObserver {
            shared,
            worker: None,
            reclaimer: None,
        }
    }

    /// The last observed shape; the empty shape before the first observation
    /// completes. Never waits for the observer.
    pub(super) fn stats(&self) -> PersistentIndexStats {
        self.shared
            .stats
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Wait until an observation at or after `revision` completed.
    ///
    /// Test and shutdown seam only: production never waits on derived state.
    /// Returns `false` on timeout, so a test cannot hang on a contained
    /// observation panic.
    #[cfg(test)]
    pub(super) fn wait_observed(&self, revision: u64, timeout: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        let mut queue = self.shared.lock();
        loop {
            if self.shared.observed.load(Ordering::Acquire) >= revision {
                return true;
            }
            let now = std::time::Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .shared
                .ready
                .wait_timeout(queue, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            queue = next;
        }
    }
}

impl Drop for IndexObserver {
    fn drop(&mut self) {
        {
            let mut queue = self.shared.lock();
            queue.closed = true;
            // The observer drains these itself; they must not be dropped here.
            self.shared.ready.notify_one();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        if let Some(reclaimer) = self.reclaimer.take() {
            drop(reclaimer);
        }
    }
}

/// The observer thread: wait for the newest snapshot, observe it, publish.
fn observe_loop(mut observer: Box<dyn Observer>, posting: PostingSlot, shared: Arc<Shared>) {
    loop {
        let (observation, retired) = {
            let mut queue = shared.lock();
            loop {
                if queue.closed || queue.disabled {
                    // Drain on this thread, **outside** the queue lock: a
                    // capture and the generation it pins may be large, and the
                    // state owner must not wait on that drop while it holds a
                    // hand-over.
                    let pending = queue.pending.take();
                    let retired = std::mem::take(&mut queue.retired);
                    drop(queue);
                    drop(retired);
                    drop(pending);
                    return;
                }
                if let Some(observation) = queue.pending.take() {
                    // Take the retired captures out under the lock and drop
                    // them after it is released; the state owner's `enqueue`
                    // only ever appends to the (bounded) vector.
                    let retired = std::mem::take(&mut queue.retired);
                    break (observation, retired);
                }
                queue = shared
                    .ready
                    .wait(queue)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };
        drop(retired);
        let revision = observation.revision;
        // A held generation makes this observation warm; the first observation
        // (or one after a cold rebuild) is cold. This is the observer's own
        // fact, not a fixed label.
        #[cfg(debug_assertions)]
        let temperature = if observer.warm() { "hot" } else { "cold" };
        #[cfg(debug_assertions)]
        let tap = observation.tap.clone();
        #[cfg(debug_assertions)]
        if let Some(tap) = &observation.tap {
            tap.record(crate::trace::record::stage_with_context(
                "index_observe_start",
                &serde_json::Value::Null,
                &crate::trace::record::StageContext {
                    method: "arkts/indexObservation",
                    revision,
                    queue_depth: 0,
                    class: Some("background"),
                    temperature: Some(temperature),
                    gate: None,
                },
            ));
        }
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let stats = observer.observe(&observation.snapshot);
            (stats, observer.posting())
        }));
        match outcome {
            Ok((stats, held)) => {
                if let Some(stats) = stats {
                    *shared.stats.lock().unwrap_or_else(PoisonError::into_inner) = stats;
                }
                if let Some(held) = held
                    && let Ok(mut slot) = posting.lock()
                {
                    *slot = Some(held);
                }
            }
            Err(_) => {
                // The observation may have panicked with its own state half
                // updated; reusing it would publish a generation nobody can
                // prove consistent. Mark the observer unavailable, refuse
                // further captures, and let the session keep serving derived
                // state as absent rather than wrong.
                *shared.stats.lock().unwrap_or_else(PoisonError::into_inner) =
                    PersistentIndexStats {
                        available: false,
                        last_failure: Some(
                            "the persistent-index observation panicked; further observations are disabled for this session"
                                .to_owned(),
                        ),
                        ..PersistentIndexStats::default()
                    };
                let retired = {
                    let mut queue = shared.lock();
                    queue.disabled = true;
                    queue.pending = None;
                    std::mem::take(&mut queue.retired)
                };
                drop(retired);
                drop(observation);
                shared.observed.fetch_max(revision, Ordering::AcqRel);
                shared.ready.notify_all();
                return;
            }
        }
        shared.observed.fetch_max(revision, Ordering::AcqRel);
        #[cfg(debug_assertions)]
        if let Some(tap) = &tap {
            let mut fields = crate::trace::record::stage_with_context(
                "index_observe_end",
                &serde_json::Value::Null,
                &crate::trace::record::StageContext {
                    method: "arkts/indexObservation",
                    revision,
                    queue_depth: 0,
                    class: Some("background"),
                    temperature: Some(temperature),
                    gate: None,
                },
            );
            if let Some(work) = observer.observation_work() {
                fields.insert("work".to_owned(), work);
            }
            tap.record(fields);
        }
        // The observed snapshot (and the generation it replaced) is dropped
        // here, on this thread, not on the state owner.
        drop(observation);
        shared.ready.notify_all();
    }
}
