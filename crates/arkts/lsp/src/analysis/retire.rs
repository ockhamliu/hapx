//! Retired-generation reclamation for the analysis host.
//!
//! A generation is admitted before it is replaced. [`RetiredGenerations`]
//! reserves a bounded slot, then the publication owner hands the replaced
//! value to a single resident dropper. If no slot can be reserved, publication
//! is refused and the old generation remains current. This makes saturation an
//! observable admission failure rather than an inline `Drop` on the state
//! owner.
//!
//! The pipeline has one fixed queue, one resident thread and one value being
//! dropped at most. A drop panic is contained per value and the worker
//! continues. Shutdown closes admission and detaches the worker; the worker
//! still owns and drops every accepted value, so shutdown never waits for a
//! slow drop and nothing is forgotten.

use std::any::Any;
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Maximum accepted values waiting for the single resident dropper.
pub(super) const RETIRE_QUEUE: usize = 256;

type Retired = Box<dyn Any + Send>;

/// Why a generation publication could not reserve reclamation capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AdmissionError {
    /// Every slot is queued or reserved by another admission.
    Saturated,
    /// The resident dropper could not be started.
    Unavailable,
}

/// Deterministic occupancy of the reclamation pipeline.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct RetireStats {
    /// Values handed to the worker.
    pub retired: u64,
    /// Values whose `Drop` completed without a panic.
    pub dropped: u64,
    /// Values whose `Drop` panicked. The worker remains available.
    pub panics: u64,
    /// Publication admissions refused because every slot was occupied.
    pub rejected_saturated: u64,
    /// Publication admissions refused because no worker was available.
    pub rejected_unavailable: u64,
    /// Values ready for the worker.
    pub queued: usize,
    /// Slots reserved for publications that have not handed over their values.
    pub reserved: usize,
    /// Highest value of `queued + reserved`.
    pub resident_values_peak: usize,
    /// Highest number of values whose `Drop` was active.
    pub running_peak: usize,
    /// Resident dropper threads started by this pipeline.
    pub threads: usize,
}

#[derive(Default)]
struct Counters {
    retired: AtomicU64,
    dropped: AtomicU64,
    panics: AtomicU64,
    rejected_saturated: AtomicU64,
    rejected_unavailable: AtomicU64,
    resident_values_peak: AtomicUsize,
    running: AtomicUsize,
    running_peak: AtomicUsize,
    threads: AtomicUsize,
}

#[derive(Default)]
struct QueueState {
    ready: VecDeque<Retired>,
    reserved: usize,
}

struct Shared {
    state: Mutex<QueueState>,
    changed: Condvar,
    closed: AtomicBool,
    worker_ready: AtomicBool,
    counters: Counters,
    #[cfg(debug_assertions)]
    tap: Mutex<Option<crate::trace::Tap>>,
}

impl Default for Shared {
    fn default() -> Shared {
        Shared {
            state: Mutex::new(QueueState::default()),
            changed: Condvar::new(),
            closed: AtomicBool::new(false),
            worker_ready: AtomicBool::new(false),
            counters: Counters::default(),
            #[cfg(debug_assertions)]
            tap: Mutex::new(None),
        }
    }
}

/// The host's retired-generation pipeline, started on first admission.
pub(super) struct RetiredGenerations {
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
    #[cfg(test)]
    fail_worker_start: AtomicBool,
}

impl Default for RetiredGenerations {
    fn default() -> RetiredGenerations {
        RetiredGenerations {
            shared: Arc::new(Shared::default()),
            worker: Mutex::new(None),
            #[cfg(test)]
            fail_worker_start: AtomicBool::new(false),
        }
    }
}

impl std::fmt::Debug for RetiredGenerations {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RetiredGenerations")
            .field("stats", &self.stats())
            .finish()
    }
}

/// Capacity reserved before a generation publishes.
///
/// The reservation is released for every unused slot when this value drops.
pub(super) struct RetirementPermit {
    shared: Arc<Shared>,
    remaining: usize,
}

impl std::fmt::Debug for RetirementPermit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RetirementPermit")
            .field("remaining", &self.remaining)
            .finish_non_exhaustive()
    }
}

