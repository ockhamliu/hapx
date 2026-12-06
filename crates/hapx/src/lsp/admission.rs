// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Bounded admission for the broker's two message boundaries.
//!
//! The broker has exactly two queues whose producers are not the state thread:
//! the **ingress** channel that the client reader and every backend reader feed,
//! and the **per-backend mailbox** in front of a child's stdin. Both carry whole
//! LSP messages, where a message count alone is not a budget: a handful of legal
//! but large messages retains as much memory as thousands of small ones. A
//! [`QueueBudget`] therefore bounds both the message count and the retained
//! payload bytes, and every admission reserves its message's bytes.
//!
//! The policy is deliberately asymmetric, because the producer sides are:
//!
//! - **Readers block.** A reader that cannot admit a message waits for a free
//!   slot and for byte budget to appear. That is backpressure to the client or
//!   to a backend, and it is what makes the retention bound real. A blocked
//!   reader cannot deadlock the broker: the state thread's own writes to the
//!   client go through `lsp_server`'s transport, not through a mailbox.
//! - **The state thread never waits.** It only receives from the ingress
//!   mailbox, and its writes to a backend use [`MailboxSender::try_send`]: a
//!   full backend mailbox is *reported* (and the unresponsive backend is
//!   terminated), never waited on. Replacing `unbounded` with a blocking
//!   `bounded::send` here is exactly the circular wait this policy avoids.
//! - **Nothing is dropped silently.** A blocked reader admits its message once
//!   the state thread has drained the queue; a rejected `try_send` hands the
//!   message back to its caller, which owns the failure policy.
//! - **A message larger than the whole byte budget** is admitted only when the
//!   queue is empty: a single legal message is never starved, it is accounted
//!   as an oversized admission, and it cannot bypass the budget while other
//!   messages are retained.
//! - **Closing the receiver releases every waiter**, so shutdown, a client
//!   disconnect or a killed child ends a session whose queues are full instead
//!   of leaving a reader blocked forever.

use std::{
    collections::BTreeMap,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::Duration,
};

use lsp_server::Message;
use serde_json::Value;

use crate::lsp::{BrokerEvent, ProjectId, backend::BackendPlan};

/// A message-count **and** retained-byte budget for one queue.
///
/// Both bounds are enforced together, so a burst of large messages cannot slip
/// past the byte budget while staying under the count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QueueBudget {
    /// Maximum number of messages the queue retains.
    pub messages: usize,
    /// Maximum retained payload bytes the queue admits.
    pub bytes: usize,
}

impl QueueBudget {
    /// A budget of `messages` messages or `bytes` payload bytes, whichever
    /// binds first.
    ///
    /// # Panics
    ///
    /// Panics if either bound is zero: a queue that can retain nothing cannot
    /// make progress, and a zero byte budget could never admit any message.
    pub const fn new(messages: usize, bytes: usize) -> Self {
        assert!(
            messages > 0,
            "a queue budget needs at least one message slot"
        );
        assert!(bytes > 0, "a queue budget needs at least one byte");
        Self { messages, bytes }
    }
}

/// The ingress budget: the client reader plus every backend reader feed this
/// queue, and the state thread drains it one event per loop iteration.
///
/// 4096 messages is far more than one event-loop turn needs, and 64 MiB bounds
/// what a legal-but-large burst can retain while a slow client keeps the state
/// thread blocked on its own output.
pub const INGRESS_BUDGET: QueueBudget = QueueBudget::new(4096, 64 * 1024 * 1024);

/// The per-backend stdin budget.
///
/// A backend that stops reading its stdin makes that session's writer thread
/// block on the pipe, so this is the window between "the child is slow" and
/// "the broker declares it unresponsive and kills it": 1024 messages or 16 MiB
/// of yet-unwritten output.
pub const BACKEND_STDIN_BUDGET: QueueBudget = QueueBudget::new(1024, 16 * 1024 * 1024);

/// The broker's two admission budgets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrokerBudgets {
    /// The shared ingress queue.
    pub ingress: QueueBudget,
    /// Each backend's stdin mailbox.
    pub backend_stdin: QueueBudget,
}

impl Default for BrokerBudgets {
    fn default() -> Self {
        Self {
            ingress: INGRESS_BUDGET,
            backend_stdin: BACKEND_STDIN_BUDGET,
        }
    }
}

