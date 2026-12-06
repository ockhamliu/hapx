// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Progress observation for one check run.
//!
//! [`CheckObserver`] is the terminal-free seam between the checker and a
//! presentation. `hapx check` is the only consumer today; a test supplies a
//! recording observer. The checker emits only facts it already produced: the
//! phase it entered, the target count the load discovered, each target's slot
//! outcome and diagnostic batch, and the summary the fold computed. Nothing in
//! this module reads a clock, formats a line, probes a terminal or writes a
//! stream, and no decision reads an event: an observer cannot change the
//! schedule, the budget, the diagnostics or the exit code.
//!
//! # The ownership boundary
//!
//! Phase events are emitted by the session thread at the boundary they
//! describe (construction, load, plan, fold/render). A per-target event is
//! emitted by a **batch worker** the moment its target completes — that is the
//! only boundary that makes a single large SCC observable — but the worker
//! never formats or writes anything. It sends a lightweight
//! [`TargetObserver`] message into a bounded channel whose single coordinator
//! thread calls [`CheckObserver::event`]. The worker holds no result or parse
//! lock while sending: the group's result buffer is updated only after the
//! send returns.
//!
//! # Bounds, backpressure and teardown
//!
//! The channel's capacity is the session's worker bound plus two
//! ([`EventSink::start`]). A worker has at most one event outstanding at a
//! time and there are at most `bound` workers, so a send cannot block in the
//! steady state; a blocking send is the safety valve for a consumer slower
//! than the run, not the normal path. The coordinator drains until every
//! sender is dropped, so closing the sink never deadlocks a sender. A
//! panicking observer is contained per event (`catch_unwind`) and never
//! reaches the checker. Dropping the sink joins the coordinator, so a run
//! cannot return with the observer thread still alive.
//!
//! The events carry owned, already-extracted data: a target's display path and
//! its [`CheckDiagnostic`] list (a path, a line, a column, a range, a severity,
//! a code, a message and the bounded excerpt) — never a snapshot, a CST or an
//! inference. The batch is an `Arc` shared with the slot the final report
//! keeps, so an observer costs one reference-count bump per target rather than
//! a copy of every diagnostic; a run without an observer stays the existing
//! path.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::JoinHandle;

use crate::check::session::CheckDiagnostic;

/// The phase of one check the run has entered.
///
/// The phases are the in-process boundaries, not external compile commands:
/// `Initializing` is the root check and project/SDK discovery inside
/// [`CheckSession::new`](crate::check::CheckSession::new), `Loading` is the
/// project load, `Planning` is the module-SCC schedule, `Checking` is the
/// batch workers, and `Finalizing` is the fold, stable sort and render. A
/// phase is announced only when the run really enters it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckPhase {
    /// The session is being built: root check plus project/SDK discovery.
    Initializing,
    /// The project inputs are being loaded and enumerated.
    Loading,
    /// The load is done; the module-SCC schedule is being planned.
    Planning,
    /// The schedule exists; targets are being checked.
    Checking,
    /// Checking is done; the run is folding, sorting and rendering.
    Finalizing,
}

impl CheckPhase {
    /// The stable English spelling a presentation may show.
    pub fn as_str(self) -> &'static str {
        match self {
            CheckPhase::Initializing => "Initializing",
            CheckPhase::Loading => "Loading",
            CheckPhase::Planning => "Planning",
            CheckPhase::Checking => "Checking",
            CheckPhase::Finalizing => "Finalizing",
        }
    }
}

/// What happened to one claimed target.
///
/// The variants mirror the batch's per-target facts. `Checked` and
/// `Unreadable` are **finished**: the target's answer was produced, clean or a
/// read failure. `Cancelled` is a target a worker had claimed when the token
/// stopped its own diagnosis: no answer was produced and it is never counted
/// as checked. A target nobody ever claimed produces no event at all; the
/// summary reports it as unfinished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetOutcome {
    /// The snapshot answered, possibly with an empty diagnostic list (clean).
    Checked,
    /// The target was claimed and the snapshot could not answer for it.
    Unreadable,
    /// The target was claimed, but the cancellation token stopped its pass.
    Cancelled,
}

