//! The debug-build LSP protocol trace.
//!
//! A debug build records every JSON-RPC/LSP message a session handles, as
//! JSONL, one file per session below the hapx log directory. Release builds
//! carry none of it: the module, the CLI options and every call site are
//! compiled out with `cfg(debug_assertions)`, because Cargo cannot express
//! "this dependency exists in debug only" and the feature must not add a
//! *release* dependency or leave dead code behind (see
//! `docs/arkts-lsp.md` §"Protocol trace").
//!
//! # Shape
//!
//! [`Session::start`] owns one writer thread and one bounded queue; [`Tap`] is
//! the cheap, cloneable handle a transport or a broker holds. A tap records
//! into one **sink**: a project directory or the session-common directory. The
//! writer stamps the envelope, so two callers cannot disagree about the schema
//! version, the sequence or the session identity:
//!
//! ```json
//! {"schema":2,"seq":4,"session":"0123456789abcdef0123456789abcdef",
//!  "scope":"project","project":"app-1f0c...","project_root":"/w/app",
//!  "time":"2026-10-07T22:04:11.250Z","elapsed_ms":4200,
//!  "event":"message","direction":"client_to_server","boundary":"client",
//!  "message":{"jsonrpc":"2.0","id":1,"method":"initialize"}}
//! ```
//!
//! `time` and `elapsed_ms` are stamped where the message was observed and
//! `seq` where it was written, so a backlog never rewrites history.
//!
//! # What is guaranteed, and what is not
//!
//! * **Never on stdout.** The recorder writes files and, at most once per
//!   session, one stderr line. It cannot corrupt the protocol stream, and every
//!   failure below leaves the LSP session running.
//! * **Bounded memory.** The queue has a fixed capacity; a full queue drops
//!   records and counts them, and the count is reported in every file's
//!   `session`/`end` marker (and, when the writer notices in time, as an
//!   explicit `lost` line).
//! * **Bounded wait at exit.** [`Session::shutdown`] drains what is already
//!   queued within [`Policy::drain_timeout`] and then stops waiting; a blocked
//!   disk write can never hold the session open.
//! * **One file per session per directory.** The file is opened on the first
//!   record for that sink and appended to for the rest of the session: a
//!   minute, day or clock correction never switches files, and there is no
//!   size shard. A long-lived session's file can grow without a size cap; that
//!   is the accepted trade-off of a directly readable session log.
//! * **Not an audit log.** Records are asynchronous, a full queue loses the
//!   records it could not take, a record observed after the session shut the
//!   recorder down is dropped, and a process killed without a shutdown leaves
//!   a possibly truncated last line (every complete line is valid JSON, and a
//!   reader must tolerate a trailing partial line). The defaults and the loss
//!   conditions are listed in `docs/arkts-lsp.md`.
//!
//! # Layout
//!
//! `<root>/<sanitised folder name>-<path hash>/YYYYMMDD-HHmm-<id>.jsonl`, with
//! `YYYYMMDD-HHmm` the session start in UTC and `<id>` the random 128-bit
//! identity every sink of the session shares; `_session-common` holds messages
//! a broker cannot attribute to a project. The session identifier appears only
//! inside the file name, never as a directory. A file is created exclusively
//! and a name collision renews the identity (bounded retries) so two sessions
//! can never be mixed into one log.

pub mod clock;
pub mod fs;
pub mod paths;
pub mod record;

pub use clock::{SystemClock, TraceClock};
pub use fs::{Entry, RealTraceFs, TraceFs};
pub use paths::{
    COMMON_DIRECTORY, ManagedFile, ProjectKey, SESSION_ID_HEX_CHARS, SessionId, managed_file,
    session_file_name, timestamp_millis,
};
pub use record::{Boundary, Correlation, Direction, Outcome};

use std::{
    cell::RefCell,
    collections::HashMap,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::Duration,
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TrySendError, bounded};
use serde_json::{Map, Value, json};

/// The request context a lock wait is attributed to while a worker computes
/// one request.
///
/// The parse cache does not know a request id or a job class; the server thread
/// that computes the answer does. A thread-local scope carries the context to
/// the lock site without threading it through the analysis layer, and only when
/// a debug trace is installed.
#[derive(Clone)]
pub struct LockWaitScope {
    pub tap: Tap,
    pub request: Value,
    pub method: &'static str,
    pub revision: u64,
    pub queue_depth: usize,
    pub class: &'static str,
    pub temperature: &'static str,
    /// The request's cold-gate class, so a nested `lock_wait` record carries the
    /// same attribution as its enclosing stage records.
    pub gate: Option<&'static str>,
}

thread_local! {
    static LOCK_WAIT_SCOPE: RefCell<Option<LockWaitScope>> = const { RefCell::new(None) };
}

/// Installs a scope for the current worker thread and restores the previous
/// one on drop, so nested/re-entrant work cannot leak an attribution.
pub struct LockWaitGuard {
    previous: Option<LockWaitScope>,
}

impl Drop for LockWaitGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        LOCK_WAIT_SCOPE.with(|scope| {
            *scope.borrow_mut() = previous;
        });
    }
}

/// Install `scope` on the current thread.
pub fn install_lock_wait_scope(scope: LockWaitScope) -> LockWaitGuard {
    let previous = LOCK_WAIT_SCOPE.with(|current| current.replace(Some(scope)));
    LockWaitGuard { previous }
}

/// Record one observed lock wait for the current request, if a scope is
/// installed. The record carries the measured duration itself because the wait
/// is nested inside `compute`; its start/end cannot be inferred from file
/// order.
pub fn note_lock_wait(elapsed: Duration) {
    let scope = LOCK_WAIT_SCOPE.with(|scope| scope.borrow().clone());
    let Some(scope) = scope else {
        return;
    };
    let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
    scope.tap.record(crate::trace::record::stage_elapsed(
        "lock_wait",
        &scope.request,
        &crate::trace::record::StageContext {
            method: scope.method,
            revision: scope.revision,
            queue_depth: scope.queue_depth,
            class: Some(scope.class),
            temperature: Some(scope.temperature),
            gate: scope.gate,
        },
        micros,
    ));
}

/// The version of the line schema this build writes.
///
/// Schema 2 replaced the schema-1 `session` value
/// (`<UTC seconds>-<pid>-<entropy>`, also repeated in the file name's bucket
/// prefix) with the random 32-hex session identity shared with the file name.
/// Readers of schema 1 keep working on old files; every other field is
/// unchanged.
pub const SCHEMA_VERSION: u32 = 2;
/// Default queue capacity, in records.
pub const DEFAULT_QUEUE_CAPACITY: usize = 1024;
/// Default number of managed files kept per directory.
pub const DEFAULT_RETAIN_FILES: usize = 8;
/// Default interval between flushes with no traffic.
pub const DEFAULT_FLUSH_INTERVAL: Duration = Duration::from_secs(1);
/// Default bound on draining the queue during shutdown.
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Default bound on the error text a `bad_frame` record keeps.
pub const DEFAULT_ERROR_TEXT_BYTES: usize = 200;
/// How many exclusive-create attempts one session may spend on a name that
/// already exists. The start minute is fixed, so each retry draws a new random
/// identity; exhausting them disables the recorder rather than mixing sessions.
pub const MAX_IDENTITY_ATTEMPTS: usize = 4;