/// The admission counters of one queue at one instant.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueueSnapshot {
    /// Messages the queue retains right now.
    pub retained_messages: usize,
    /// Payload bytes the queue retains right now.
    pub retained_bytes: usize,
    /// Highest retained message count observed over the queue's life.
    pub high_water_messages: usize,
    /// Highest retained payload-byte count observed over the queue's life.
    pub high_water_bytes: usize,
    /// Messages admitted over the queue's whole life.
    pub admitted_messages: usize,
    /// Payload bytes admitted over the queue's whole life.
    pub admitted_bytes: usize,
    /// `try_send`s rejected because the queue had no room.
    pub rejected_messages: usize,
    /// The largest single admitted payload.
    pub largest_message_bytes: usize,
    /// Admitted messages that alone exceeded the queue's byte budget.
    pub oversized_admissions: usize,
}

/// The running counters of one queue, all under one lock.
#[derive(Debug, Default)]
struct Counters {
    retained_messages: usize,
    retained_bytes: usize,
    high_water_messages: usize,
    high_water_bytes: usize,
    admitted_messages: usize,
    admitted_bytes: usize,
    rejected_messages: usize,
    largest_message_bytes: usize,
    oversized_admissions: usize,
    closed: bool,
}

/// The budget and observable counters of one queue.
///
/// Shared between a queue's senders and its receiver, and (for tests) readable
/// through [`AdmissionReport`] while the session runs.
#[derive(Debug)]
pub struct QueueMetrics {
    name: &'static str,
    budget: QueueBudget,
    counters: Mutex<Counters>,
    room: Condvar,
}

impl QueueMetrics {
    fn new(name: &'static str, budget: QueueBudget) -> Self {
        Self {
            name,
            budget,
            counters: Mutex::new(Counters::default()),
            room: Condvar::new(),
        }
    }

    /// The queue's configured budget.
    pub fn budget(&self) -> QueueBudget {
        self.budget
    }

    /// A human-readable name, used in diagnostics.
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The queue's counters right now.
    pub fn snapshot(&self) -> QueueSnapshot {
        let counters = self.lock();
        QueueSnapshot {
            retained_messages: counters.retained_messages,
            retained_bytes: counters.retained_bytes,
            high_water_messages: counters.high_water_messages,
            high_water_bytes: counters.high_water_bytes,
            admitted_messages: counters.admitted_messages,
            admitted_bytes: counters.admitted_bytes,
            rejected_messages: counters.rejected_messages,
            largest_message_bytes: counters.largest_message_bytes,
            oversized_admissions: counters.oversized_admissions,
        }
    }

    fn lock(&self) -> MutexGuard<'_, Counters> {
        // A poisoned lock still has consistent counters: every mutation is a
        // plain increment under it, so recovering the guard is the honest
        // choice for a diagnostic account.
        self.counters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Account one admitted message. The caller holds the lock.
    fn commit(counters: &mut Counters, budget: QueueBudget, bytes: usize) {
        counters.retained_messages += 1;
        counters.retained_bytes += bytes;
        counters.admitted_messages += 1;
        counters.admitted_bytes += bytes;
        counters.high_water_messages = counters.high_water_messages.max(counters.retained_messages);
        counters.high_water_bytes = counters.high_water_bytes.max(counters.retained_bytes);
        counters.largest_message_bytes = counters.largest_message_bytes.max(bytes);
        if bytes > budget.bytes {
            counters.oversized_admissions += 1;
        }
    }

