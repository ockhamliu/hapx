//! The 1/2/4/8 mixed-load scheduling acceptance for.
//!
//! One workload is run through the **production** [`TaskPool`] at every worker
//! count the issue names. Every worker is held, both queues are filled to their
//! explicit budgets, part of the interactive class is cancelled while queued,
//! and one live interactive request is added afterwards. The harness records
//! queue wait, cancellation latency, the interactive request's turn-around,
//! background progress and the pool's own gauges, then gates the properties the
//! numbers are not allowed to violate:
//!
//! * every accepted job reaches exactly one terminal state, and the client
//!   cancellation path is counted separately from a capacity eviction;
//! * the queues never exceed their budgets and no job is retried
//!   (`task_boundaries` equals the accepted spawns);
//! * background work always completes (no starvation under the interactive
//!   class), and the cancelled jobs release their payloads and slots;
//! * a cancelled queued request is settled at the cancellation, not when a
//!   worker eventually becomes free.
//!
//! # What this harness does not decide
//!
//! The recorded milliseconds are descriptive, not a verdict: no absolute queue
//! wait, cancellation or interactive deadline is asserted. The frozen
//! fixed-machine budgets and the release matrix belong to /, and a
//! debug-build reading here is not a claim about those numbers. The control
//! reads while the workers are saturated are a failure detector for a blocked
//! scheduler, not a latency target.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::time::{Duration, Instant};

use arkts_lsp::cancel::CancelToken;
use arkts_lsp::server::{JobClass, JobKey, PoolBudget, TaskPool};

/// The worker counts the issue's comparison names.
const WORKERS: [usize; 4] = [1, 2, 4, 8];

/// The synthetic payload one in-flight job pins. The harness reports the pinned
/// bytes it created; it does not read the process's heap.
const PAYLOAD_BYTES: usize = 4 * 1024;

/// A failure detector, not a synchronisation delay: a live pool finishes the
/// workload as soon as the barrier opens.
const FAILURE_WAIT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Terminal {
    /// The job ran and answered.
    Answered,
    /// The job was removed from its queue by the client's cancellation.
    CancelledBeforeStart,
    /// The job reached a worker with an already-cancelled token.
    CancelledAtPickup,
}

#[derive(Debug)]
struct Observation {
    id: usize,
    class: &'static str,
    terminal: Terminal,
    accepted: Instant,
    started: Option<Instant>,
    ended: Instant,
}

#[test]
fn the_mixed_load_keeps_its_bounds_and_terminals_at_every_worker_count() {
    let mut lines = Vec::new();
    for workers in WORKERS {
        lines.push(run_one(workers));
    }
    for line in lines {
        eprintln!("{line}");
    }
}