/// The prefix of the one stderr line the recorder writes when it gives up.
pub const DISABLED_PREFIX: &str = "lsp-trace: disabled";

/// The recorder's bounded resources.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    /// Records the queue holds before further records are dropped and counted.
    pub queue_capacity: usize,
    /// Managed files kept per directory; older ones are pruned.
    pub retain_files: usize,
    /// How long the writer waits for traffic before flushing anyway.
    pub flush_interval: Duration,
    /// How long dropping a [`Session`] waits for the writer to drain.
    pub drain_timeout: Duration,
    /// Bytes of error text a `bad_frame` record keeps.
    pub error_text_bytes: usize,
}

impl Default for Policy {
    fn default() -> Policy {
        Policy {
            queue_capacity: DEFAULT_QUEUE_CAPACITY,
            retain_files: DEFAULT_RETAIN_FILES,
            flush_interval: DEFAULT_FLUSH_INTERVAL,
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
            error_text_bytes: DEFAULT_ERROR_TEXT_BYTES,
        }
    }
}

/// Everything one recorder session needs, with the production answers.
pub struct Options {
    /// The trace root: for hapx, `<hapx logs>/lsp-trace`.
    pub root: PathBuf,
    /// The session identity written into every file name and line. Its start
    /// instant is captured when the options are built and never re-read.
    pub session: SessionId,
    /// The time source.
    pub clock: Arc<dyn TraceClock>,
    /// The filesystem.
    pub fs: Arc<dyn TraceFs>,
    /// The bounded resources.
    pub policy: Policy,
}

impl Options {
    /// Production options rooted at `root`: system clock, real filesystem,
    /// default policy, and a session identity captured now.
    pub fn new(root: PathBuf) -> Options {
        Options {
            root,
            session: SessionId::generate(),
            clock: Arc::new(SystemClock::new()),
            fs: Arc::new(RealTraceFs::new()),
            policy: Policy::default(),
        }
    }
}

/// Where one tap writes.
#[derive(Debug, Clone)]
pub enum TapSpec {
    /// One project's directory below the trace root.
    Project {
        /// The project's directory identity.
        key: ProjectKey,
        /// An optional object merged into every record as `backend`, which is
        /// how a broker names the backend process a project runs.
        backend: Option<Value>,
    },
    /// The session-common directory, for messages no project owns.
    Common,
}

/// One recording sink: its directory and the fields it stamps on every record.
#[derive(Debug)]
struct Sink {
    scope: &'static str,
    project: Option<String>,
    project_root: Option<PathBuf>,
    backend: Option<Value>,
    dir: PathBuf,
}

impl Sink {
    fn common(root: &Path) -> Sink {
        Sink {
            scope: "session",
            project: None,
            project_root: None,
            backend: None,
            dir: root.join(COMMON_DIRECTORY),
        }
    }

    fn project(root: &Path, key: &ProjectKey, backend: Option<Value>) -> Sink {
        Sink {
            scope: "project",
            project: Some(key.directory.clone()),
            project_root: Some(key.root.clone()),
            backend,
            dir: root.join(&key.directory),
        }
    }

    /// The fields that describe this sink, in a stable order.
    fn fields(&self) -> Map<String, Value> {
        let mut fields = Map::new();
        fields.insert("scope".to_owned(), Value::String(self.scope.to_owned()));
        if let Some(project) = &self.project {
            fields.insert("project".to_owned(), Value::String(project.clone()));
        }
        if let Some(root) = &self.project_root {
            fields.insert(
                "project_root".to_owned(),
                Value::String(root.display().to_string()),
            );
        }
        if let Some(backend) = &self.backend {
            fields.insert("backend".to_owned(), backend.clone());
        }
        fields
    }
}

/// State every tap shares with the writer thread.
struct Inner {
    root: PathBuf,
    clock: Arc<dyn TraceClock>,
    /// The session identity. The writer replaces the random half when a file
    /// name already exists and no file has been created yet, so every line and
    /// every later sink share the final identity.
    session: Mutex<SessionId>,
    policy: Policy,
    /// Records a full queue refused. Reported in the `session`/`end` marker;
    /// never lost silently.
    dropped: AtomicU64,
    /// How many of those the writer has already reported as a `lost` line.
    reported_dropped: AtomicU64,
    /// Set once the recorder has failed and stopped recording.
    disabled: AtomicBool,
    /// Set when the session owner starts shutting down.
    shutdown: AtomicBool,
}

impl Inner {
    fn session(&self) -> SessionId {
        self.session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn renew_session(&self) {
        let renewed = self.session().renewed();
        *self
            .session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = renewed;
    }
}

/// One queued record: the sink it belongs to and its event fields.
#[derive(Debug)]
struct Queued {
    sink: Arc<Sink>,
    fields: Map<String, Value>,
}

/// A cheap, cloneable handle that records into one sink.
///
/// `Tap` is `Send + Sync`: a transport thread and an event loop share one.
#[derive(Clone)]
pub struct Tap {
    inner: Arc<Inner>,
    sender: Sender<Queued>,
    sink: Arc<Sink>,
}

impl Tap {
    /// Record one event. The caller supplies the event-specific fields
    /// ([`record::message`], [`record::send`], ...) and this method stamps the
    /// observation time.
    ///
    /// A full queue drops the record and counts it; recording never blocks the
    /// session and never grows without bound.
    pub fn record(&self, mut fields: Map<String, Value>) {
        if self.inner.disabled.load(Ordering::Acquire)
            || self.inner.shutdown.load(Ordering::Acquire)
        {
            return;
        }
        let now = self.inner.clock.unix_millis();
        fields.insert("time".to_owned(), Value::String(timestamp_millis(now)));
        fields.insert(
            "elapsed_ms".to_owned(),
            Value::Number(self.inner.clock.elapsed_millis().into()),
        );
        match self.sender.try_send(Queued {
            sink: Arc::clone(&self.sink),
            fields,
        }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.inner.dropped.fetch_add(1, Ordering::AcqRel);
            }
            // The writer is gone: the session is over, and a record observed
            // after that is not a loss the session can report.
            Err(TrySendError::Disconnected(_)) => {}
        }
    }

    /// Record a frame the peer sent that could not be decoded.
    ///
    /// Only the error text is kept, bounded by
    /// [`Policy::error_text_bytes`](Policy::error_text_bytes); the raw bytes
    /// are deliberately not captured (a non-goal of the feature).
    pub fn bad_frame(&self, boundary: Boundary, error: &str) {
        self.record(record::bad_frame(
            boundary,
            error,
            self.inner.policy.error_text_bytes,
        ));
    }

    /// Records this session has dropped because the queue was full.
    pub fn dropped(&self) -> u64 {
        self.inner.dropped.load(Ordering::Acquire)
    }

    /// Whether the recorder has disabled itself after a failure.
    pub fn disabled(&self) -> bool {
        self.inner.disabled.load(Ordering::Acquire)
    }

    /// The session identity these records carry.
    pub fn session(&self) -> SessionId {
        self.inner.session()
    }
}