    /// Reserve one slot and `bytes`, waiting for room; `false` when the queue
    /// closed while waiting.
    ///
    /// This is the readers' path: waiting here is backpressure to the message's
    /// source, and the state thread never calls it.
    fn reserve_blocking(&self, bytes: usize) -> bool {
        let mut counters = self.lock();
        while !counters.closed
            && counters.retained_messages > 0
            && (counters.retained_messages >= self.budget.messages
                || counters.retained_bytes.saturating_add(bytes) > self.budget.bytes)
        {
            counters = self
                .room
                .wait(counters)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if counters.closed {
            return false;
        }
        Self::commit(&mut counters, self.budget, bytes);
        true
    }

    /// Reserve one slot and `bytes` without waiting.
    ///
    /// The same escape as [`QueueMetrics::reserve_blocking`] applies: when the
    /// queue is **empty**, one message larger than the whole byte budget is
    /// admitted rather than refused, because refusing it would make a single
    /// legal frame un-sendable — on the backend boundary that would terminate a
    /// healthy child over one oversize message. The admission is recorded as
    /// oversized, so the high-water reading stays honest.
    fn try_reserve(&self, bytes: usize) -> Result<(), Rejection> {
        let mut counters = self.lock();
        if counters.closed {
            return Err(Rejection::Closed);
        }
        let over_budget = counters.retained_bytes.saturating_add(bytes) > self.budget.bytes;
        let count_full = counters.retained_messages >= self.budget.messages;
        if counters.retained_messages > 0 && (count_full || over_budget) {
            counters.rejected_messages += 1;
            return Err(Rejection::Full);
        }
        Self::commit(&mut counters, self.budget, bytes);
        Ok(())
    }

    fn release(&self, bytes: usize) {
        {
            let mut counters = self.lock();
            counters.retained_messages = counters.retained_messages.saturating_sub(1);
            counters.retained_bytes = counters.retained_bytes.saturating_sub(bytes);
        }
        self.room.notify_all();
    }

    fn count_rejected(&self) {
        self.lock().rejected_messages += 1;
    }

    /// Close the queue and release every waiter.
    fn close(&self) {
        {
            let mut counters = self.lock();
            counters.closed = true;
        }
        self.room.notify_all();
    }
}

/// Why a non-blocking admission failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rejection {
    /// The queue had no room (message count or byte budget).
    Full,
    /// The queue's receiver is gone.
    Closed,
}

/// A message that did not enter a mailbox.
#[derive(Debug)]
pub enum AdmissionError<T> {
    /// The queue was full: the message is returned to its caller, which owns
    /// the failure policy for this boundary.
    Full(T),
    /// The mailbox was closed (its receiver is gone).
    Closed(T),
}

/// The sending half of one bounded mailbox.
///
/// Cloning is cheap and every clone shares the queue's account: a mailbox is
/// closed when its last sender and its receiver are gone.
#[derive(Debug)]
pub struct MailboxSender<T> {
    sender: crossbeam_channel::Sender<T>,
    metrics: Arc<QueueMetrics>,
    size: fn(&T) -> usize,
}

impl<T> Clone for MailboxSender<T> {
    fn clone(&self) -> Self {
        Self {
            sender: self.sender.clone(),
            metrics: Arc::clone(&self.metrics),
            size: self.size,
        }
    }
}

impl<T> MailboxSender<T> {
    /// Enqueue `message`, waiting for room when the queue is full.
    ///
    /// Reader threads use this. `Err` returns the message when the mailbox was
    /// closed while waiting (the session is shutting down).
    pub fn send(&self, message: T) -> Result<(), T> {
        let bytes = (self.size)(&message);
        if !self.metrics.reserve_blocking(bytes) {
            return Err(message);
        }
        match self.sender.send(message) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.metrics.release(bytes);
                Err(error.into_inner())
            }
        }
    }

    /// Enqueue `message` without waiting.
    ///
    /// The broker's state thread uses this, so a full backend mailbox can never
    /// stall the event loop.
    pub fn try_send(&self, message: T) -> Result<(), AdmissionError<T>> {
        let bytes = (self.size)(&message);
        if let Err(rejection) = self.metrics.try_reserve(bytes) {
            return Err(match rejection {
                Rejection::Full => AdmissionError::Full(message),
                Rejection::Closed => AdmissionError::Closed(message),
            });
        }
        match self.sender.try_send(message) {
            Ok(()) => Ok(()),
            Err(crossbeam_channel::TrySendError::Full(message)) => {
                // Unreachable while every sender reserves first, but counted so
                // a later change cannot hide a rejection.
                self.metrics.release(bytes);
                self.metrics.count_rejected();
                Err(AdmissionError::Full(message))
            }
            Err(crossbeam_channel::TrySendError::Disconnected(message)) => {
                self.metrics.release(bytes);
                Err(AdmissionError::Closed(message))
            }
        }
    }
}

/// The receiving half of one bounded mailbox.
///
/// Dropping it closes the mailbox and releases every blocked sender.
#[derive(Debug)]
pub struct MailboxReceiver<T> {
    receiver: crossbeam_channel::Receiver<T>,
    metrics: Arc<QueueMetrics>,
    size: fn(&T) -> usize,
}