impl RetirementPermit {
    /// Hand one replaced value to the resident dropper.
    ///
    /// The reservation proves that this does not wait and cannot be refused.
    pub(super) fn retire<T: Send + 'static>(&mut self, value: T) {
        self.enqueue(Box::new(value), true);
    }

    fn enqueue(&mut self, value: Retired, counted: bool) {
        assert!(self.remaining > 0, "retirement permit exhausted");
        self.remaining -= 1;
        let shared = &self.shared;
        let mut state = shared.lock_state();
        state.reserved -= 1;
        state.ready.push_back(value);
        let resident = state.ready.len() + state.reserved;
        shared
            .counters
            .resident_values_peak
            .fetch_max(resident, Ordering::AcqRel);
        if counted {
            shared.counters.retired.fetch_add(1, Ordering::AcqRel);
        }
        shared.changed.notify_one();
    }
}

impl Drop for RetirementPermit {
    fn drop(&mut self) {
        if self.remaining == 0 {
            return;
        }
        let mut state = self.shared.lock_state();
        state.reserved -= self.remaining;
        self.remaining = 0;
        self.shared.changed.notify_all();
    }
}

impl RetiredGenerations {
    /// Reserve exactly `count` reclamation slots without waiting.
    ///
    /// A generation publication calls this before it replaces its live state.
    /// A full pipeline therefore rejects the publication while the old value
    /// remains owned by that publication.
    pub(super) fn try_reserve(&self, count: usize) -> Result<RetirementPermit, AdmissionError> {
        self.try_reserve_until(count, Instant::now())
    }

    fn try_reserve_until(
        &self,
        count: usize,
        deadline: Instant,
    ) -> Result<RetirementPermit, AdmissionError> {
        self.ensure_worker()?;
        let mut state = self.shared.lock_state();
        loop {
            if self.shared.closed.load(Ordering::Acquire)
                || !self.shared.worker_ready.load(Ordering::Acquire)
            {
                self.shared
                    .counters
                    .rejected_unavailable
                    .fetch_add(1, Ordering::AcqRel);
                return Err(AdmissionError::Unavailable);
            }
            let occupied = state.ready.len() + state.reserved;
            if occupied.saturating_add(count) <= RETIRE_QUEUE {
                state.reserved += count;
                self.shared
                    .counters
                    .resident_values_peak
                    .fetch_max(occupied + count, Ordering::AcqRel);
                return Ok(RetirementPermit {
                    shared: Arc::clone(&self.shared),
                    remaining: count,
                });
            }
            let now = Instant::now();
            if now >= deadline {
                self.shared
                    .counters
                    .rejected_saturated
                    .fetch_add(1, Ordering::AcqRel);
                return Err(AdmissionError::Saturated);
            }
            let (next, _) = self
                .shared
                .changed
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
        }
    }

    fn ensure_worker(&self) -> Result<(), AdmissionError> {
        let mut worker = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
        if worker.is_some() {
            return Ok(());
        }
        #[cfg(test)]
        if self.fail_worker_start.load(Ordering::Acquire) {
            self.shared
                .counters
                .rejected_unavailable
                .fetch_add(1, Ordering::AcqRel);
            return Err(AdmissionError::Unavailable);
        }
        let shared = Arc::clone(&self.shared);
        let handle = std::thread::Builder::new()
            .name("arkts-retire-dropper".to_owned())
            .spawn(move || drop_loop(shared))
            .map_err(|_| {
                self.shared
                    .counters
                    .rejected_unavailable
                    .fetch_add(1, Ordering::AcqRel);
                AdmissionError::Unavailable
            })?;
        self.shared.worker_ready.store(true, Ordering::Release);
        self.shared.counters.threads.fetch_add(1, Ordering::AcqRel);
        *worker = Some(handle);
        Ok(())
    }

    /// Install the session trace tap for retired-generation drops.
    #[cfg(debug_assertions)]
    pub(super) fn set_tap(&self, tap: crate::trace::Tap) {
        *self
            .shared
            .tap
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(tap);
    }

