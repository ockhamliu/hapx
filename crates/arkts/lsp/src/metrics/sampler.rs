//! The sampling worker: a bounded queue and a sink, off the state-owner thread.
//!
//! The memory-statistics sampler exists only when a session asked for it
//! When the level is [`Level::Off`](crate::metrics::Level::Off)
//! there is no [`Sampler`], and therefore no worker thread, no timer, no queue
//! and no sink — not an idle one, none at all. That is the `off` contract: the
//! sampler's own machinery costs exactly zero because it was never built.
//!
//! # Why the timer is on the state-owner thread and the worker is not
//!
//! A business-object reading needs the [`AnalysisHost`], which is not `Sync` and
//! lives on the state owner. So the **collection** runs there, on the message
//! loop's own tick discipline, and the sampler worker owns the other half:
//! rendering and the sink write. That split is what keeps formatting and a
//! possibly-slow sink off the loop, and it is the reason `off` can stop the log
//! formatting as well as the reads.
//!
//! # Two channels, one output per interval
//!
//! A sink is handed the whole [`RuntimeStats`] document and renders **its own**
//! channel, so the two outputs cost what they claim:
//!
//! * [`LogMessageSink`] — the default — renders the bounded one-line summary
//!   ([`crate::metrics::summary`]) and sends it as the LSP protocol's
//!   `window/logMessage` notification. The session's log is therefore something
//!   a real client receives, on the one channel the server already has;
//! * [`JsonlSink`] — selected when the session is verbose — writes the summary
//!   line and the full structured document as one JSON line each to stderr,
//!   which is where the structured form belongs (stdout is the protocol).
//!
//! Neither renders inside the allocator, neither blocks the state owner, and
//! neither writes to stdout.
//!
//! # Failure policy
//!
//! The queue is bounded and `submit` never blocks: a full queue drops the
//! sample and counts it. A sink that refuses a write (a closed client channel,
//! a closed pipe) or a document that will not serialize records the reason and
//! stops the worker; later submits count as dropped. Neither path returns an
//! error to the caller and neither touches the session: a broken report is a
//! diagnosis, never a service failure.
//!
//! [`AnalysisHost`]: crate::analysis::host::AnalysisHost

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use crate::metrics::contract::RuntimeStats;
use crate::metrics::summary::{LOG_MESSAGE_METHOD, summary};

/// How many un-written snapshots the queue may hold.
///
/// Deliberately tiny: a sample describes an instant, only the newest ones are
/// worth writing, and the state owner must never wait for the sink. Four slots
/// absorb a slow sink across a few intervals; beyond that the sample is dropped
/// and counted, which is visible in the next sample's `samples_dropped` gauge.
pub const SAMPLER_QUEUE_CAPACITY: usize = 4;

/// The sampler's own counters as one write sees them.
///
/// Carried into the sink so the line a session logs can say how many documents
/// were dropped — an observable back-pressure reading, rather than a counter
/// only a test could see.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SamplerGauges {
    /// Documents handed to the sink before this one.
    pub written: u64,
    /// Documents dropped because the queue was full or the worker had stopped.
    pub dropped: u64,
}

/// Where the sampler's documents go.
///
/// A sink is a trait so a test can record into memory or fail on demand without
/// a pipe, a file, or a second process, and so the same worker can feed the LSP
/// log channel or the structured JSONL line. A sink renders its own channel and
/// owns its own format; the `Err` text is what the sampler records, and it is
/// never surfaced as a session error.
pub trait Sink: Send {
    /// Write one document, together with this worker's own gauges.
    fn write(&mut self, stats: &RuntimeStats, sampler: SamplerGauges) -> Result<(), String>;
}

/// The default channel: the LSP protocol's `window/logMessage`.
///
/// The summary is bounded (see [`crate::metrics::summary`]) so a rate-limited
/// log stays rate-limited in bytes as well as in messages. A client that has
/// gone away closes the channel, which is a sink failure: the worker records it
/// and stops, and the session is otherwise unaffected.
pub struct LogMessageSink {
    sender: crossbeam_channel::Sender<lsp_server::Message>,
}

impl LogMessageSink {
    /// Send the summary on `sender`, the connection's outgoing channel.
    pub fn new(sender: crossbeam_channel::Sender<lsp_server::Message>) -> LogMessageSink {
        LogMessageSink { sender }
    }
}