impl<T> MailboxReceiver<T> {
    /// Receive the next message, blocking until one arrives or the mailbox is
    /// empty and closed.
    pub fn recv(&self) -> Result<T, crossbeam_channel::RecvError> {
        self.receiver.recv().inspect(|message| {
            self.metrics.release((self.size)(message));
        })
    }

    /// Receive the next message within `timeout`.
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<T, crossbeam_channel::RecvTimeoutError> {
        self.receiver.recv_timeout(timeout).inspect(|message| {
            self.metrics.release((self.size)(message));
        })
    }
}

impl<T> Drop for MailboxReceiver<T> {
    fn drop(&mut self) {
        // Release every reader blocked on room: the session is over, so their
        // messages must not wait for a state thread that is gone.
        self.metrics.close();
    }
}

/// Create one bounded mailbox with `budget`, accounted through `metrics`.
pub fn mailbox<T>(
    budget: QueueBudget,
    metrics: Arc<QueueMetrics>,
    size: fn(&T) -> usize,
) -> (MailboxSender<T>, MailboxReceiver<T>) {
    let (sender, receiver) = crossbeam_channel::bounded(budget.messages);
    (
        MailboxSender {
            sender,
            metrics: Arc::clone(&metrics),
            size,
        },
        MailboxReceiver {
            receiver,
            metrics,
            size,
        },
    )
}

/// The admission configuration and meters of one broker session.
#[derive(Debug, Clone, Default)]
pub struct BrokerAdmission {
    /// The session's two budgets.
    pub budgets: BrokerBudgets,
    /// Where the session registers its meters, and where a test reads them.
    pub report: Arc<AdmissionReport>,
}

/// The admission meters of one broker session.
///
/// The meters exist so the budgets are observable with deterministic counters
/// (retained, high-water, admitted and rejected) instead of wall-clock guesses.
/// A hermetic broker test shares one report with [`crate::lsp::server::LspServer`]
/// and reads it while the session runs.
#[derive(Debug, Default)]
pub struct AdmissionReport {
    ingress: Mutex<Option<Arc<QueueMetrics>>>,
    backends: Mutex<BTreeMap<ProjectId, Arc<QueueMetrics>>>,
}

impl AdmissionReport {
    /// The ingress meter, created on first use with `budget`.
    pub fn ingress_meter(&self, budget: QueueBudget) -> Arc<QueueMetrics> {
        let mut ingress = self
            .ingress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(ingress.get_or_insert_with(|| Arc::new(QueueMetrics::new("ingress", budget))))
    }

    /// The stdin meter of `project`, created on first use with `budget`.
    pub fn backend_meter(&self, project: ProjectId, budget: QueueBudget) -> Arc<QueueMetrics> {
        let mut backends = self
            .backends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            backends
                .entry(project)
                .or_insert_with(|| Arc::new(QueueMetrics::new("backend stdin", budget))),
        )
    }

    /// The ingress meter, when this session created one.
    pub fn ingress(&self) -> Option<Arc<QueueMetrics>> {
        self.ingress
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// The stdin meter of `project`, when this session registered one.
    pub fn backend(&self, project: ProjectId) -> Option<Arc<QueueMetrics>> {
        self.backends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&project)
            .cloned()
    }

    /// How many backend meters this session registered.
    pub fn backend_count(&self) -> usize {
        self.backends
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }
}

/// The mailbox a backend plan must give its session's stdin.
///
/// Built here so a hermetic test can shrink a backend's stdin budget without
/// changing production behavior, and so the meter is registered where the
/// session is created rather than where it is configured.
pub fn backend_stdin(plan: &BackendPlan) -> (MailboxSender<Message>, MailboxReceiver<Message>) {
    let metrics = plan
        .admission
        .backend_meter(plan.project, plan.stdin_budget);
    mailbox(plan.stdin_budget, metrics, retained_bytes)
}