/// One recorder session: the queue, the writer thread and its ending.
///
/// Dropping the session is equivalent to [`shutdown`](Self::shutdown): the
/// writer drains what is queued, writes the end marker and closes every file.
pub struct Session {
    inner: Arc<Inner>,
    sender: Sender<Queued>,
    /// The writer's completion signal, consumed once, by whichever caller
    /// reaches [`Session::shutdown`] first.
    done: Mutex<Receiver<()>>,
    /// The writer thread, taken by the first [`Session::shutdown`].
    ///
    /// Behind a mutex because a session is shared: an embedder keeps the owner
    /// and hands taps (or the session itself, in an `Arc`) to the threads that
    /// record, and any one of them must be able to end it exactly once.
    writer: Mutex<Option<JoinHandle<()>>>,
}

impl Session {
    /// Start a recorder session and its writer thread.
    ///
    /// Never fails: a writer thread that cannot be started disables the
    /// recorder (with the one stderr line) and the session continues without
    /// one.
    pub fn start(options: Options) -> Session {
        let capacity = options.policy.queue_capacity.max(1);
        let (sender, receiver) = bounded::<Queued>(capacity);
        let (done_sender, done) = bounded::<()>(1);
        let inner = Arc::new(Inner {
            root: options.root.clone(),
            clock: Arc::clone(&options.clock),
            session: Mutex::new(options.session.clone()),
            policy: options.policy.clone(),
            dropped: AtomicU64::new(0),
            reported_dropped: AtomicU64::new(0),
            disabled: AtomicBool::new(false),
            shutdown: AtomicBool::new(false),
        });
        let writer = Writer {
            inner: Arc::clone(&inner),
            fs: Arc::clone(&options.fs),
            active: HashMap::new(),
            identity_committed: false,
            next_seq: 0,
            reported: false,
            failed: false,
        };
        let handle = std::thread::Builder::new()
            .name("lsp-trace-writer".to_owned())
            .spawn(move || {
                writer.run(receiver);
                let _ = done_sender.send(());
            });
        let writer = match handle {
            Ok(handle) => Some(handle),
            Err(error) => {
                inner.disabled.store(true, Ordering::Release);
                eprintln!("{DISABLED_PREFIX}: failed to start the writer thread: {error}");
                None
            }
        };
        Session {
            inner,
            sender,
            done: Mutex::new(done),
            writer: Mutex::new(writer),
        }
    }

    /// A tap for `spec`.
    pub fn tap(&self, spec: TapSpec) -> Tap {
        let sink = match spec {
            TapSpec::Common => Sink::common(&self.inner.root),
            TapSpec::Project { key, backend } => Sink::project(&self.inner.root, &key, backend),
        };
        Tap {
            inner: Arc::clone(&self.inner),
            sender: self.sender.clone(),
            sink: Arc::new(sink),
        }
    }

    /// The records this session has dropped so far.
    pub fn dropped(&self) -> u64 {
        self.inner.dropped.load(Ordering::Acquire)
    }

    /// The session identity written into file names and lines.
    pub fn session(&self) -> SessionId {
        self.inner.session()
    }

    /// Stop recording, drain the queue (bounded by
    /// [`Policy::drain_timeout`]) and close every file.
    ///
    /// Takes `&self` and is idempotent, so a shared session can be ended by
    /// whichever caller finishes last. Dropping the session does the same.
    pub fn shutdown(&self) {
        self.finish();
    }