impl Sink for LogMessageSink {
    fn write(&mut self, stats: &RuntimeStats, sampler: SamplerGauges) -> Result<(), String> {
        let message = summary(stats, sampler);
        let notification = lsp_server::Notification::new(
            LOG_MESSAGE_METHOD.to_owned(),
            lsp_types::LogMessageParams {
                typ: lsp_types::MessageType::LOG,
                message,
            },
        );
        self.sender
            .send(lsp_server::Message::Notification(notification))
            .map_err(|error| format!("sending {LOG_MESSAGE_METHOD} failed: {error}"))
    }
}

/// The structured channel: the summary line and the whole document on stderr.
///
/// stderr and not stdout, because the session's stdout is the LSP protocol.
/// Both lines are flushed immediately: a buffered report that only appears on
/// exit is not a live sample.
pub struct JsonlSink;

impl Sink for JsonlSink {
    fn write(&mut self, stats: &RuntimeStats, sampler: SamplerGauges) -> Result<(), String> {
        use std::io::Write;
        let document = stats
            .to_json()
            .map_err(|error| format!("serialize failed: {error}"))?;
        let mut stderr = std::io::stderr().lock();
        writeln!(stderr, "{}", summary(stats, sampler))
            .map_err(|error| format!("writing the summary failed: {error}"))?;
        writeln!(stderr, "{document}")
            .map_err(|error| format!("writing the document failed: {error}"))?;
        stderr
            .flush()
            .map_err(|error| format!("flushing stderr failed: {error}"))
    }
}

/// What [`Sampler::submit`] did with one document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Submit {
    /// The document is on the queue for the worker.
    Queued,
    /// The queue was full, so the document was dropped and counted.
    Dropped,
    /// The worker is gone (its sink failed, or the sampler is shutting down).
    Stopped,
}

/// The sampler's own gauges, for the report and for tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SamplerStats {
    /// Documents handed to the sink.
    pub written: u64,
    /// Documents dropped because the queue was full or the worker had stopped.
    pub dropped: u64,
    /// Whether the worker has stopped (a sink or serialization failure, or
    /// shutdown).
    pub stopped: bool,
}

/// The bounded sampling worker.
#[derive(Debug)]
pub struct Sampler {
    /// `None` after [`shutdown`](Self::shutdown): dropping the sender is what
    /// closes the channel and ends the worker's `recv` loop, so shutdown takes
    /// it instead of leaving a live sender behind.
    sender: Option<crossbeam_channel::Sender<RuntimeStats>>,
    worker: Option<JoinHandle<()>>,
    written: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
    failure: Arc<Mutex<Option<String>>>,
}