/// The payload bytes one LSP message retains.
///
/// Method names, request ids and JSON payloads are counted structurally, with a
/// small fixed cost per value node for the enum tags, headers and map entries
/// that hold them. This is a deterministic budget estimate, **not** an
/// allocator measurement: it never serializes a second copy of the message, and
/// it is what the mailbox accounting and the recorded high-water both use.
pub fn retained_bytes(message: &Message) -> usize {
    /// Fixed retained cost of one value node or message envelope.
    const NODE: usize = 48;

    fn node_bytes(value: &Value) -> usize {
        match value {
            Value::Null | Value::Bool(_) => NODE,
            Value::Number(number) => NODE + number.to_string().len(),
            Value::String(text) => NODE + text.len(),
            Value::Array(items) => NODE + items.iter().map(node_bytes).sum::<usize>(),
            Value::Object(entries) => {
                NODE + entries
                    .iter()
                    .map(|(key, value)| NODE + key.len() + node_bytes(value))
                    .sum::<usize>()
            }
        }
    }

    match message {
        Message::Request(request) => NODE + request.method.len() + node_bytes(&request.params),
        Message::Response(response) => {
            NODE + match &response.response_result {
                Ok(result) => node_bytes(result),
                Err(error) => {
                    NODE + error.message.len() + error.data.as_ref().map_or(0, node_bytes)
                }
            }
        }
        Message::Notification(notification) => {
            NODE + notification.method.len() + node_bytes(&notification.params)
        }
    }
}

/// The payload bytes one broker event retains.
pub fn retained_event_bytes(event: &BrokerEvent) -> usize {
    match event {
        BrokerEvent::Client(message) | BrokerEvent::Backend { message, .. } => {
            retained_bytes(message)
        }
        BrokerEvent::BackendStreamClosed { .. }
        | BrokerEvent::BackendExited { .. }
        | BrokerEvent::ClientClosed => 48,
    }
}

#[cfg(test)]
mod tests {
    //! Deterministic admission tests: a released gate stands in for a slow
    //! consumer, so every assertion is about counts and bytes, never wall clock.

    use std::{
        sync::mpsc,
        thread::{self, JoinHandle},
        time::Instant,
    };

    use super::*;

    /// Join `handle` within `bound`, failing instead of hanging the suite.
    fn join_within<T>(handle: JoinHandle<T>, bound: Duration) -> T {
        let started = Instant::now();
        while !handle.is_finished() {
            assert!(
                started.elapsed() < bound,
                "a mailbox waiter did not return within {bound:?}"
            );
            thread::sleep(Duration::from_millis(1));
        }
        handle.join().expect("the mailbox thread must not panic")
    }

    fn size_of_usize(value: &usize) -> usize {
        *value
    }

    fn metrics(budget: QueueBudget) -> Arc<QueueMetrics> {
        Arc::new(QueueMetrics::new("test", budget))
    }

    #[test]
    fn retained_bytes_counts_payload_and_scales_with_the_text() {
        let small = Message::Notification(lsp_server::Notification::new(
            "textDocument/publishDiagnostics".to_owned(),
            serde_json::json!({ "diagnostics": [] }),
        ));
        let large = Message::Notification(lsp_server::Notification::new(
            "textDocument/publishDiagnostics".to_owned(),
            serde_json::json!({ "diagnostics": [{ "message": "x".repeat(4096) }] }),
        ));
        assert!(
            retained_bytes(&large) > retained_bytes(&small) + 4000,
            "a 4 KiB payload must be visible in the account: {} vs {}",
            retained_bytes(&large),
            retained_bytes(&small)
        );
        assert!(retained_bytes(&small) > 0);
    }

    #[test]
    fn a_large_message_cannot_bypass_the_byte_budget() {
        // Four message slots, but only 300 payload bytes: the byte budget binds
        // long before the count does.
        let budget = QueueBudget::new(4, 300);
        let metrics = metrics(budget);
        let (sender, receiver) = mailbox(budget, Arc::clone(&metrics), size_of_usize);

        assert!(sender.try_send(100).is_ok());
        assert!(sender.try_send(100).is_ok());
        // The third small message still fits by count, but not by bytes.
        assert!(matches!(
            sender.try_send(150),
            Err(AdmissionError::Full(150))
        ));
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.retained_messages, 2);
        assert_eq!(snapshot.retained_bytes, 200);
        assert!(snapshot.retained_bytes <= budget.bytes);
        assert_eq!(snapshot.rejected_messages, 1);