    /// The one shutdown path, safe to reach more than once.
    fn finish(&self) {
        let writer = self
            .writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let Some(writer) = writer else {
            return;
        };
        self.inner.shutdown.store(true, Ordering::Release);
        let drained = self
            .done
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .recv_timeout(self.inner.policy.drain_timeout);
        match drained {
            Ok(()) => {
                let _ = writer.join();
            }
            // A write blocked on a dead disk cannot be interrupted: the session
            // stops waiting, and the process may end without the last flush.
            Err(error) => {
                eprintln!(
                    "{DISABLED_PREFIX}: the writer did not drain within {:?} ({error})",
                    self.inner.policy.drain_timeout
                );
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.finish();
    }
}

/// A line's bytes: one JSON object and a newline, always complete.
///
/// `Value`'s `Display` is JSON serialization and cannot fail for a value this
/// module built, so a line is never half-written by serialization.
fn serialize(fields: Map<String, Value>) -> String {
    format!("{}\n", Value::Object(fields))
}

/// One open file: created for the session's first record in that directory and
/// appended to until the session ends.
struct Active {
    sink: Arc<Sink>,
    file: Box<dyn Write + Send>,
    lines: u64,
}

impl Active {
    fn append(&mut self, line: &str) -> io::Result<()> {
        self.file.write_all(line.as_bytes())?;
        self.lines += 1;
        Ok(())
    }
}

/// The writer thread: it owns every open file and the session identity.
///
/// All filesystem work happens here, never on the session's threads, so a slow
/// disk is backpressure on the queue (which is bounded and reports loss)
/// rather than latency on the protocol.
struct Writer {
    inner: Arc<Inner>,
    fs: Arc<dyn TraceFs>,
    /// The open file per sink directory. One per directory for the whole
    /// session: no minute, day or size boundary switches it.
    active: HashMap<PathBuf, Active>,
    /// Set once a file exists. From then on the identity is final, because
    /// every sink of the session must use the same name.
    identity_committed: bool,
    next_seq: u64,
    reported: bool,
    failed: bool,
}

impl Writer {
    fn run(mut self, receiver: Receiver<Queued>) {
        loop {
            if self.inner.shutdown.load(Ordering::Acquire) {
                // Everything already observed is written before closing: the
                // end marker is about the session, not about the queue.
                while let Ok(queued) = receiver.try_recv() {
                    self.apply(queued);
                }
                break;
            }
            match receiver.recv_timeout(self.inner.policy.flush_interval) {
                Ok(queued) => {
                    self.apply(queued);
                    // Drain the burst, then flush once: a flush per record
                    // would pay a syscall per message for no extra durability.
                    while let Ok(queued) = receiver.try_recv() {
                        self.apply(queued);
                    }
                    self.flush_all();
                }
                Err(RecvTimeoutError::Timeout) => self.flush_all(),
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        self.finalize();
    }

    fn apply(&mut self, queued: Queued) {
        if self.failed {
            return;
        }
        let Queued { sink, fields } = queued;
        self.report_loss(&sink);
        if self.failed {
            return;
        }
        // The file is opened before the record is stamped: `seq` is write
        // order, so the file's own marker is stamped before the line it
        // precedes, and a sequence number is monotonic within one file.
        if self.ensure_file(&sink).is_none() {
            // The file could not be opened; `ensure_file` reported and
            // disabled the recorder already.
            return;
        }
        let line = serialize(self.stamp(&sink, fields));
        self.append_line(&sink.dir, &line);
    }

    /// Record that the queue dropped records, before the next line.
    fn report_loss(&mut self, sink: &Arc<Sink>) {
        let dropped = self.inner.dropped.load(Ordering::Acquire);
        let reported = self.inner.reported_dropped.load(Ordering::Acquire);
        if dropped <= reported {
            return;
        }
        self.inner
            .reported_dropped
            .store(dropped, Ordering::Release);
        if self.ensure_file(sink).is_none() {
            return;
        }
        let mut fields = Map::new();
        fields.insert("event".to_owned(), json!("lost"));
        fields.insert("dropped".to_owned(), json!(dropped - reported));
        let line = serialize(self.stamp(sink, fields));
        self.append_line(&sink.dir, &line);
    }

    /// Append one line to the open file of `dir`, disabling on failure.
    fn append_line(&mut self, dir: &Path, line: &str) {
        let result = match self.active.get_mut(dir) {
            Some(active) => active.append(line),
            None => return,
        };
        if let Err(error) = result {
            self.disable(&error);
        }
    }

    /// Stamp the envelope and the sink fields around the caller's fields.
    fn stamp(&mut self, sink: &Sink, fields: Map<String, Value>) -> Map<String, Value> {
        let mut line = Map::new();
        line.insert("schema".to_owned(), json!(SCHEMA_VERSION));
        line.insert("seq".to_owned(), json!(self.next_seq));
        self.next_seq += 1;
        line.insert(
            "session".to_owned(),
            Value::String(self.inner.session().as_str().to_owned()),
        );
        line.extend(sink.fields());
        line.extend(fields);
        line
    }

    /// The open file for `sink`, creating it on the session's first record.
    fn ensure_file(&mut self, sink: &Arc<Sink>) -> Option<&mut Active> {
        if !self.active.contains_key(&sink.dir)
            && let Err(error) = self.open(sink)
        {
            self.disable(&error);
            return None;
        }
        self.active.get_mut(&sink.dir)
    }

    /// Create the session's one file for `sink`, exclusively, and prune old
    /// files.
    ///
    /// A name that already exists belongs to another recorder, so it is never
    /// opened for append. Until the session has created its first file the
    /// random identity can be renewed (the start minute stays fixed) and the
    /// open retried a bounded number of times; afterwards the identity is
    /// shared with files that already exist and a collision is an error, which
    /// disables recording instead of mixing two sessions.
    fn open(&mut self, sink: &Arc<Sink>) -> io::Result<()> {
        self.fs.create_dir_all(&sink.dir)?;
        let mut attempts = 0;
        loop {
            let session = self.inner.session();
            let path = sink.dir.join(session.file_name());
            match self.fs.create_new(&path) {
                Ok(mut file) => {
                    self.identity_committed = true;
                    // Pruning happens before the first line, so a fresh
                    // directory never grows past the retained count even for
                    // one session.
                    self.retain(&sink.dir, &path);
                    let mut fields = Map::new();
                    fields.insert("event".to_owned(), json!("session"));
                    fields.insert("phase".to_owned(), json!("start"));
                    let line = serialize(self.stamp(sink, fields));
                    file.write_all(line.as_bytes())?;
                    self.active.insert(
                        sink.dir.clone(),
                        Active {
                            sink: Arc::clone(sink),
                            file,
                            lines: 0,
                        },
                    );
                    return Ok(());
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    attempts += 1;
                    if self.identity_committed || attempts >= MAX_IDENTITY_ATTEMPTS {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!(
                                "trace file {} already exists; the session identity is fixed \
                                 after the first file and is never overwritten",
                                path.display()
                            ),
                        ));
                    }
                    self.inner.renew_session();
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Delete the oldest managed files in `dir` beyond the retention count.
    ///
    /// Only a regular file whose name the recorder itself would produce (in
    /// this or the legacy format) is a candidate: a directory, a symbolic link,
    /// another tool's file or a temporary file is left untouched, and neither a
    /// listing nor a removal failure is fatal (the trace keeps working, with
    /// more files than the policy asks for). The file being written is always
    /// protected, even when the retention order would pick it.
    fn retain(&self, dir: &Path, keep: &Path) {
        let Ok(entries) = self.fs.list(dir) else {
            return;
        };
        let mut managed: Vec<(ManagedFile, PathBuf)> = entries
            .into_iter()
            .filter(|entry| entry.regular && !entry.symlink)
            .filter_map(|entry| {
                managed_file(&entry.name).map(|parsed| (parsed, dir.join(&entry.name)))
            })
            .collect();
        managed.sort();
        let keep_count = self.inner.policy.retain_files.max(1);
        if managed.len() <= keep_count {
            return;
        }
        let victims = managed.len() - keep_count;
        for (_, path) in managed.into_iter().take(victims) {
            if path == keep {
                continue;
            }
            let _ = self.fs.remove_file(&path);
        }
    }

    fn flush_all(&mut self) {
        let mut failure = None;
        for active in self.active.values_mut() {
            if let Err(error) = active.file.flush() {
                failure = Some(error);
                break;
            }
        }
        if let Some(error) = failure {
            self.disable(&error);
        }
    }

    /// Write the end marker into every open file and close them.
    fn finalize(&mut self) {
        let dropped = self.inner.dropped.load(Ordering::Acquire);
        let directories: Vec<PathBuf> = self.active.keys().cloned().collect();
        for directory in directories {
            let Some(mut active) = self.active.remove(&directory) else {
                continue;
            };
            if !self.failed {
                let mut fields = Map::new();
                fields.insert("event".to_owned(), json!("session"));
                fields.insert("phase".to_owned(), json!("end"));
                fields.insert("appended".to_owned(), json!(active.lines));
                fields.insert("dropped".to_owned(), json!(dropped));
                let line = serialize(self.stamp(&active.sink, fields));
                let _ = active.file.write_all(line.as_bytes());
            }
            let _ = active.file.flush();
        }
    }

    /// Stop recording: report once on stderr and discard what follows.
    fn disable(&mut self, error: &io::Error) {
        if !self.reported {
            self.reported = true;
            eprintln!("{DISABLED_PREFIX} after an I/O error: {error}");
        }
        self.inner.disabled.store(true, Ordering::Release);
        self.failed = true;
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::Path,
        sync::atomic::Ordering,
        thread,
        time::{Duration, Instant},
    };

    use serde_json::json;

    use super::{
        clock::testing::ManualClock,
        fs::testing::{Gate, MemoryFs},
        record, *,
    };

    /// The lock-wait scope is restored on guard drop: an inner request does
    /// not leak its attribution to the outer one, and no scope records
    /// nothing.
    #[test]
    fn a_lock_wait_scope_is_restored_and_never_leaks_between_requests() {
        let directory = tempfile::tempdir().expect("a trace dir");
        let session = Session::start(Options::new(directory.path().to_path_buf()));
        let tap = session.tap(TapSpec::Common);
        let scope = |method: &'static str| LockWaitScope {
            tap: tap.clone(),
            request: json!(1),
            method,
            revision: 3,
            queue_depth: 1,
            class: "interactive",
            temperature: "hot",
            gate: None,
        };
        let outer = install_lock_wait_scope(scope("outer"));
        note_lock_wait(Duration::from_micros(10));
        let inner = install_lock_wait_scope(scope("inner"));
        note_lock_wait(Duration::from_micros(20));
        drop(inner);
        note_lock_wait(Duration::from_micros(30));
        drop(outer);
        note_lock_wait(Duration::from_micros(40));
        session.shutdown();

        let mut records = String::new();
        for entry in std::fs::read_dir(directory.path()).expect("the trace root") {
            let entry = entry.expect("a trace entry");
            if entry.path().is_dir() {
                for nested in std::fs::read_dir(entry.path()).expect("a sink") {
                    let nested = nested.expect("a trace file");
                    if nested.path().extension().is_some_and(|ext| ext == "jsonl") {
                        records.push_str(&std::fs::read_to_string(nested.path()).expect("read"));
                    }
                }
            }
        }
        let methods: Vec<&str> = records
            .lines()
            .filter(|line| line.contains("\"stage\":\"lock_wait\""))
            .map(|line| {
                if line.contains("\"method\":\"inner\"") {
                    "inner"
                } else {
                    "outer"
                }
            })
            .collect();
        assert_eq!(
            methods,
            ["outer", "inner", "outer"],
            "the inner scope restores the outer one; the guard-less call records nothing: {records}"
        );
    }

    /// 2026-10-07T22:00:00Z, the start of the first session.
    const START_MILLIS: i64 = 1_791_410_400_000;
    /// The random half the fixture session starts with.
    const ENTROPY: u128 = 0x0123_4567_89ab_cdef_0123_4567_89ab_cdef;
    /// 2026-10-07T22:00:00Z in Unix seconds.
    const START_SECONDS: i64 = 1_791_410_400;
    const ROOT: &str = "/trace";

    fn session_id() -> SessionId {
        SessionId::from_parts(START_MILLIS, ENTROPY)
    }

    /// A policy that drains quickly, so a test never waits a real second.
    fn policy() -> Policy {
        Policy {
            flush_interval: Duration::from_millis(5),
            drain_timeout: Duration::from_secs(10),
            ..Policy::default()
        }
    }

    /// One hermetic recorder session over an in-memory filesystem and a clock
    /// the test moves by hand.
    struct Fixture {
        fs: Arc<MemoryFs>,
        clock: Arc<ManualClock>,
        session: Option<Session>,
        project: ProjectKey,
    }

    impl Fixture {
        fn new(policy: Policy) -> Fixture {
            Fixture::with_session(policy, session_id())
        }

        fn with_session(policy: Policy, session: SessionId) -> Fixture {
            let fs = Arc::new(MemoryFs::new());
            let clock = Arc::new(ManualClock::new(START_MILLIS));
            Fixture {
                session: Some(Session::start(Options {
                    root: PathBuf::from(ROOT),
                    session,
                    clock: clock.clone(),
                    fs: fs.clone(),
                    policy,
                })),
                fs,
                clock,
                project: ProjectKey::of(Path::new("/workspace/app")),
            }
        }

        fn tap(&self) -> Tap {
            self.session
                .as_ref()
                .expect("the session is still open")
                .tap(TapSpec::Project {
                    key: self.project.clone(),
                    backend: None,
                })
        }

        fn common_tap(&self) -> Tap {
            self.session
                .as_ref()
                .expect("the session is still open")
                .tap(TapSpec::Common)
        }

        fn project_dir(&self) -> PathBuf {
            PathBuf::from(ROOT).join(&self.project.directory)
        }

        fn common_dir(&self) -> PathBuf {
            PathBuf::from(ROOT).join(COMMON_DIRECTORY)
        }

        /// The project file of the session's current identity.
        fn file(&self) -> PathBuf {
            self.project_dir().join(session_id().file_name())
        }

        fn lines(&self, path: &Path) -> Vec<Value> {
            self.fs
                .text(path)
                .lines()
                .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
                .collect()
        }

        fn files_in(&self, dir: &Path) -> Vec<PathBuf> {
            self.fs
                .paths()
                .into_iter()
                .filter(|path| path.parent() == Some(dir))
                .collect()
        }

        fn shutdown(&mut self) {
            if let Some(session) = self.session.take() {
                session.shutdown();
            }
        }
    }

    /// Poll `condition` for a bounded time; used where a writer thread is
    /// provably still working and the test must not guess a sleep length.
    fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            thread::sleep(Duration::from_millis(2));
        }
        false
    }

    fn initialize() -> Value {
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize" })
    }

    fn message(index: u64) -> Map<String, Value> {
        record::message(
            Direction::ClientToServer,
            Boundary::Client,
            &json!({ "jsonrpc": "2.0", "id": index, "method": "initialize" }),
        )
    }

    #[test]
    fn a_session_marks_its_start_records_a_message_and_marks_its_end() {
        let mut fixture = Fixture::new(policy());
        let tap = fixture.tap();
        // The monotonic clock moves while the wall clock does not: the wall
        // clock decides the line time, the session start decides the file.
        fixture.clock.advance(250);
        tap.record(record::message(
            Direction::ClientToServer,
            Boundary::Client,
            &initialize(),
        ));
        fixture.shutdown();

        let path = fixture.file();
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            "20261007-2200-0123456789abcdef0123456789abcdef.jsonl"
        );
        let lines = fixture.lines(&path);
        assert_eq!(lines.len(), 3, "start, message, end: {lines:#?}");

        assert_eq!(lines[0]["schema"], json!(SCHEMA_VERSION));
        assert_eq!(lines[0]["event"], json!("session"));
        assert_eq!(lines[0]["phase"], json!("start"));
        assert_eq!(lines[0]["session"], json!(session_id().as_str()));
        assert_eq!(lines[0]["scope"], json!("project"));
        assert_eq!(lines[0]["seq"], json!(0));

        assert_eq!(lines[1]["event"], json!("message"));
        assert_eq!(lines[1]["direction"], json!("client_to_server"));
        assert_eq!(lines[1]["boundary"], json!("client"));
        assert_eq!(lines[1]["time"], json!("2026-10-07T22:00:00.000Z"));
        assert_eq!(lines[1]["elapsed_ms"], json!(250));
        assert_eq!(lines[1]["message"], initialize());
        assert_eq!(lines[1]["project"], json!(fixture.project.directory));
        assert_eq!(lines[1]["session"], json!(session_id().as_str()));

        assert_eq!(lines[2]["event"], json!("session"));
        assert_eq!(lines[2]["phase"], json!("end"));
        assert_eq!(lines[2]["appended"], json!(1));
        assert_eq!(lines[2]["dropped"], json!(0));
    }

    #[test]
    fn a_session_with_no_messages_creates_no_file_and_no_directory() {
        let mut fixture = Fixture::new(policy());
        let _tap = fixture.tap();
        fixture.shutdown();

        assert!(fixture.fs.paths().is_empty(), "{:?}", fixture.fs.paths());
        assert!(fixture.fs.dirs().is_empty(), "{:?}", fixture.fs.dirs());
    }

    #[test]
    fn records_continue_in_one_file_across_minute_hour_and_day_boundaries() {
        let mut fixture = Fixture::new(policy());
        let tap = fixture.tap();
        tap.record(message(0));
        fixture.clock.set_unix_millis(START_MILLIS + 60_000);
        tap.record(message(1));
        fixture.clock.set_unix_millis(START_MILLIS + 3 * 3_600_000);
        tap.record(message(2));
        fixture.clock.set_unix_millis(START_MILLIS + 26 * 3_600_000);
        tap.record(message(3));
        fixture.shutdown();

        let files = fixture.files_in(&fixture.project_dir());
        assert_eq!(
            files,
            vec![fixture.file()],
            "one session, one file: {files:?}"
        );
        let lines = fixture.lines(&fixture.file());
        assert_eq!(lines.len(), 6, "start, four records, end: {lines:#?}");
        assert_eq!(lines[1]["time"], json!("2026-10-07T22:00:00.000Z"));
        assert_eq!(lines[2]["time"], json!("2026-10-07T22:01:00.000Z"));
        assert_eq!(lines[3]["time"], json!("2026-10-08T01:00:00.000Z"));
        assert_eq!(lines[4]["time"], json!("2026-10-09T00:00:00.000Z"));
        // `seq` is session-global and contiguous: no rotation reset it.
        let seqs: Vec<u64> = lines
            .iter()
            .map(|line| line["seq"].as_u64().expect("a sequence number"))
            .collect();
        assert_eq!(seqs, vec![0, 1, 2, 3, 4, 5]);
        assert_eq!(lines[5]["appended"], json!(4));
    }

    #[test]
    fn a_clock_rewind_appends_to_the_same_file_instead_of_switching_it() {
        let mut fixture = Fixture::new(policy());
        let tap = fixture.tap();
        tap.record(message(0));
        fixture.clock.set_unix_millis(START_MILLIS - 7_200_000);
        tap.record(message(1));
        fixture.clock.set_unix_millis(START_MILLIS + 9_000_000);
        tap.record(message(2));
        fixture.shutdown();

        let files = fixture.files_in(&fixture.project_dir());
        assert_eq!(files, vec![fixture.file()], "one file even after a rewind");
        let lines = fixture.lines(&fixture.file());
        assert_eq!(lines.len(), 5, "{lines:#?}");
        // No `resume` marker: the file was never reopened.
        assert_eq!(lines[0]["phase"], json!("start"));
        assert!(lines.iter().all(|line| line["phase"] != json!("resume")));
        assert_eq!(lines[2]["time"], json!("2026-10-07T20:00:00.000Z"));
        assert_eq!(lines[4]["phase"], json!("end"));
    }

    #[test]
    fn a_late_first_record_still_uses_the_session_start_minute() {
        let mut fixture = Fixture::new(policy());
        // The recorder existed for 90 minutes before its first message; the
        // file must still be labelled with the session start.
        fixture.clock.set_unix_millis(START_MILLIS + 90 * 60_000);
        fixture.tap().record(message(0));
        fixture.shutdown();

        let path = fixture.file();
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            "20261007-2200-0123456789abcdef0123456789abcdef.jsonl"
        );
        let lines = fixture.lines(&path);
        assert_eq!(lines[1]["time"], json!("2026-10-07T23:30:00.000Z"));
        assert_eq!(lines[2]["phase"], json!("end"));
    }

    #[test]
    fn two_sessions_in_the_same_minute_get_distinct_files() {
        let mut fixture = Fixture::new(policy());
        let other_id = SessionId::from_parts(START_MILLIS + 1_000, 0);
        let other = Session::start(Options {
            root: PathBuf::from(ROOT),
            session: other_id.clone(),
            clock: fixture.clock.clone(),
            fs: fixture.fs.clone(),
            policy: policy(),
        });
        fixture.tap().record(message(0));
        other
            .tap(TapSpec::Project {
                key: fixture.project.clone(),
                backend: None,
            })
            .record(message(1));
        fixture.shutdown();
        other.shutdown();

        let mut names: Vec<String> = fixture
            .files_in(&fixture.project_dir())
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names.iter().all(|name| name.starts_with("20261007-2200-")));
        let mut ids: Vec<String> = names
            .iter()
            .map(|name| managed_file(name).expect("a managed name").session)
            .collect();
        ids.sort();
        let mut expected = vec![
            session_id().as_str().to_owned(),
            other_id.as_str().to_owned(),
        ];
        expected.sort();
        assert_eq!(ids, expected);
        // The only directory the recorder creates is the project's own: the
        // session identifier never becomes one.
        assert_eq!(fixture.fs.dirs(), vec![fixture.project_dir()]);
    }