/// The counts and terms a finished run actually produced.
///
/// Every field is the same fact [`CheckReport`](crate::check::CheckReport)
/// carries: `checked` and `unreadable` are the fold's counts, and a target is
/// finished when it is one of those. The summary is emitted after the fold and
/// the stable sort, so it can never claim more finished targets than the
/// report does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckSummary {
    /// Enumerated check targets.
    pub targets: usize,
    /// Targets whose text and parse config the snapshot answered.
    pub checked: usize,
    /// Targets the snapshot could not answer for.
    pub unreadable: usize,
    /// The run's cancellation token stopped it before every target finished.
    pub cancelled: bool,
    /// A worker set could not be started, so the run is short of a complete
    /// report for a reason that is neither cancellation nor a read failure.
    pub internal_failure: bool,
}

impl CheckSummary {
    /// Targets whose answer was produced (`checked + unreadable`).
    pub fn finished(&self) -> usize {
        self.checked + self.unreadable
    }

    /// Whether the run reached every target without cancellation or an
    /// internal failure.
    pub fn is_complete(&self) -> bool {
        !self.cancelled && !self.internal_failure && self.finished() == self.targets
    }
}

/// One observation of a check run.
///
/// The events borrow the facts the checker already owns; a presentation that
/// needs to keep them past the callback copies them itself.
#[derive(Clone, Copy, Debug)]
pub enum CheckEvent<'a> {
    /// The run entered `phase`.
    PhaseStarted(CheckPhase),
    /// The load finished and enumerated `total` targets. Emitted once per
    /// run, before planning; the total is the same number the report prints.
    TargetsDiscovered(usize),
    /// One claimed target finished. `path` is project-root relative with `/`
    /// separators, `outcome` is the slot fact and `diagnostics` is the same
    /// batch the final report will carry (empty for `Unreadable`/`Cancelled`).
    TargetFinished {
        path: &'a str,
        outcome: TargetOutcome,
        diagnostics: &'a [CheckDiagnostic],
    },
    /// The run folded and sorted its slots. This is the last event of a run.
    RunFinished(CheckSummary),
}

/// A check run's presentation seam.
///
/// Implementations must be cheap per event and must not panic; a panic is
/// contained by [`EventSink`] but loses the remaining target events of the
/// run. `event` is called from the display coordinator thread for target and
/// summary events, and from the session thread for the construction/load
/// phases that happen before that thread exists.
pub trait CheckObserver: Send + Sync {
    /// Observe one event. The data is borrowed for the duration of the call.
    fn event(&self, event: CheckEvent<'_>);
}

impl<F> CheckObserver for F
where
    F: for<'a> Fn(CheckEvent<'a>) + Send + Sync,
{
    fn event(&self, event: CheckEvent<'_>) {
        self(event);
    }
}

/// The session's attached observer.
///
/// A `Debug`-printable newtype so [`CheckSession`](crate::check::CheckSession)
/// keeps its derived `Debug` without exposing a `dyn CheckObserver` to it; the
/// observer is presentation and carries nothing a debug dump should print.
#[derive(Clone)]
pub(crate) struct AttachedObserver(Arc<dyn CheckObserver>);

impl AttachedObserver {
    pub(crate) fn new(observer: Arc<dyn CheckObserver>) -> Self {
        Self(observer)
    }

    pub(crate) fn arc(&self) -> &Arc<dyn CheckObserver> {
        &self.0
    }
}

impl std::fmt::Debug for AttachedObserver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AttachedObserver")
    }
}