/// One mixed-load round; returns its descriptive line.
fn run_one(workers: usize) -> String {
    let budget = PoolBudget::for_workers(workers);
    let pool = TaskPool::with_budget(budget);
    let (sender, receiver) = mpsc::channel::<Observation>();
    let next_id = Arc::new(AtomicUsize::new(1));
    let pinned = Arc::new(AtomicUsize::new(0));

    // Hold every worker so the measured jobs can only queue.
    let release = Arc::new(Barrier::new(workers + 1));
    let (started_sender, started_receiver) = mpsc::channel::<()>();
    for _ in 0..workers {
        let release = Arc::clone(&release);
        let started_sender = started_sender.clone();
        pool.spawn(
            JobClass::Background,
            move || {
                let _ = started_sender.send(());
                release.wait();
            },
            || {},
        )
        .expect("a live pool accepts the hold job");
    }
    drop(started_sender);
    for index in 0..workers {
        started_receiver
            .recv_timeout(FAILURE_WAIT)
            .unwrap_or_else(|error| {
                panic!("only {index} of {workers} workers entered their hold job: {error}")
            });
    }

    // Exactly fill the interactive queue: half removed by key, the rest kept
    // queued with a cancelled token, plus one live request.
    let removed_total = budget.interactive / 2;
    let pickup_total = budget.interactive - removed_total - 1;
    assert_eq!(
        removed_total + pickup_total + 1,
        budget.interactive,
        "the round fills the interactive queue exactly"
    );

    let removed_work_ran = Arc::new(AtomicBool::new(false));
    let mut removed_keys = Vec::with_capacity(removed_total);
    for _ in 0..removed_total {
        let key = JobKey::allocate();
        removed_keys.push(key);
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        let accepted = Instant::now();
        let pinned = Arc::clone(&pinned);
        let sender = sender.clone();
        let payload = Arc::new(vec![0u8; PAYLOAD_BYTES]);
        let settlement_payload = Arc::clone(&payload);
        let work_ran = Arc::clone(&removed_work_ran);
        pinned.fetch_add(1, Ordering::Relaxed);
        pool.spawn_keyed(
            key,
            JobClass::Interactive,
            move || {
                work_ran.store(true, Ordering::Release);
            },
            move || {
                let _ = settlement_payload.len();
                pinned.fetch_sub(1, Ordering::Relaxed);
                let _ = sender.send(Observation {
                    id,
                    class: "interactive",
                    terminal: Terminal::CancelledBeforeStart,
                    accepted,
                    started: None,
                    ended: Instant::now(),
                });
            },
        )
        .expect("a live pool accepts the keyed job");
    }
    // Cancelled while queued but not removed: the pickup path must observe the
    // token and terminate without presenting the work as an answer.
    for _ in 0..pickup_total {
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        let accepted = Instant::now();
        let token = CancelToken::new();
        token.cancel();
        let pinned = Arc::clone(&pinned);
        let sender = sender.clone();
        let payload = Arc::new(vec![0u8; PAYLOAD_BYTES]);
        pinned.fetch_add(1, Ordering::Relaxed);
        let work_token = token.clone();
        let work_payload = Arc::clone(&payload);
        pool.spawn_keyed(
            JobKey::allocate(),
            JobClass::Interactive,
            move || {
                let _ = work_payload.len();
                pinned.fetch_sub(1, Ordering::Relaxed);
                let terminal = if work_token.is_cancelled() {
                    Terminal::CancelledAtPickup
                } else {
                    Terminal::Answered
                };
                let _ = sender.send(Observation {
                    id,
                    class: "interactive",
                    terminal,
                    accepted,
                    started: Some(Instant::now()),
                    ended: Instant::now(),
                });
            },
            || panic!("a job that reached a worker must not run its settlement"),
        )
        .expect("a live pool accepts the keyed job");
    }

    // The one live interactive request: it must be answered, not evicted.
    let live_id = next_id.fetch_add(1, Ordering::Relaxed);
    let live_accepted = Instant::now();
    let live_token = CancelToken::new();
    let live_pinned = Arc::clone(&pinned);
    let live_sender = sender.clone();
    let live_payload = Arc::new(vec![0u8; PAYLOAD_BYTES]);
    live_pinned.fetch_add(1, Ordering::Relaxed);
    pool.spawn_keyed(
        JobKey::allocate(),
        JobClass::Interactive,
        move || {
            let _ = live_payload.len();
            live_pinned.fetch_sub(1, Ordering::Relaxed);
            let terminal = if live_token.is_cancelled() {
                Terminal::CancelledAtPickup
            } else {
                Terminal::Answered
            };
            let _ = live_sender.send(Observation {
                id: live_id,
                class: "interactive",
                terminal,
                accepted: live_accepted,
                started: Some(Instant::now()),
                ended: Instant::now(),
            });
        },
        || panic!("the live request must reach a worker, not its settlement"),
    )
    .expect("a live pool accepts the live request");

    // Background work fills its own budget; none of it may starve.
    for _ in 0..budget.background {
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        let accepted = Instant::now();
        let pinned = Arc::clone(&pinned);
        let sender = sender.clone();
        let payload = Arc::new(vec![0u8; PAYLOAD_BYTES]);
        pinned.fetch_add(1, Ordering::Relaxed);
        pool.spawn_keyed(
            JobKey::allocate(),
            JobClass::Background,
            move || {
                let _ = payload.len();
                pinned.fetch_sub(1, Ordering::Relaxed);
                let _ = sender.send(Observation {
                    id,
                    class: "background",
                    terminal: Terminal::Answered,
                    accepted,
                    started: Some(Instant::now()),
                    ended: Instant::now(),
                });
            },
            || panic!("a background job must run, not be evicted"),
        )
        .expect("a live pool accepts the background job");
    }

    let queued = pool.queued();
    assert_eq!(
        queued,
        budget.interactive + budget.background,
        "both queues are full before the workers move"
    );
    assert_eq!(
        pool.interactive_peak(),
        budget.interactive,
        "the interactive high-water mark is its budget, never above it"
    );
    assert!(
        pool.background_peak() <= budget.background,
        "the background high-water mark never exceeds its budget"
    );
    let stats = pool.stats();
    assert_eq!(stats.running, workers, "every worker is still held");
    assert_eq!(
        stats.pending,
        workers + budget.interactive + budget.background,
        "pending brackets the holds and the whole queued workload"
    );
    let peak_pinned = budget.interactive + budget.background;
    assert_eq!(
        pinned.load(Ordering::Acquire),
        peak_pinned,
        "every queued job pins exactly the payload the harness gave it"
    );
    // Remove the cancelled half now that the whole interactive budget is
    // queued, so the high-water reading above is the real saturation shape.
    for key in removed_keys {
        assert!(
            pool.cancel_queued(key),
            "a job spawned and not yet taken is still queued"
        );
    }
    let mut cancelled = Vec::with_capacity(removed_total);
    for _ in 0..removed_total {
        cancelled.push(
            receiver
                .recv_timeout(FAILURE_WAIT)
                .expect("a cancelled queued job is settled at the cancellation"),
        );
    }
    assert!(
        !removed_work_ran.load(Ordering::Acquire),
        "a cancelled-before-start job never runs its work"
    );
    assert_eq!(
        pool.cancelled_before_start(),
        removed_total,
        "the pool counts the client-cancelled queued jobs"
    );
    assert_eq!(
        pool.evictions(),
        0,
        "a client cancellation is not a capacity eviction"
    );
    assert_eq!(
        pool.queued(),
        budget.interactive - removed_total + budget.background,
        "only the removed jobs left the queue"
    );

    assert!(
        receiver.try_recv().is_err(),
        "no measured work ran while every worker was held"
    );

    // The control plane must keep answering while the workers are saturated:
    // this is a failure detector for a blocked scheduler, not a latency target.
    let control_started = Instant::now();
    for _ in 0..100 {
        let _ = pool.stats();
        let _ = pool.queued();
        let _ = pool.evictions();
    }
    assert!(
        control_started.elapsed() < FAILURE_WAIT,
        "control reads are not blocked by saturated workers"
    );

    let released_at = Instant::now();
    release.wait();

    let remaining = pickup_total + 1 + budget.background;
    let mut observations = cancelled;
    for index in 0..remaining {
        observations.push(receiver.recv_timeout(FAILURE_WAIT).unwrap_or_else(|error| {
            panic!("only {index} of {remaining} remaining jobs finished after the release: {error}")
        }));
    }

    let mut by_id = HashMap::new();
    for observation in &observations {
        assert!(
            by_id.insert(observation.id, observation).is_none(),
            "request {} reached more than one terminal state",
            observation.id
        );
    }
    let count = |terminal: Terminal| {
        observations
            .iter()
            .filter(|observation| observation.terminal == terminal)
            .count()
    };
    assert_eq!(
        count(Terminal::CancelledBeforeStart),
        removed_total,
        "every removed job is counted once as cancelled-before-start"
    );
    assert_eq!(
        count(Terminal::CancelledAtPickup),
        pickup_total,
        "the queued jobs with a cancelled token terminate without being answered"
    );
    assert_eq!(
        count(Terminal::Answered),
        1 + budget.background,
        "the live interactive request and every background job are answered"
    );
    assert_eq!(
        observations.len(),
        removed_total + pickup_total + 1 + budget.background,
        "one terminal per accepted job"
    );

    assert_eq!(
        pool.task_boundaries(),
        workers + removed_total + pickup_total + 1 + budget.background,
        "one accepted spawn is one task boundary: no retry storm"
    );
    assert_eq!(pool.evictions(), 0, "the exact-fill round evicts nothing");
    assert_eq!(pool.queued(), 0, "the queues drain");
    // The worker settles `running`/`pending` after the job's closure returns,
    // so the last observation may land a few instructions before the gauges do.
    let settled = Instant::now() + FAILURE_WAIT;
    while pool.stats().pending != 0 {
        assert!(
            Instant::now() < settled,
            "the pool gauges never returned to zero: {:?}",
            pool.stats()
        );
        std::thread::yield_now();
    }
    assert_eq!(
        pool.stats(),
        arkts_lsp::server::PoolStats {
            workers,
            pending: 0,
            running: 0,
        },
        "both gauges return to zero"
    );
    assert_eq!(
        pinned.load(Ordering::Acquire),
        0,
        "every payload is released at its terminal state"
    );

    let cancel_latency = observations
        .iter()
        .filter(|observation| observation.terminal == Terminal::CancelledBeforeStart)
        .map(|observation| observation.ended - observation.accepted)
        .max()
        .expect("the round cancelled at least one queued job");
    let queue_wait = observations
        .iter()
        .filter(|observation| observation.terminal == Terminal::Answered)
        .map(|observation| {
            observation.started.expect("answered jobs started") - observation.accepted
        })
        .max()
        .expect("the round answered at least one job");
    let live_turnaround = observations
        .iter()
        .find(|observation| observation.id == live_id)
        .map(|observation| observation.ended - observation.accepted)
        .expect("the live request has a terminal state");
    let background_end = observations
        .iter()
        .filter(|observation| observation.class == "background")
        .map(|observation| observation.ended)
        .max()
        .expect("the round queued background work");
    let background_throughput =
        budget.background as f64 / (background_end - released_at).as_secs_f64();

    format!(
        "workers={workers} interactive={} background={} cancelled_before_start={} \
         cancel_latency_max_us={} queue_wait_max_us={} interactive_turnaround_us={} \
         background_completed={} background_throughput_per_s={:.1} \
         peak_pending={} peak_pinned_jobs={peak_pinned} peak_pinned_bytes={}",
        budget.interactive,
        budget.background,
        removed_total,
        cancel_latency.as_micros(),
        queue_wait.as_micros(),
        live_turnaround.as_micros(),
        budget.background,
        background_throughput,
        stats.pending,
        peak_pinned * PAYLOAD_BYTES,
    )
}