    #[test]
    fn a_name_collision_renews_the_identity_and_never_touches_the_existing_file() {
        let mut fixture = Fixture::new(policy());
        let taken = fixture.file();
        fixture
            .fs
            .plant_file(&taken, b"{\"owner\":\"another session\"}\n");
        fixture.tap().record(message(0));
        fixture.shutdown();

        assert_eq!(
            fixture.fs.text(&taken),
            "{\"owner\":\"another session\"}\n",
            "the existing log is neither overwritten nor appended to"
        );
        let files = fixture.files_in(&fixture.project_dir());
        assert_eq!(files.len(), 2, "{files:?}");
        let created = files
            .iter()
            .find(|path| **path != taken)
            .expect("the new file");
        let name = created.file_name().unwrap().to_string_lossy();
        let parsed = managed_file(&name).expect("a managed name");
        assert_eq!(parsed.time, START_SECONDS, "the start minute is fixed");
        assert_ne!(parsed.session, session_id().as_str());
        let lines = fixture.lines(created);
        assert_eq!(lines.len(), 3, "{lines:#?}");
        assert_eq!(lines[0]["phase"], json!("start"));
        assert_eq!(lines[0]["session"], json!(parsed.session));
        assert_eq!(lines[1]["session"], json!(parsed.session));
        assert_eq!(lines[2]["phase"], json!("end"));
    }