/// An event whose data the sink owns, so it can cross to the coordinator
/// thread. The public [`CheckEvent`] is the borrowed view of this value.
#[derive(Debug)]
pub(crate) enum RunEvent {
    PhaseStarted(CheckPhase),
    TargetsDiscovered(usize),
    TargetFinished {
        path: String,
        outcome: TargetOutcome,
        /// The batch is shared with the slot the final report keeps, so an
        /// observer costs one reference-count bump per target, not a copy of
        /// every diagnostic.
        diagnostics: Arc<Vec<CheckDiagnostic>>,
    },
    RunFinished(CheckSummary),
}

impl RunEvent {
    fn view(&self) -> CheckEvent<'_> {
        match self {
            RunEvent::PhaseStarted(phase) => CheckEvent::PhaseStarted(*phase),
            RunEvent::TargetsDiscovered(total) => CheckEvent::TargetsDiscovered(*total),
            RunEvent::TargetFinished {
                path,
                outcome,
                diagnostics,
            } => CheckEvent::TargetFinished {
                path,
                outcome: *outcome,
                diagnostics: diagnostics.as_slice(),
            },
            RunEvent::RunFinished(summary) => CheckEvent::RunFinished(*summary),
        }
    }
}

/// The checker-owned notification coordinator.
///
/// The session holds the sink for one run. All per-target senders are clones
/// of [`TargetObserver`]; dropping the sink drops the session's sender and
/// joins the coordinator once every worker clone is gone. Nothing outside
/// this module observes the channel.
pub(crate) struct EventSink {
    sender: Option<SyncSender<RunEvent>>,
    coordinator: Option<JoinHandle<()>>,
}

impl EventSink {
    /// Start the coordinator over a bounded channel.
    ///
    /// `capacity` is the run's worker bound plus two, so a worker's single
    /// outstanding event always fits while the coordinator drains. The
    /// observer is called on the coordinator thread; a panic in one callback
    /// is contained and the coordinator keeps draining.
    ///
    /// A coordinator thread the OS refuses to create degrades the observation
    /// to "phase events only": the channel's receiver is dropped with the
    /// failed closure, every send returns an error the sink ignores, and the
    /// run is unaffected.
    pub(crate) fn start(observer: Arc<dyn CheckObserver>, capacity: usize) -> EventSink {
        let (sender, receiver) = sync_channel::<RunEvent>(capacity.max(1));
        let spawned = std::thread::Builder::new()
            .name("hapx-check-progress".to_owned())
            .spawn(move || coordinate(receiver, observer));
        match spawned {
            Ok(coordinator) => EventSink {
                sender: Some(sender),
                coordinator: Some(coordinator),
            },
            Err(_) => EventSink {
                sender: Some(sender),
                coordinator: None,
            },
        }
    }

    /// Deliver one event, in order with every other event of the run.
    ///
    /// The send is bounded and blocking by design; the coordinator always
    /// drains, so this never deadlocks. A closed channel (a failed coordinator
    /// thread, or a presentation that is already gone) is not an error: the
    /// run's own result path does not depend on the observer.
    pub(crate) fn send(&self, event: RunEvent) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(event);
        }
    }

    /// The per-target sender handed to the batch workers.
    pub(crate) fn target_observer(&self) -> TargetObserver {
        TargetObserver {
            sender: self.sender.clone(),
        }
    }

    /// Drop the session's sender and wait for the coordinator to drain and
    /// exit. Every [`TargetObserver`] must be gone first, or the wait would
    /// cover events the run has not finished producing; the session drops its
    /// handle before this call.
    pub(crate) fn close(mut self) {
        self.sender.take();
        if let Some(coordinator) = self.coordinator.take() {
            let _ = coordinator.join();
        }
    }
}

impl Drop for EventSink {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(coordinator) = self.coordinator.take() {
            let _ = coordinator.join();
        }
    }
}