/// The **pool-level** control plane under a saturated pool.
///
/// This is deliberately a stand-in, not the production state owner: the test
/// thread only calls the production `TaskPool`'s control APIs. It measures that
/// the pool's queue operations stay responsive while every worker is held, and
/// it must not be read as a production state-thread gate. The production
/// detector for a long step on `ServerState`/`dispatch` — with a real injected
/// computation and a negative control — is
/// `server::dispatch::tests::a_long_state_owner_step_is_detected_by_the_production_watchdog`.
#[test]
fn the_pool_control_plane_answers_under_saturation() {
    /// A control command the state thread has to answer.
    enum Control {
        Snapshot,
        Cancel(JobKey),
        Quit,
    }

    let workers = 4;
    let budget = PoolBudget::for_workers(workers);
    let pool = Arc::new(TaskPool::with_budget(budget));
    let release = Arc::new(Barrier::new(workers + 1));
    let (started_sender, started_receiver) = mpsc::channel::<()>();
    for _ in 0..workers {
        let release = Arc::clone(&release);
        let started_sender = started_sender.clone();
        pool.spawn(
            JobClass::Background,
            move || {
                let _ = started_sender.send(());
                release.wait();
            },
            || {},
        )
        .expect("a live pool accepts the hold job");
    }
    drop(started_sender);
    for index in 0..workers {
        started_receiver
            .recv_timeout(FAILURE_WAIT)
            .unwrap_or_else(|error| panic!("only {index} of {workers} workers started: {error}"));
    }

    // Fill the interactive budget so the control thread has queued work to
    // remove, and keep the keys for the cancel commands.
    let mut keys = Vec::with_capacity(budget.interactive);
    for _ in 0..budget.interactive {
        let key = JobKey::allocate();
        keys.push(key);
        pool.spawn_keyed(key, JobClass::Interactive, || {}, || {})
            .expect("a live pool accepts the queued job");
    }
    assert_eq!(pool.queued(), budget.interactive);

    let (commands, command_rx) = mpsc::channel::<Control>();
    let (acknowledged, ack_rx) = mpsc::channel::<()>();
    let state_pool = Arc::clone(&pool);
    let state = std::thread::spawn(move || {
        while let Ok(command) = command_rx.recv() {
            match command {
                Control::Snapshot => {
                    let _ = state_pool.stats();
                    let _ = state_pool.queued();
                    let _ = state_pool.interactive_peak();
                }
                Control::Cancel(key) => {
                    state_pool.cancel_queued(key);
                }
                Control::Quit => break,
            }
            let _ = acknowledged.send(());
        }
    });

    let respond = |command: Control| {
        let started = Instant::now();
        commands.send(command).expect("the state thread is alive");
        ack_rx
            .recv_timeout(FAILURE_WAIT)
            .expect("the state thread answers a control command");
        started.elapsed()
    };

    let mut control_max = Duration::ZERO;
    for key in keys.into_iter().take(budget.interactive / 2) {
        control_max = control_max.max(respond(Control::Cancel(key)));
    }
    for _ in 0..50 {
        control_max = control_max.max(respond(Control::Snapshot));
    }
    assert!(
        control_max < FAILURE_WAIT,
        "the state thread answered while every worker was held: {control_max:?}"
    );
    // Cancelling half the interactive budget freed exactly those slots.
    assert_eq!(pool.queued(), budget.interactive - budget.interactive / 2);
    assert_eq!(pool.cancelled_before_start(), budget.interactive / 2);
    assert_eq!(pool.evictions(), 0, "control cancellation is not eviction");

    // An interactive request queued behind the saturation is still answered
    // after the release, within the failure wait rather than an SLO.
    let live_started = Instant::now();
    let (live_done, live_rx) = mpsc::channel::<()>();
    pool.spawn(
        JobClass::Interactive,
        move || {
            let _ = live_done.send(());
        },
        || panic!("the live request must run, not be evicted"),
    )
    .expect("a live pool accepts the live request");
    release.wait();
    live_rx
        .recv_timeout(FAILURE_WAIT)
        .expect("the live interactive request completes");
    let interactive_max = live_started.elapsed();
    assert!(
        interactive_max < FAILURE_WAIT,
        "interactive max stays inside the failure timeout: {interactive_max:?}"
    );

    let deadline = Instant::now() + FAILURE_WAIT;
    while pool.stats().pending != 0 {
        assert!(
            Instant::now() < deadline,
            "the pool drains after the release: {:?}",
            pool.stats()
        );
        std::thread::yield_now();
    }
    commands
        .send(Control::Quit)
        .expect("the state thread is alive");
    state.join().expect("the state thread joins");
    eprintln!(
        "workers={workers} control_commands=51+{} control_max_us={} interactive_max_us={} \
         cancelled={} evictions={}",
        budget.interactive / 2,
        control_max.as_micros(),
        interactive_max.as_micros(),
        pool.cancelled_before_start(),
        pool.evictions(),
    );
}