    #[test]
    fn a_collision_that_never_clears_disables_recording_after_a_bounded_retry() {
        let mut fixture = Fixture::new(policy());
        fixture.fs.always_collide.store(true, Ordering::SeqCst);
        let tap = fixture.tap();
        tap.record(message(0));

        assert!(
            wait_for(|| tap.disabled()),
            "an identity that never resolves must disable recording"
        );
        fixture.shutdown();
        assert!(
            fixture.fs.paths().is_empty(),
            "nothing is created or overwritten: {:?}",
            fixture.fs.paths()
        );
        assert_eq!(
            fixture.fs.opens().len(),
            MAX_IDENTITY_ATTEMPTS,
            "the retry is bounded"
        );
    }

    #[test]
    fn a_collision_after_the_identity_is_committed_disables_instead_of_mixing() {
        let mut fixture = Fixture::new(policy());
        let tap = fixture.tap();
        tap.record(message(0));
        // The same session name appears in a second sink after the first file
        // exists: the identity cannot be renewed any more, because other files
        // already carry it.
        let common = fixture.common_dir().join(session_id().file_name());
        fixture
            .fs
            .plant_file(&common, b"{\"owner\":\"another session\"}\n");
        fixture.common_tap().record(message(1));

        assert!(
            wait_for(|| tap.disabled()),
            "a committed identity cannot be renewed"
        );
        fixture.shutdown();
        assert_eq!(
            fixture.fs.text(&common),
            "{\"owner\":\"another session\"}\n",
            "the occupied file is left exactly as it was"
        );
        let project = fixture.lines(&fixture.file());
        assert_eq!(
            project.len(),
            2,
            "the first sink keeps what was written before the failure"
        );
        assert_eq!(project[1]["event"], json!("message"));
    }