/// What a batch worker may send: one finished-target event.
///
/// The handle is cloneable and cheap (a channel sender). It has no formatting
/// methods and no access to the observer, so "workers never write, format or
/// decide" is structural rather than a convention.
#[derive(Clone)]
pub(crate) struct TargetObserver {
    sender: Option<SyncSender<RunEvent>>,
}

impl TargetObserver {
    /// Announce one claimed target's completion.
    ///
    /// Called by the worker after the target's diagnosis returned and before
    /// the answer enters the group's result buffer, so no result lock is held
    /// while sending. The diagnostic batch is an `Arc` clone shared with the
    /// slot, not a copy of the diagnostics.
    pub(crate) fn target_finished(
        &self,
        path: &str,
        outcome: TargetOutcome,
        diagnostics: &Arc<Vec<CheckDiagnostic>>,
    ) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(RunEvent::TargetFinished {
                path: path.to_owned(),
                outcome,
                diagnostics: Arc::clone(diagnostics),
            });
        }
    }
}

/// The coordinator loop: one observer call per event, panics contained.
fn coordinate(receiver: Receiver<RunEvent>, observer: Arc<dyn CheckObserver>) {
    while let Ok(event) = receiver.recv() {
        let view = event.view();
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| observer.event(view)));
        if result.is_err() {
            // A presentation panic is a presentation defect. The checker keeps
            // producing facts the run needs, and the run's own report is
            // unaffected; swallowing the panic here keeps the coordinator
            // draining so a sender can never block on a dead consumer.
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Default)]
    struct Recording {
        events: Mutex<Vec<String>>,
        threads: Mutex<Vec<String>>,
    }

    impl CheckObserver for Recording {
        fn event(&self, event: CheckEvent<'_>) {
            let thread = std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_owned();
            let line = match event {
                CheckEvent::PhaseStarted(phase) => format!("phase:{}", phase.as_str()),
                CheckEvent::TargetsDiscovered(total) => format!("targets:{total}"),
                CheckEvent::TargetFinished {
                    path,
                    outcome,
                    diagnostics,
                } => format!("target:{path}:{outcome:?}:{}", diagnostics.len()),
                CheckEvent::RunFinished(summary) => format!(
                    "finished:{}/{}/{}:{}/{}",
                    summary.finished(),
                    summary.targets,
                    summary.unreadable,
                    summary.cancelled,
                    summary.internal_failure
                ),
            };
            self.events.lock().unwrap().push(line);
            self.threads.lock().unwrap().push(thread);
        }
    }

    fn empty() -> Arc<Vec<CheckDiagnostic>> {
        Arc::new(Vec::new())
    }

    fn sample_diagnostic(path: &str, message: &str) -> CheckDiagnostic {
        CheckDiagnostic {
            path: path.to_owned(),
            line: 1,
            column: 1,
            offset: 0,
            severity: crate::analysis::diagnostics::Severity::Error,
            code: crate::analysis::diagnostics::DiagnosticCode::SyntaxExpressionExpected,
            message: message.to_owned(),
            span: None,
            excerpt: None,
        }
    }

    #[test]
    fn the_coordinator_delivers_in_order_and_on_its_own_thread() {
        let recording = Arc::new(Recording::default());
        let sink = EventSink::start(recording.clone(), 4);
        sink.send(RunEvent::PhaseStarted(CheckPhase::Checking));
        let worker = sink.target_observer();
        worker.target_finished("a.ets", TargetOutcome::Checked, &empty());
        worker.target_finished(
            "b.ets",
            TargetOutcome::Checked,
            &Arc::new(vec![sample_diagnostic("b.ets", "boom")]),
        );
        sink.send(RunEvent::RunFinished(CheckSummary {
            targets: 2,
            checked: 2,
            unreadable: 0,
            cancelled: false,
            internal_failure: false,
        }));
        drop(worker);
        sink.close();

        let events = recording.events.lock().unwrap().clone();
        assert_eq!(
            events,
            vec![
                "phase:Checking".to_owned(),
                "target:a.ets:Checked:0".to_owned(),
                "target:b.ets:Checked:1".to_owned(),
                "finished:2/2/0:false/false".to_owned(),
            ]
        );
        let threads = recording.threads.lock().unwrap().clone();
        assert_eq!(threads[0], "hapx-check-progress");
        assert_eq!(threads[1], "hapx-check-progress");
        assert_eq!(threads[3], "hapx-check-progress");
    }

    #[test]
    fn a_panicking_observer_is_contained_and_the_rest_of_the_run_arrives() {
        struct PanicOnce {
            seen: AtomicUsize,
            events: Mutex<Vec<String>>,
        }
        impl CheckObserver for PanicOnce {
            fn event(&self, event: CheckEvent<'_>) {
                if self.seen.fetch_add(1, Ordering::SeqCst) == 0 {
                    panic!("presentation defect");
                }
                self.events.lock().unwrap().push(format!("{event:?}"));
            }
        }
        let observer = Arc::new(PanicOnce {
            seen: AtomicUsize::new(0),
            events: Mutex::new(Vec::new()),
        });
        let sink = EventSink::start(observer.clone(), 2);
        sink.send(RunEvent::PhaseStarted(CheckPhase::Planning));
        sink.send(RunEvent::TargetsDiscovered(1));
        sink.send(RunEvent::RunFinished(CheckSummary {
            targets: 1,
            checked: 1,
            unreadable: 0,
            cancelled: false,
            internal_failure: false,
        }));
        sink.close();
        assert_eq!(observer.seen.load(Ordering::SeqCst), 3);
        assert_eq!(observer.events.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_slow_consumer_drains_a_bounded_channel_without_losing_or_deadlocking() {
        struct Slow {
            seen: AtomicUsize,
        }
        impl CheckObserver for Slow {
            fn event(&self, _event: CheckEvent<'_>) {
                std::thread::sleep(std::time::Duration::from_millis(2));
                self.seen.fetch_add(1, Ordering::SeqCst);
            }
        }
        let slow = Arc::new(Slow {
            seen: AtomicUsize::new(0),
        });
        // A capacity below the number of events forces a worker to block on
        // `send` while the coordinator is busy; the coordinator's drain is what
        // must release it, so this test fails (hangs) if teardown stops
        // draining before every sender is gone.
        let sink = EventSink::start(slow.clone(), 1);
        let worker = sink.target_observer();
        let sender = std::thread::spawn(move || {
            for index in 0..32 {
                worker.target_finished(
                    &format!("page_{index}.ets"),
                    TargetOutcome::Checked,
                    &empty(),
                );
            }
        });
        sender.join().expect("the worker send completed");
        sink.close();
        assert_eq!(slow.seen.load(Ordering::SeqCst), 32);
    }

    #[test]
    fn a_closed_receiver_never_blocks_a_worker_send() {
        // A coordinator the OS refuses to start leaves no receiver; a send
        // must return immediately with the error the sink ignores.
        let (sender, receiver) = sync_channel::<RunEvent>(1);
        drop(receiver);
        let worker = TargetObserver {
            sender: Some(sender),
        };
        worker.target_finished("a.ets", TargetOutcome::Unreadable, &empty());
    }

    #[test]
    fn the_summary_never_claims_more_finished_targets_than_it_has() {
        let summary = CheckSummary {
            targets: 3,
            checked: 1,
            unreadable: 1,
            cancelled: false,
            internal_failure: false,
        };
        assert_eq!(summary.finished(), 2);
        assert!(!summary.is_complete());
        let complete = CheckSummary {
            targets: 2,
            checked: 1,
            unreadable: 1,
            cancelled: false,
            internal_failure: false,
        };
        assert!(complete.is_complete());
        let cancelled = CheckSummary {
            cancelled: true,
            ..complete
        };
        assert!(!cancelled.is_complete());
    }
}