        // Draining frees exactly what was retained.
        assert_eq!(receiver.recv().unwrap(), 100);
        assert!(sender.try_send(150).is_ok(), "room returned with the bytes");
        assert_eq!(metrics.snapshot().retained_bytes, 250);
    }

    #[test]
    fn a_message_larger_than_the_budget_waits_for_an_empty_queue() {
        let budget = QueueBudget::new(4, 100);
        let metrics = metrics(budget);
        let (sender, receiver) = mailbox(budget, Arc::clone(&metrics), size_of_usize);
        let (result_tx, result_rx) = mpsc::channel();

        assert!(sender.try_send(10).is_ok());
        let blocking = sender.clone();
        let blocked = thread::spawn(move || {
            // 500 bytes alone exceed the 100-byte budget: it may proceed only
            // once nothing else is retained, so it must still be waiting here.
            let outcome = blocking.send(500);
            let _ = result_tx.send(outcome.is_ok());
        });
        thread::sleep(Duration::from_millis(50));
        assert!(
            result_rx.try_recv().is_err(),
            "an oversized message must not jump ahead of a retained message"
        );

        assert_eq!(receiver.recv().unwrap(), 10);
        assert!(
            result_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "an empty queue accepts one oversized message instead of starving it"
        );
        join_within(blocked, Duration::from_secs(5));
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.retained_messages, 1);
        assert_eq!(snapshot.oversized_admissions, 1);
        assert_eq!(snapshot.largest_message_bytes, 500);
    }

    /// The non-blocking path must not refuse a single oversize message on an
    /// empty queue, and must still refuse it while something is retained
    #[test]
    fn an_empty_queue_admits_one_oversized_message_through_try_send() {
        let budget = QueueBudget::new(4, 100);
        let metrics = metrics(budget);
        let (sender, receiver) = mailbox(budget, Arc::clone(&metrics), size_of_usize);

        assert!(
            sender.try_send(500).is_ok(),
            "an empty queue admits one message larger than its byte budget"
        );
        let accepted = metrics.snapshot();
        assert_eq!(accepted.admitted_messages, 1);
        assert_eq!(accepted.admitted_bytes, 500);
        assert_eq!(accepted.retained_bytes, 500);
        assert_eq!(
            accepted.oversized_admissions, 1,
            "the escape is accounted, not hidden"
        );
        assert_eq!(accepted.rejected_messages, 0);

        // While that message is retained the queue is non-empty, so the same
        // shape is refused: the escape is for an empty queue only.
        assert!(matches!(
            sender.try_send(500),
            Err(AdmissionError::Full(500))
        ));
        assert_eq!(metrics.snapshot().rejected_messages, 1);

        // Draining frees exactly what was retained, and the escape returns.
        assert_eq!(receiver.recv().unwrap(), 500);
        let drained = metrics.snapshot();
        assert_eq!(drained.retained_messages, 0);
        assert_eq!(drained.retained_bytes, 0);
        assert!(sender.try_send(500).is_ok());
    }

    #[test]
    fn a_blocked_reader_admits_everything_once_the_consumer_drains() {
        // Two slots: the producer is forced to wait, and every message is
        // admitted exactly once (nothing is dropped, nothing is lost).
        let budget = QueueBudget::new(2, 1024);
        let metrics = metrics(budget);
        let (sender, receiver) = mailbox(budget, Arc::clone(&metrics), size_of_usize);
        let producer = thread::spawn(move || {
            for index in 0..50 {
                assert!(
                    sender.send(index).is_ok(),
                    "the mailbox closed before message {index}"
                );
            }
        });

        // Consume slowly but completely; the retained count never exceeds the
        // budget while the producer keeps producing.
        let mut received = Vec::new();
        for _ in 0..50 {
            received.push(receiver.recv().unwrap());
            let snapshot = metrics.snapshot();
            assert!(
                snapshot.retained_messages <= budget.messages,
                "retained {} messages for a {}-message budget",
                snapshot.retained_messages,
                budget.messages
            );
            assert!(snapshot.retained_bytes <= budget.bytes);
        }
        assert_eq!(received, (0..50).collect::<Vec<usize>>());
        join_within(producer, Duration::from_secs(5));
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.admitted_messages, 50);
        assert_eq!(snapshot.rejected_messages, 0, "blocking send never drops");
        assert!(
            snapshot.high_water_messages <= budget.messages,
            "the retained count never exceeds the budget: {}",
            snapshot.high_water_messages
        );
        assert_eq!(snapshot.retained_messages, 0);
        assert_eq!(snapshot.retained_bytes, 0);
    }

    #[test]
    fn a_slow_consumer_keeps_retention_flat_while_production_grows() {
        // The regression: total production grows, retained stays at the bound.
        let budget = QueueBudget::new(3, 4096);
        let metrics = metrics(budget);
        let (sender, receiver) = mailbox(budget, Arc::clone(&metrics), size_of_usize);
        let producer_metrics = Arc::clone(&metrics);
        let producer = thread::spawn(move || {
            for index in 0..1000 {
                assert!(sender.send(index).is_ok());
            }
            producer_metrics.snapshot()
        });

        // Hold the consumer until the producer has run well past the budget.
        thread::sleep(Duration::from_millis(50));
        let snapshot = metrics.snapshot();
        assert_eq!(
            snapshot.retained_messages, budget.messages,
            "a held consumer leaves the queue exactly at its bound"
        );
        assert_eq!(snapshot.high_water_messages, budget.messages);
        assert_eq!(
            snapshot.retained_bytes, snapshot.high_water_bytes,
            "retained bytes stay at the observed high-water"
        );

        // Drain; the producer finishes and the account returns to zero.
        for _ in 0..1000 {
            receiver.recv().unwrap();
        }
        join_within(producer, Duration::from_secs(10));
        let final_snapshot = metrics.snapshot();
        assert_eq!(final_snapshot.admitted_messages, 1000);
        assert_eq!(final_snapshot.high_water_messages, budget.messages);
        assert_eq!(final_snapshot.retained_messages, 0);
        assert_eq!(final_snapshot.retained_bytes, 0);
    }

    #[test]
    fn dropping_the_receiver_releases_blocked_senders_and_reservers() {
        let budget = QueueBudget::new(1, 64);
        let metrics = metrics(budget);
        let (sender, receiver) = mailbox(budget, Arc::clone(&metrics), size_of_usize);
        // Fill the single slot; a second `try_send` is rejected by count, and
        // two blocking senders now wait for room.
        assert!(sender.try_send(1).is_ok());
        let (done_tx, done_rx) = mpsc::channel();
        let mut waiters = Vec::new();
        for _ in 0..2 {
            let sender = sender.clone();
            let done_tx = done_tx.clone();
            waiters.push(thread::spawn(move || {
                let _ = done_tx.send(sender.send(7).is_err());
            }));
        }
        assert!(
            done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "both senders must be waiting while the queue is full"
        );

        drop(receiver);
        for _ in 0..2 {
            assert!(
                done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
                "a closed mailbox releases its senders with an error"
            );
        }
        for waiter in waiters {
            join_within(waiter, Duration::from_secs(5));
        }
    }

    #[test]
    fn a_closed_mailbox_rejects_a_reservation_without_a_consumer() {
        let budget = QueueBudget::new(2, 128);
        let metrics = metrics(budget);
        let (sender, receiver) = mailbox(budget, Arc::clone(&metrics), size_of_usize);
        drop(receiver);
        assert!(matches!(sender.try_send(1), Err(AdmissionError::Closed(1))));
        assert!(matches!(sender.send(1), Err(1)));
        // A closed mailbox admits nothing, so the account stays empty.
        assert_eq!(metrics.snapshot().retained_messages, 0);
        assert_eq!(metrics.snapshot().admitted_messages, 0);
    }

    #[test]
    fn the_report_keys_meters_by_boundary_and_project() {
        let report = AdmissionReport::default();
        let ingress = report.ingress_meter(QueueBudget::new(8, 1024));
        assert_eq!(ingress.name(), "ingress");
        // The first budget wins: the meter is created once per session.
        assert!(Arc::ptr_eq(
            &ingress,
            &report.ingress_meter(QueueBudget::new(1, 1))
        ));
        assert!(report.backend(ProjectId(0)).is_none());
        let backend = report.backend_meter(ProjectId(0), QueueBudget::new(2, 64));
        assert_eq!(backend.budget(), QueueBudget::new(2, 64));
        assert_eq!(report.backend_count(), 1);
        assert!(Arc::ptr_eq(
            &backend,
            &report.backend(ProjectId(0)).unwrap()
        ));
        assert!(report.backend(ProjectId(1)).is_none());
    }
}