    #[test]
    fn a_file_grows_past_the_old_size_cap_without_a_shard() {
        let mut fixture = Fixture::new(policy());
        // Four records of 9 MiB each: the session file passes the old 32 MiB
        // cap and keeps appending to the same file.
        let padding = "x".repeat(9 * 1024 * 1024);
        let tap = fixture.tap();
        for index in 0..4 {
            tap.record(record::message(
                Direction::ClientToServer,
                Boundary::Client,
                &json!({ "jsonrpc": "2.0", "id": index, "pad": padding }),
            ));
        }
        fixture.shutdown();

        let files = fixture.files_in(&fixture.project_dir());
        assert_eq!(files, vec![fixture.file()], "no shard file: {files:?}");
        let text = fixture.fs.text(&fixture.file());
        assert!(
            text.len() > 32 * 1024 * 1024,
            "the file really exceeds the old cap: {} bytes",
            text.len()
        );
        assert!(
            !files
                .iter()
                .any(|path| path.to_string_lossy().contains(".p1.")),
            "no shard suffix"
        );
        let lines = fixture.lines(&fixture.file());
        assert_eq!(lines.len(), 6, "start, four records, end");
        let end = lines.last().expect("an end marker");
        assert_eq!(end["appended"], json!(4));
        assert_eq!(end["dropped"], json!(0));
    }

    #[test]
    fn retention_keeps_the_newest_managed_files_across_old_and_new_formats() {
        let mut fixture = Fixture::new(Policy {
            retain_files: 3,
            ..policy()
        });
        let dir = fixture.project_dir();
        let oldest_current = dir.join("20261006-1200-cccccccccccccccccccccccccccccccc.jsonl");
        let legacy = dir.join("20261007T1800Z-20261007T180000Z-7-00000001.jsonl");
        let legacy_shard = dir.join("20261007T1800Z-20261007T180000Z-7-00000001.p1.jsonl");
        let newer_current = dir.join("20261007-2100-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.jsonl");
        let older_current = dir.join("20261007-2000-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb.jsonl");
        let foreign = dir.join("lsp-trace.log");
        let link = dir.join("20261007T1600Z-20261007T160000Z-7-00000001.jsonl");
        let nested = dir.join("20261007T1700Z-20261007T170000Z-7-00000001.jsonl");
        for path in [
            &oldest_current,
            &legacy,
            &legacy_shard,
            &newer_current,
            &older_current,
            &foreign,
        ] {
            fixture.fs.plant_file(path, b"{}\n");
        }
        fixture.fs.plant_symlink(&link);
        fixture.fs.plant_dir(&nested);

        fixture.tap().record(message(0));
        fixture.shutdown();

        let current = fixture.file();
        assert!(fixture.fs.present(&current));
        assert!(
            fixture.fs.present(&newer_current),
            "the newest older file stays"
        );
        assert!(fixture.fs.present(&older_current));
        assert!(
            !fixture.fs.present(&legacy),
            "a legacy bucket file is pruned"
        );
        assert!(
            !fixture.fs.present(&legacy_shard),
            "a legacy shard counts alone"
        );
        assert!(!fixture.fs.present(&oldest_current));
        assert!(fixture.fs.present(&foreign), "another tool's file is kept");
        assert!(
            fixture.fs.present(&link),
            "a symlink is never followed or removed"
        );
        assert!(fixture.fs.present(&nested), "a directory is never removed");
    }

    #[test]
    fn the_current_file_is_protected_even_when_retention_wants_newer_files() {
        let mut fixture = Fixture::new(Policy {
            retain_files: 1,
            ..policy()
        });
        let dir = fixture.project_dir();
        // Another recorder wrote later sessions into the same directory while
        // this one was running: the current file must not be pruned.
        let later: Vec<PathBuf> = ["20261008-0100", "20261008-0200", "20261008-0300"]
            .into_iter()
            .map(|label| dir.join(format!("{label}-dddddddddddddddddddddddddddddddd.jsonl")))
            .collect();
        for path in &later {
            fixture.fs.plant_file(path, b"{}\n");
        }
        fixture.tap().record(message(0));
        fixture.shutdown();

        assert!(fixture.fs.present(&fixture.file()), "the open file is kept");
        assert_eq!(
            fixture
                .files_in(&dir)
                .iter()
                .filter(|path| **path != fixture.file())
                .count(),
            1,
            "retention still keeps one of the newer files"
        );
    }

    #[test]
    fn a_retention_listing_failure_does_not_stop_recording() {
        let mut fixture = Fixture::new(policy());
        fixture.fs.fail_list.store(true, Ordering::SeqCst);
        let tap = fixture.tap();
        tap.record(message(0));
        fixture.shutdown();

        assert_eq!(fixture.lines(&fixture.file()).len(), 3);
        assert!(!tap.disabled());
    }

    #[test]
    fn a_retention_removal_failure_does_not_stop_recording() {
        let mut fixture = Fixture::new(Policy {
            retain_files: 1,
            ..policy()
        });
        let dir = fixture.project_dir();
        let old = dir.join("20261006-1200-cccccccccccccccccccccccccccccccc.jsonl");
        fixture.fs.plant_file(&old, b"{}\n");
        fixture.fs.fail_remove.store(true, Ordering::SeqCst);
        let tap = fixture.tap();
        tap.record(message(0));
        fixture.shutdown();

        assert_eq!(fixture.lines(&fixture.file()).len(), 3);
        assert!(fixture.fs.present(&old), "the failed prune kept the file");
        assert!(!tap.disabled(), "a prune failure never disables recording");
    }

    #[test]
    fn a_file_that_cannot_be_opened_disables_the_recorder() {
        let mut fixture = Fixture::new(policy());
        fixture.fs.fail_open.store(true, Ordering::SeqCst);
        let tap = fixture.tap();
        tap.record(message(0));

        assert!(
            wait_for(|| tap.disabled()),
            "the recorder must disable itself after a failed open"
        );
        fixture.shutdown();
        assert!(fixture.fs.paths().is_empty());
    }

    #[test]
    fn a_directory_that_cannot_be_created_disables_the_recorder() {
        let mut fixture = Fixture::new(policy());
        fixture.fs.fail_create_dir.store(true, Ordering::SeqCst);
        let tap = fixture.tap();
        tap.record(message(0));

        assert!(
            wait_for(|| tap.disabled()),
            "the recorder must disable itself after a failed directory creation"
        );
        fixture.shutdown();
        assert!(fixture.fs.paths().is_empty());
    }