    /// Wait until every value handed over before this call has finished
    /// dropping.
    ///
    /// The barrier is queued behind those values, so the result is independent
    /// of scheduling. A full queue or expired deadline returns `false`. A
    /// contained drop panic also returns `false`.
    pub(super) fn quiesce(&self, timeout: Duration) -> bool {
        if self.shared.counters.panics.load(Ordering::Acquire) > 0 {
            return false;
        }
        let deadline = Instant::now() + timeout;
        let mut permit = match self.try_reserve_until(1, deadline) {
            Ok(permit) => permit,
            Err(_) => return false,
        };
        let ack = Arc::new((Mutex::new(false), Condvar::new()));
        permit.enqueue(
            Box::new(Barrier {
                ack: Arc::clone(&ack),
            }),
            false,
        );
        drop(permit);

        let (lock, changed) = &*ack;
        let mut done = lock.lock().unwrap_or_else(PoisonError::into_inner);
        while !*done {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            done = changed
                .wait_timeout(done, deadline - now)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        self.shared.counters.panics.load(Ordering::Acquire) == 0
    }

    pub(super) fn stats(&self) -> RetireStats {
        let state = self.shared.lock_state();
        RetireStats {
            retired: self.shared.counters.retired.load(Ordering::Acquire),
            dropped: self.shared.counters.dropped.load(Ordering::Acquire),
            panics: self.shared.counters.panics.load(Ordering::Acquire),
            rejected_saturated: self
                .shared
                .counters
                .rejected_saturated
                .load(Ordering::Acquire),
            rejected_unavailable: self
                .shared
                .counters
                .rejected_unavailable
                .load(Ordering::Acquire),
            queued: state.ready.len(),
            reserved: state.reserved,
            resident_values_peak: self
                .shared
                .counters
                .resident_values_peak
                .load(Ordering::Acquire),
            running_peak: self.shared.counters.running_peak.load(Ordering::Acquire),
            threads: self.shared.counters.threads.load(Ordering::Acquire),
        }
    }

    #[cfg(test)]
    fn with_failed_worker_start() -> RetiredGenerations {
        let retired = RetiredGenerations::default();
        retired.fail_worker_start.store(true, Ordering::Release);
        retired
    }
}

impl Shared {
    fn lock_state(&self) -> MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Barrier {
    ack: Arc<(Mutex<bool>, Condvar)>,
}

fn drop_loop(shared: Arc<Shared>) {
    loop {
        let value = {
            let mut state = shared.lock_state();
            while state.ready.is_empty() && !shared.closed.load(Ordering::Acquire) {
                state = shared
                    .changed
                    .wait(state)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if state.ready.is_empty() && shared.closed.load(Ordering::Acquire) {
                break;
            }
            let value = state.ready.pop_front();
            shared.changed.notify_all();
            value
        };
        let Some(value) = value else {
            continue;
        };
        let value = match value.downcast::<Barrier>() {
            Ok(barrier) => {
                let (lock, changed) = &*barrier.ack;
                *lock.lock().unwrap_or_else(PoisonError::into_inner) = true;
                changed.notify_all();
                continue;
            }
            Err(value) => value,
        };

        let running = shared.counters.running.fetch_add(1, Ordering::AcqRel) + 1;
        shared
            .counters
            .running_peak
            .fetch_max(running, Ordering::AcqRel);
        #[cfg(debug_assertions)]
        let queue_depth = shared.lock_state().ready.len();
        #[cfg(debug_assertions)]
        record_drop(&shared.tap, "host_retire_start", queue_depth);
        let panic = catch_unwind(AssertUnwindSafe(|| drop(value))).is_err();
        if panic {
            shared.counters.panics.fetch_add(1, Ordering::AcqRel);
        } else {
            shared.counters.dropped.fetch_add(1, Ordering::AcqRel);
        }
        #[cfg(debug_assertions)]
        record_drop(&shared.tap, "host_retire_end", queue_depth);
        shared.counters.running.fetch_sub(1, Ordering::AcqRel);
    }
    shared.worker_ready.store(false, Ordering::Release);
    shared.changed.notify_all();
}

#[cfg(debug_assertions)]
fn record_drop(tap: &Mutex<Option<crate::trace::Tap>>, stage: &str, queue_depth: usize) {
    let tap = tap.lock().unwrap_or_else(PoisonError::into_inner).clone();
    if let Some(tap) = tap {
        tap.record(crate::trace::record::stage_with_context(
            stage,
            &serde_json::Value::Null,
            &crate::trace::record::StageContext {
                method: "analysis/retirement",
                revision: 0,
                queue_depth,
                class: Some("background"),
                temperature: Some("cold"),
                gate: None,
            },
        ));
    }
}

impl Drop for RetiredGenerations {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        self.shared.changed.notify_all();
        // Detach rather than join: a slow in-progress Drop must not hold up
        // session shutdown. The worker retains Shared and owns every queued
        // value until it drops it.
        drop(
            self.worker
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Weak;
    use std::sync::mpsc;

    struct PanicDrop;

    impl Drop for PanicDrop {
        fn drop(&mut self) {
            panic!("injected generation drop panic");
        }
    }

    struct BlockingDrop {
        started: Option<mpsc::Sender<()>>,
        release: mpsc::Receiver<()>,
    }

    impl BlockingDrop {
        fn new() -> (BlockingDrop, mpsc::Receiver<()>, mpsc::Sender<()>) {
            let (started_tx, started_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            (
                BlockingDrop {
                    started: Some(started_tx),
                    release: release_rx,
                },
                started_rx,
                release_tx,
            )
        }
    }

    impl Drop for BlockingDrop {
        fn drop(&mut self) {
            if let Some(started) = self.started.take() {
                started.send(()).expect("the test observes the drop");
            }
            let _ = self.release.recv();
        }
    }

    fn wait_until(mut condition: impl FnMut() -> bool, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !condition() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::yield_now();
        }
    }

    fn block_worker(retired: &RetiredGenerations) -> mpsc::Sender<()> {
        let (value, started, release) = BlockingDrop::new();
        let mut permit = retired.try_reserve(1).expect("worker admission");
        permit.retire(value);
        started.recv().expect("the worker begins the blocking drop");
        release
    }

    fn fill_queue(retired: &RetiredGenerations, count: usize) -> Vec<Weak<()>> {
        let mut weak = Vec::with_capacity(count);
        let mut permit = retired.try_reserve(count).expect("queue admission");
        for _ in 0..count {
            let value = Arc::new(());
            weak.push(Arc::downgrade(&value));
            permit.retire(value);
        }
        weak
    }

    #[test]
    fn saturation_refuses_admission_without_dropping_the_candidate() {
        let retired = RetiredGenerations::default();
        let release = block_worker(&retired);
        let weak = fill_queue(&retired, RETIRE_QUEUE);
        let before = retired.stats();

        let candidate = Arc::new(());
        let candidate_weak = Arc::downgrade(&candidate);
        assert_eq!(
            retired.try_reserve(1).unwrap_err(),
            AdmissionError::Saturated
        );
        let after = retired.stats();
        assert_eq!(
            after.rejected_saturated,
            before.rejected_saturated + 1,
            "the refusal is observable"
        );
        assert_eq!(after.rejected_unavailable, 0);
        assert_eq!(after.threads, 1, "one resident worker, not one per value");
        assert_eq!(after.running_peak, 1);
        assert!(after.queued + after.reserved <= RETIRE_QUEUE);
        assert!(
            after.resident_values_peak <= RETIRE_QUEUE,
            "resident values stay bounded: {after:?}"
        );
        assert!(
            candidate_weak.upgrade().is_some(),
            "a refused publication still owns its candidate"
        );
        drop(candidate);

        release.send(()).expect("release the worker");
        assert!(retired.quiesce(Duration::from_secs(30)));
        assert!(weak.iter().all(|value| value.upgrade().is_none()));
        let final_stats = retired.stats();
        assert_eq!(
            final_stats.dropped + final_stats.panics,
            final_stats.retired
        );
        assert_eq!(final_stats.queued, 0);
        assert_eq!(final_stats.reserved, 0);
    }

    #[test]
    fn a_panicking_drop_is_contained_and_later_values_still_drop() {
        let retired = RetiredGenerations::default();
        let mut permit = retired.try_reserve(2).expect("admission");
        permit.retire(PanicDrop);
        let value = Arc::new(());
        let weak = Arc::downgrade(&value);
        permit.retire(value);
        drop(permit);

        wait_until(
            || retired.stats().panics == 1 && retired.stats().dropped == 1,
            "the panic is contained and the next value is dropped",
        );
        assert!(weak.upgrade().is_none());
        assert_eq!(retired.stats().threads, 1);
        assert!(
            !retired.quiesce(Duration::from_secs(5)),
            "a panicked value makes quiescence false"
        );
    }

    #[test]
    fn quiesce_follows_every_prior_value_and_has_a_deadline() {
        let retired = RetiredGenerations::default();
        let release = block_worker(&retired);
        assert!(!retired.quiesce(Duration::ZERO));
        release.send(()).expect("release the worker");
        assert!(retired.quiesce(Duration::from_secs(30)));
    }

    #[test]
    fn concurrent_admissions_have_one_worker_and_exact_accounting() {
        let retired = Arc::new(RetiredGenerations::default());
        let mut handles = Vec::new();
        for _ in 0..8 {
            let retired = Arc::clone(&retired);
            handles.push(std::thread::spawn(move || {
                let mut accepted = 0;
                let mut rejected = 0;
                for _ in 0..64 {
                    loop {
                        match retired.try_reserve(1) {
                            Ok(mut permit) => {
                                permit.retire(());
                                accepted += 1;
                                break;
                            }
                            Err(AdmissionError::Saturated) => {
                                rejected += 1;
                                if rejected > 10_000 {
                                    panic!("the worker made no progress");
                                }
                                std::thread::yield_now();
                            }
                            Err(AdmissionError::Unavailable) => {
                                panic!("the resident worker disappeared")
                            }
                        }
                    }
                }
                (accepted, rejected)
            }));
        }
        let (accepted, refused): (usize, usize) = handles
            .into_iter()
            .map(|handle| handle.join().expect("admission thread"))
            .fold((0, 0), |total, part| (total.0 + part.0, total.1 + part.1));

        assert!(retired.quiesce(Duration::from_secs(30)));
        let stats = retired.stats();
        assert_eq!(accepted, 512);
        assert_eq!(stats.retired, 512);
        assert_eq!(stats.dropped, 512);
        assert_eq!(stats.rejected_saturated, refused as u64);
        assert_eq!(stats.threads, 1);
        assert_eq!(stats.running_peak, 1);
        assert!(stats.resident_values_peak <= RETIRE_QUEUE);
    }

    #[test]
    fn shutdown_detaches_and_the_worker_releases_the_queue() {
        let retired = RetiredGenerations::default();
        let release = block_worker(&retired);
        let weak = fill_queue(&retired, 32);
        drop(retired);
        release.send(()).expect("release the detached worker");
        wait_until(
            || weak.iter().all(|value| value.upgrade().is_none()),
            "the detached worker drains every value",
        );
    }

    #[test]
    fn unavailable_worker_refuses_admission_and_keeps_the_value_owned() {
        let retired = RetiredGenerations::with_failed_worker_start();
        let value = Arc::new(());
        let weak = Arc::downgrade(&value);
        assert_eq!(
            retired.try_reserve(1).unwrap_err(),
            AdmissionError::Unavailable
        );
        assert!(weak.upgrade().is_some());
        assert_eq!(retired.stats().threads, 0);
        assert_eq!(retired.stats().rejected_unavailable, 1);
    }

    #[test]
    fn drop_batches_are_recorded_as_real_host_stages() {
        let directory = tempfile::tempdir().expect("a trace dir");
        let session = crate::trace::Session::start(crate::trace::Options::new(
            directory.path().to_path_buf(),
        ));
        let retired = RetiredGenerations::default();
        retired.set_tap(session.tap(crate::trace::TapSpec::Common));
        let mut permit = retired.try_reserve(4).expect("admission");
        for _ in 0..4 {
            permit.retire(());
        }
        drop(permit);
        assert!(retired.quiesce(Duration::from_secs(30)));
        session.shutdown();

        let mut records = String::new();
        for entry in std::fs::read_dir(directory.path()).expect("the trace root") {
            let entry = entry.expect("a trace entry");
            if entry.path().is_dir() {
                for nested in std::fs::read_dir(entry.path()).expect("a trace sink") {
                    let nested = nested.expect("a trace file");
                    if nested.path().extension().is_some_and(|ext| ext == "jsonl") {
                        records.push_str(&std::fs::read_to_string(nested.path()).expect("read"));
                    }
                }
            }
        }
        assert!(records.contains("\"stage\":\"host_retire_start\""));
        assert!(records.contains("\"stage\":\"host_retire_end\""));
        assert!(records.contains("\"method\":\"analysis/retirement\""));
        assert!(records.contains("\"queue_depth\":"));
    }
}