impl Sampler {
    /// Start the worker over `sink`.
    ///
    /// The thread is named so a diagnostic can attribute it, and its whole job
    /// is `recv` → render → write. It exits when the sender is dropped, when a
    /// write fails, or when a document will not serialize.
    pub fn start(sink: Box<dyn Sink>) -> Sampler {
        let (sender, receiver) = crossbeam_channel::bounded::<RuntimeStats>(SAMPLER_QUEUE_CAPACITY);
        let written = Arc::new(AtomicU64::new(0));
        let dropped = Arc::new(AtomicU64::new(0));
        let failure = Arc::new(Mutex::new(None));
        let worker_written = Arc::clone(&written);
        let worker_dropped = Arc::clone(&dropped);
        let worker_failure = Arc::clone(&failure);
        let worker = thread::Builder::new()
            .name("arkts-lsp-metrics".to_owned())
            .spawn(move || {
                let mut sink = sink;
                while let Ok(stats) = receiver.recv() {
                    let gauges = SamplerGauges {
                        written: worker_written.load(Ordering::Relaxed),
                        dropped: worker_dropped.load(Ordering::Relaxed),
                    };
                    match sink.write(&stats, gauges) {
                        Ok(()) => {
                            worker_written.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(error) => {
                            record_failure(&worker_failure, format!("sink write failed: {error}"));
                            return;
                        }
                    }
                }
            })
            .expect("spawning the memory-stats worker thread");
        Sampler {
            sender: Some(sender),
            worker: Some(worker),
            written,
            dropped,
            failure,
        }
    }

    /// Hand one document to the worker. Never blocks.
    pub fn submit(&self, stats: RuntimeStats) -> Submit {
        let Some(sender) = &self.sender else {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return Submit::Stopped;
        };
        match sender.try_send(stats) {
            Ok(()) => Submit::Queued,
            Err(crossbeam_channel::TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                Submit::Dropped
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                Submit::Stopped
            }
        }
    }

    /// The sampler's own gauges.
    pub fn stats(&self) -> SamplerStats {
        SamplerStats {
            written: self.written.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            stopped: self.worker.is_none(),
        }
    }

    /// Why the worker stopped, when it stopped of its own accord.
    pub fn failure(&self) -> Option<String> {
        self.failure.lock().ok().and_then(|slot| slot.clone())
    }

    /// Stop the worker and wait for it.
    ///
    /// Dropping the sender is what ends the worker's `recv` loop; the join then
    /// waits for the last document it already holds. Called from `Drop`, so a
    /// session that ends any way at all leaves no detached sampler thread. A
    /// second call is a no-op.
    pub fn shutdown(&mut self) {
        self.sender = None;
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn record_failure(slot: &Mutex<Option<String>>, reason: String) {
    if let Ok(mut slot) = slot.lock()
        && slot.is_none()
    {
        *slot = Some(reason);
    }
}

/// A sink that records every summary line in memory.
///
/// Test-support only, but it lives here because the `Sink` trait is the
/// contract it exercises.
#[derive(Debug, Clone, Default)]
pub struct RecordingSink {
    lines: Arc<Mutex<Vec<String>>>,
}

impl RecordingSink {
    /// A fresh in-memory sink.
    pub fn new() -> RecordingSink {
        RecordingSink::default()
    }

    /// The lines written so far.
    pub fn lines(&self) -> Vec<String> {
        self.lines
            .lock()
            .map(|lines| lines.clone())
            .unwrap_or_default()
    }
}

impl Sink for RecordingSink {
    fn write(&mut self, stats: &RuntimeStats, sampler: SamplerGauges) -> Result<(), String> {
        match self.lines.lock() {
            Ok(mut lines) => {
                lines.push(summary(stats, sampler));
                Ok(())
            }
            Err(_) => Err("the recording sink was poisoned".to_owned()),
        }
    }
}

/// A sink that refuses every write, for the failure path.
#[derive(Debug, Default)]
pub struct FailingSink;

impl Sink for FailingSink {
    fn write(&mut self, _stats: &RuntimeStats, _sampler: SamplerGauges) -> Result<(), String> {
        Err("no such file or directory".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metrics::collect::assemble;
    use crate::metrics::contract::Level;

    fn document(revision: u64) -> RuntimeStats {
        let mut gauges = crate::metrics::collect::Gauges::test_fixture(Level::Detailed);
        gauges.revision = revision;
        assemble(Level::Detailed, gauges)
    }

    /// Wait for a condition the worker thread sets, without a fixed sleep race.
    fn await_until(mut condition: impl FnMut() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            if condition() {
                return true;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
        condition()
    }

    /// The received notification's `(method, message)`, when the frame is one.
    fn notification(frame: &lsp_server::Message) -> Option<(String, String)> {
        match frame {
            lsp_server::Message::Notification(notification) => {
                let params: lsp_types::LogMessageParams =
                    serde_json::from_value(notification.params.clone()).ok()?;
                Some((notification.method.clone(), params.message))
            }
            _ => None,
        }
    }

    #[test]
    fn the_worker_writes_every_document_it_is_handed() {
        let sink = RecordingSink::new();
        let mut sampler = Sampler::start(Box::new(sink.clone()));
        assert_eq!(sampler.submit(document(1)), Submit::Queued);
        assert_eq!(sampler.submit(document(2)), Submit::Queued);
        assert!(
            await_until(|| sampler.stats().written == 2),
            "worker did not write both documents: {:?}",
            sampler.stats()
        );
        let lines = sink.lines();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("revision=1"), "{}", lines[0]);
        assert!(lines[1].contains("revision=2"), "{}", lines[1]);
        assert!(sampler.failure().is_none());
        sampler.shutdown();
        assert!(sampler.stats().stopped);
    }

    /// The default channel is the protocol's `window/logMessage`, and the line
    /// it carries is the bounded summary — not a `RuntimeStats` document.
    #[test]
    fn a_log_message_sink_sends_the_summary_not_the_document() {
        let (sender, receiver) = crossbeam_channel::unbounded::<lsp_server::Message>();
        let mut sampler = Sampler::start(Box::new(LogMessageSink::new(sender)));
        assert_eq!(sampler.submit(document(11)), Submit::Queued);
        assert!(await_until(|| sampler.stats().written == 1));
        let frame = receiver.recv().expect("the sink sent a frame");
        let (method, message) = notification(&frame).expect("a notification frame");
        assert_eq!(method, LOG_MESSAGE_METHOD);
        assert!(message.starts_with("hapx-lsp memory"), "{message}");
        assert!(message.contains("revision=11"), "{message}");
        assert!(
            !message.contains("schema_version"),
            "the summary is not the document: {message}"
        );
        assert!(
            message.len() <= crate::metrics::summary::MAX_SUMMARY_BYTES,
            "{} bytes",
            message.len()
        );
        sampler.shutdown();
    }

    /// A client that has gone away closes the channel; that is a recorded sink
    /// failure, never something the session sees.
    #[test]
    fn a_closed_client_channel_stops_the_worker_with_a_reason() {
        let (sender, receiver) = crossbeam_channel::unbounded::<lsp_server::Message>();
        drop(receiver);
        let mut sampler = Sampler::start(Box::new(LogMessageSink::new(sender)));
        assert_eq!(sampler.submit(document(1)), Submit::Queued);
        assert!(
            await_until(|| sampler.failure().is_some()),
            "the closed channel was not recorded"
        );
        let recorded = sampler.failure().expect("a recorded failure");
        assert!(recorded.contains("window/logMessage"), "{recorded}");
        // The worker is gone; a later submit is counted, not an error. It is the
        // submit — not the failure — that moves `dropped`, which is what makes
        // the count a reading a session can log.
        assert!(
            await_until(|| sampler.submit(document(2)) == Submit::Stopped),
            "the stopped worker still accepted a document"
        );
        assert!(sampler.stats().dropped >= 1);
        sampler.shutdown();
    }

    #[test]
    fn a_full_queue_drops_and_counts_rather_than_blocking() {
        // A sink that never returns holds the worker inside the first write, so
        // the queue fills and the next submits must not block.
        struct BlockingSink {
            gate: Arc<Mutex<()>>,
            entered: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Sink for BlockingSink {
            fn write(
                &mut self,
                _stats: &RuntimeStats,
                _sampler: SamplerGauges,
            ) -> Result<(), String> {
                self.entered.store(true, Ordering::SeqCst);
                let _held = self.gate.lock().expect("gate");
                Ok(())
            }
        }
        let gate = Arc::new(Mutex::new(()));
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let held = gate.lock().expect("test holds the gate");
        let sampler = Sampler::start(Box::new(BlockingSink {
            gate: Arc::clone(&gate),
            entered: Arc::clone(&entered),
        }));
        assert_eq!(sampler.submit(document(0)), Submit::Queued);
        assert!(
            await_until(|| entered.load(Ordering::SeqCst)),
            "the worker never reached the sink"
        );
        // One document is in the sink, `SAMPLER_QUEUE_CAPACITY` fill the queue,
        // and everything after that is dropped.
        for index in 0..(SAMPLER_QUEUE_CAPACITY + 4) as u64 {
            let _ = sampler.submit(document(index));
        }
        // Read the counters while the worker is still parked, then release it
        // **before** any assertion. A panicking assertion would otherwise
        // unwind into `Sampler::drop`, whose join waits for a worker still
        // parked on this very guard — a test that hangs instead of failing.
        let stats = sampler.stats();
        drop(held);
        // Deterministic while the worker was parked in the sink. One document
        // is in the sink (index 0, submitted above), `SAMPLER_QUEUE_CAPACITY`
        // fill the queue (indices 1..=CAPACITY), and the loop's remaining four
        // are dropped.
        assert_eq!(stats.dropped, 4, "{stats:?}");
        assert_eq!(
            stats.written, 0,
            "the sink is still holding the first write"
        );
        drop(sampler);
    }

    /// The gauges a sink is handed are the worker's own, and the drop counter a
    /// later write sees is the drop counter the session can log.
    ///
    /// The worker is gated inside its first write so the drops are all counted
    /// before it reads any later document's gauges: the reading is then
    /// deterministic rather than a race with a fast sink, and the drop count is
    /// an exact number instead of a range.
    #[test]
    fn a_write_sees_the_workers_own_dropped_count() {
        struct GatedRecordingSink {
            gate: Arc<Mutex<()>>,
            lines: Arc<Mutex<Vec<String>>>,
            entered: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Sink for GatedRecordingSink {
            fn write(
                &mut self,
                stats: &RuntimeStats,
                sampler: SamplerGauges,
            ) -> Result<(), String> {
                self.entered.store(true, Ordering::SeqCst);
                let _held = self
                    .gate
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                self.lines
                    .lock()
                    .map(|mut lines| lines.push(summary(stats, sampler)))
                    .map_err(|_| "the recording sink was poisoned".to_owned())
            }
        }
        let gate = Arc::new(Mutex::new(()));
        let lines = Arc::new(Mutex::new(Vec::new()));
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let held = gate.lock().expect("test holds the gate");
        let sampler = Sampler::start(Box::new(GatedRecordingSink {
            gate: Arc::clone(&gate),
            lines: Arc::clone(&lines),
            entered: Arc::clone(&entered),
        }));
        // One document reaches the worker, which is now parked inside its first
        // write; `SAMPLER_QUEUE_CAPACITY` fill the queue and the rest are
        // dropped. Waiting for the worker to *enter* makes the split exact.
        assert_eq!(sampler.submit(document(0)), Submit::Queued);
        assert!(
            await_until(|| entered.load(Ordering::SeqCst)),
            "the worker never reached the sink"
        );
        for _ in 0..(SAMPLER_QUEUE_CAPACITY + 8) {
            let _ = sampler.submit(document(1));
        }
        let dropped = sampler.stats().dropped;
        // Release the worker **before** any assertion. A panicking assertion
        // would otherwise unwind into `Sampler::drop`, whose join waits for a
        // worker still parked on this very guard — a test that hangs instead of
        // failing.
        drop(held);
        assert_eq!(dropped, 8, "the queue's overflow is counted exactly");
        assert!(
            await_until(|| sampler.stats().written >= 2),
            "the parked worker did not resume: {:?}",
            sampler.stats()
        );
        let reported = lines
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        assert!(
            reported
                .iter()
                .any(|line| line.contains(&format!("samples_dropped={dropped}"))),
            "no written line reported the drops: {reported:?}"
        );
        drop(sampler);
    }

    #[test]
    fn a_sink_failure_is_recorded_and_never_returned_to_the_submitter() {
        let mut sampler = Sampler::start(Box::new(FailingSink));
        assert_eq!(sampler.submit(document(1)), Submit::Queued);
        assert!(
            await_until(|| sampler.failure().is_some()),
            "the failure was not recorded"
        );
        let recorded = sampler.failure().expect("a recorded failure");
        assert!(recorded.contains("sink write failed"), "{recorded}");
        assert!(recorded.contains("no such file"), "{recorded}");
        // The worker is gone; a later submit is counted, not an error.
        assert!(
            await_until(|| sampler.submit(document(2)) == Submit::Stopped),
            "the stopped worker still accepted a document"
        );
        assert!(sampler.stats().dropped >= 1);
        sampler.shutdown();
    }

    #[test]
    fn shutdown_joins_the_worker_and_keeps_what_it_wrote() {
        let sink = RecordingSink::new();
        let mut sampler = Sampler::start(Box::new(sink.clone()));
        sampler.submit(document(7));
        assert!(await_until(|| sampler.stats().written == 1));
        sampler.shutdown();
        assert_eq!(sink.lines().len(), 1);
        assert!(sampler.stats().stopped);
        // Shutdown is idempotent: dropping afterwards must not panic or hang.
        sampler.shutdown();
    }

    #[test]
    fn dropping_the_sampler_stops_the_worker() {
        let sink = RecordingSink::new();
        let sampler = Sampler::start(Box::new(sink));
        assert_eq!(sampler.submit(document(1)), Submit::Queued);
        drop(sampler);
        // The join in `Drop` returned, so the thread is gone; the recording
        // sink saw the document before the channel closed.
    }
}