    #[test]
    fn a_write_failure_disables_the_recorder_with_a_complete_last_line() {
        let mut fixture = Fixture::new(policy());
        // The start marker fits; the record behind it does not.
        fixture.fs.fail_after.store(100, Ordering::SeqCst);
        let tap = fixture.tap();
        tap.record(message(0));

        assert!(
            wait_for(|| tap.disabled()),
            "a full disk disables recording"
        );
        fixture.shutdown();
        let text = fixture.fs.text(&fixture.file());
        assert!(text.ends_with('\n'), "no partial line is left behind");
        let lines = fixture.lines(&fixture.file());
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["phase"], json!("start"));
    }

    #[test]
    fn a_flush_failure_disables_the_recorder() {
        let mut fixture = Fixture::new(policy());
        fixture.fs.fail_flush.store(true, Ordering::SeqCst);
        let tap = fixture.tap();
        tap.record(message(0));

        assert!(
            wait_for(|| tap.disabled()),
            "a failing flush disables recording"
        );
        fixture.shutdown();
        let lines = fixture.lines(&fixture.file());
        assert_eq!(lines.len(), 2, "start and the record: {lines:#?}");
    }

    #[test]
    fn a_very_large_message_is_written_whole() {
        let mut fixture = Fixture::new(policy());
        // One megabyte of client text, in one JSON-RPC message: the trace
        // records the message it was given, it does not sample or truncate it.
        let text = "x".repeat(1024 * 1024);
        fixture.tap().record(record::message(
            Direction::ClientToServer,
            Boundary::Client,
            &json!({ "jsonrpc": "2.0", "method": "textDocument/didChange",
                     "params": { "text": text } }),
        ));
        fixture.shutdown();

        let lines = fixture.lines(&fixture.file());
        assert_eq!(lines.len(), 3);
        let recorded = lines[1]["message"]["params"]["text"]
            .as_str()
            .expect("the text is recorded as a string");
        assert_eq!(recorded.len(), text.len(), "the message is not truncated");
        assert_eq!(lines[2]["appended"], json!(1));
    }

    #[test]
    fn a_full_queue_is_counted_and_reported_in_the_end_marker() {
        let mut fixture = Fixture::new(Policy {
            queue_capacity: 1,
            ..policy()
        });
        let (gate, blocked, release) = Gate::new();
        fixture.fs.gate(gate);
        let tap = fixture.tap();
        tap.record(message(0));
        assert!(
            blocked.recv_timeout(Duration::from_secs(10)).is_ok(),
            "the writer is parked inside its first write"
        );
        for index in 1..6 {
            tap.record(message(index));
        }
        assert!(tap.dropped() > 0, "a full queue must drop and count");
        release.send(()).expect("release the writer");
        fixture.shutdown();

        let lines = fixture.lines(&fixture.file());
        assert!(
            lines.iter().any(|line| line["event"] == json!("lost")),
            "loss is recorded explicitly: {lines:#?}"
        );
        let end = lines.last().expect("an end marker");
        assert_eq!(end["phase"], json!("end"));
        assert!(end["dropped"].as_u64().expect("a count") >= tap.dropped());
    }

    #[test]
    fn shutdown_drains_every_accepted_record_and_writes_the_end_marker() {
        let mut fixture = Fixture::new(policy());
        let tap = fixture.tap();
        for index in 0..200 {
            tap.record(message(index));
        }
        fixture.shutdown();

        let lines = fixture.lines(&fixture.file());
        assert_eq!(lines.len(), 202, "start, 200 records, end");
        let seqs: Vec<u64> = lines
            .iter()
            .map(|line| line["seq"].as_u64().expect("a sequence number"))
            .collect();
        assert_eq!(seqs, (0..202).collect::<Vec<u64>>());
        let end = lines.last().expect("an end marker");
        assert_eq!(end["appended"], json!(200));
        assert_eq!(end["dropped"], json!(0));
    }

    #[test]
    fn a_dropped_session_still_writes_its_end_marker() {
        let fixture = Fixture::new(policy());
        let fs = fixture.fs.clone();
        let path = fixture.file();
        fixture.tap().record(message(0));
        // No explicit shutdown: dropping the session is the whole protocol.
        drop(fixture);

        let text = fs.text(&path);
        assert!(text.ends_with('\n'), "every line is complete: {text:?}");
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
            .collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[2]["phase"], json!("end"));
    }

    #[test]
    fn records_after_shutdown_are_ignored() {
        let mut fixture = Fixture::new(policy());
        let tap = fixture.tap();
        tap.record(message(0));
        fixture.shutdown();
        tap.record(message(1));

        assert_eq!(tap.dropped(), 0, "a post-session record is not a loss");
        assert_eq!(fixture.lines(&fixture.file()).len(), 3);
    }

    #[test]
    fn every_sink_of_one_session_uses_the_same_file_name() {
        let mut fixture = Fixture::new(policy());
        fixture.tap().record(message(0));
        // The common sink's first record can arrive much later; the name is
        // still the session start, not the first-write minute.
        fixture.clock.set_unix_millis(START_MILLIS + 3 * 3_600_000);
        fixture.common_tap().record(message(1));
        fixture.tap().record(message(2));
        fixture.shutdown();

        let project = fixture.files_in(&fixture.project_dir());
        let common = fixture.files_in(&fixture.common_dir());
        assert_eq!(project.len(), 1, "{project:?}");
        assert_eq!(common.len(), 1, "{common:?}");
        assert_eq!(
            project[0].file_name(),
            common[0].file_name(),
            "the common and project sinks share the name"
        );
        assert_eq!(
            common[0].file_name().unwrap().to_string_lossy(),
            "20261007-2200-0123456789abcdef0123456789abcdef.jsonl"
        );
        // Both files carry the shared id in their lines.
        for path in [&project[0], &common[0]] {
            let lines = fixture.lines(path);
            assert!(
                lines
                    .iter()
                    .all(|line| line["session"] == json!(session_id().as_str())),
                "every line names the file id: {lines:#?}"
            );
        }
        let common_lines = fixture.lines(&common[0]);
        assert_eq!(common_lines[1]["scope"], json!("session"));
        assert!(common_lines[1].get("project").is_none());
        assert_eq!(common_lines[1]["time"], json!("2026-10-08T01:00:00.000Z"));
    }

    #[test]
    fn a_broker_can_record_a_common_sink_beside_a_project_sink() {
        let mut fixture = Fixture::new(policy());
        fixture
            .common_tap()
            .record(record::stream_closed(Boundary::Client, "eof"));
        let project_tap = fixture.tap();
        project_tap.record(record::bad_frame(Boundary::Backend, "bad frame", 10));
        // A second tap for the same sink is another handle, not another file.
        fixture
            .session
            .as_ref()
            .expect("still open")
            .tap(TapSpec::Project {
                key: fixture.project.clone(),
                backend: None,
            })
            .record(record::message(
                Direction::ClientToServer,
                Boundary::Client,
                &initialize(),
            ));
        fixture.shutdown();

        let common_files = fixture.files_in(&fixture.common_dir());
        assert_eq!(common_files.len(), 1);
        let lines = fixture.lines(&common_files[0]);
        assert_eq!(lines[1]["scope"], json!("session"));
        assert_eq!(lines[1]["event"], json!("stream_closed"));
        assert_eq!(lines[1]["reason"], json!("eof"));
        assert!(lines[1].get("project").is_none());

        let project_files = fixture.files_in(&fixture.project_dir());
        assert_eq!(
            project_files.len(),
            1,
            "one sink, one file: {project_files:?}"
        );
        let project = fixture.lines(&fixture.file());
        assert_eq!(project[1]["scope"], json!("project"));
        assert_eq!(project[1]["boundary"], json!("backend"));
        assert_eq!(project[1]["error"], json!("bad frame"));
        assert_eq!(project[2]["event"], json!("message"));
        assert_eq!(
            project.last().expect("an end marker")["phase"],
            json!("end")
        );
    }
}
