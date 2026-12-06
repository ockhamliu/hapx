// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Process-level end-to-end tests for `hapx serve lsp`.
//!
//! These tests spawn the real `hapx serve lsp` binary over real pipes and
//! drive it with framed JSON-RPC messages. `crates/lsp-test-server` plays the
//! part of the toolchain's Node executable (see its `mock-mode.txt` behavior),
//! so no real Node, shell, or DevEco installation is involved.
//!
//! Every test is hermetic: a fresh `tempdir` roots the `HAPX_DATA_DIR`
//! toolchain store (so the user's real configuration is never touched), a fake
//! `api-6.0-ide-1.0` toolchain is laid down on disk, and two HarmonyOS project
//! fixtures (`app-a`, `app-b`) provide the workspace roots. Timeouts are
//! always bounded (`recv_timeout`-style); no test ever sleeps.
//!
//! The shared fixture helper asks Cargo to update the mock binary once per
//! test process; a pre-existing profile binary is not assumed current.

use std::{
    io::{self, BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    process::{ChildStdin, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

#[path = "support/lsp_fixture.rs"]
mod lsp_fixture;

use lsp_server::{ErrorCode, Message, Notification, Request, RequestId, Response, ResponseError};
use serde_json::{Value, json};

/// How long the broker may produce **nothing observable at all** — no framed
/// message and no stderr line — before a wait that has a progress channel
/// gives up.
///
/// This governs every wait *after* the initialize handshake, where the broker
/// is answering requests and any output at all is evidence that it is working.
/// Every framed message and every stderr line the reader threads deliver resets
/// it (see [`LspProcess::recv_message`]).
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the broker's **startup** may produce nothing observable before the
/// wait says so — without failing.
///
/// The startup window has no client-visible progress event at all: the broker
/// prints nothing until it has spawned a backend, and the fixture prints only
/// once it has received `initialize`. Reproduced evidence: 8 of
/// 2400 loaded runs of `malformed_output_is_isolated` failed at exactly this
/// 12 s mark with `progress: nothing observable arrived during the wait` while
/// the broker process was still running — the box, not the broker, had
/// stopped. The bound is therefore reported, not enforced: a genuinely hung
/// broker still fails, at [`MESSAGE_CEILING`], and the line below is what
/// keeps the hang visible in the log early.
const SLOW_START_WARNING: Duration = Duration::from_secs(12);

/// The hard wall-clock cap on a single wait.
///
/// For the startup wait this *is* the failure detector, because that window has
/// no progress channel: a broker hung in its init deadlock and a broker starved
/// by a loaded machine are indistinguishable there, so the only sound detector
/// is whether the process is still alive. For every later wait the cap is an
/// anti-livelock guard instead — it is reachable only while the broker keeps
/// producing output, since a silent broker trips [`MESSAGE_TIMEOUT`] first.
const MESSAGE_CEILING: Duration = Duration::from_secs(300);

/// How often a wait re-checks the *other* observable channel — stderr while it
/// waits for a framed message. Only a wait that is receiving nothing pays this
/// latency; an arriving message returns immediately.
const PROGRESS_POLL: Duration = Duration::from_millis(50);

/// The broker waits `EXIT_TIMEOUT` (5s) for a stuck backend before finalizing;
/// the tests allow extra slack for process teardown.
const SHUTDOWN_BOUND: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// Framing helpers
// ---------------------------------------------------------------------------

/// Frame `message` with a `Content-Length` header and write it to `writer`.
///
/// The broker speaks standard JSON-RPC over stdio, so the payload carries the
/// `jsonrpc` member the way `lsp_server::Message::write` would emit it.
fn write_message(writer: &mut impl Write, message: &Message) -> io::Result<()> {
    let mut payload = serde_json::to_value(message)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    payload["jsonrpc"] = json!("2.0");
    let body = serde_json::to_vec(&payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

/// Read one framed message. `Ok(None)` means clean EOF before the headers.
fn read_message(reader: &mut impl BufRead) -> io::Result<Option<Message>> {
    let mut content_length: Option<usize> = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some(value) = trimmed.strip_prefix("Content-Length:") {
            content_length = Some(value.trim().parse().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid Content-Length header")
            })?);
        }
    }
    let Some(length) = content_length else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing Content-Length header",
        ));
    };
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    let message = serde_json::from_slice(&body)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some(message))
}

/// One-line description of a message for failure logs.
fn describe(message: &Message) -> String {
    match message {
        Message::Request(request) => {
            format!("request {} id={}", request.method, request.id)
        }
        Message::Response(response) => match &response.response_result {
            Ok(_) => format!("response id={} ok", response.id),
            Err(error) => format!(
                "response id={} error {} {}",
                response.id, error.code, error.message
            ),
        },
        Message::Notification(notification) => {
            format!("notification {}", notification.method)
        }
    }
}

// ---------------------------------------------------------------------------
// Broker process harness
// ---------------------------------------------------------------------------

/// The bounds one [`LspProcess`] waits run under.
///
/// Injectable so the *failure detectors* can be pinned by tests instead of by
/// waiting the production bounds out: a stub broker reaches the ceiling in
/// seconds, while a real `hapx serve lsp` uses [`WaitPolicy::production`].
#[derive(Clone, Copy)]
struct WaitPolicy {
    /// Hard cap on one wait (see [`MESSAGE_CEILING`]).
    ceiling: Duration,
    /// Silence a **post-handshake** wait tolerates before it declares the
    /// broker gone (see [`MESSAGE_TIMEOUT`]).
    ///
    /// The startup wait, which has no progress channel, does not read this:
    /// only the process's death or `ceiling` ends it. Every wait after the
    /// handshake does, so relaxing the startup detector must not relax this
    /// one — a point pinned by
    /// `a_broker_that_answers_then_goes_silent_still_fails_the_handshake_bound`.
    silence: Duration,
    /// Silence after which the startup wait logs a warning without failing
    /// (see [`SLOW_START_WARNING`]).
    slow_start_warning: Duration,
}

impl WaitPolicy {
    /// What a real `hapx serve lsp` wait runs under.
    fn production() -> Self {
        Self {
            ceiling: MESSAGE_CEILING,
            silence: MESSAGE_TIMEOUT,
            slow_start_warning: SLOW_START_WARNING,
        }
    }
}

/// A running `hapx serve lsp` child driven over real pipes.
///
/// A reader thread parses framed stdout messages into `rx`; a second thread
/// forwards stderr lines into `stderr_rx`; a reaper thread reports the exit
/// status on `exit_rx`. Drop signals the child by pid so a panicking test can
/// never leave a broker behind.
struct LspProcess {
    pid: u32,
    stdin: Option<BufWriter<ChildStdin>>,
    rx: mpsc::Receiver<Message>,
    /// Why stdout closed early, if it did (EOF is expected only at the end).
    read_error: Arc<Mutex<Option<String>>>,
    /// Signalled once the stdout reader has stored its diagnosis, so a wait can
    /// observe the end of the stream instead of racing it (see
    /// [`LspProcess::read_error_text_after_eof`]).
    stdout_closed: mpsc::Receiver<()>,
    stderr_rx: mpsc::Receiver<String>,
    exit_rx: mpsc::Receiver<io::Result<ExitStatus>>,
    /// Log of every message and stderr line observed, for failure reports.
    observed: Vec<String>,
    stderr_log: Vec<String>,
    /// The wait bounds this process was started with.
    policy: WaitPolicy,
    /// `slow start` diagnostics this process's startup wait emitted, so a test
    /// can pin them even though libtest captures the live stderr line.
    slow_start_warnings: Vec<String>,
}

impl LspProcess {
    /// Send one framed message, returning a write error instead of panicking.
    fn try_send(&mut self, message: Message) -> io::Result<()> {
        let writer = self
            .stdin
            .as_mut()
            .expect("broker stdin must still be open");
        write_message(writer, &message)
    }

    /// Send one framed message to the broker.
    fn send(&mut self, message: Message) {
        self.try_send(message)
            .unwrap_or_else(|error| panic!("writing to the broker failed: {error}"));
    }

    /// Receiver-side snapshot of the reader thread's failure, if any.
    fn read_error_text(&self) -> String {
        self.read_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .unwrap_or_else(|| "<none>".to_owned())
    }

    /// Wait (bounded) for the stdout reader to finish, then return its
    /// diagnosis.
    ///
    /// `wait_for_exit` returns as soon as the child is reaped, but the reader
    /// thread runs on its own schedule: under load it can still be between
    /// `read` returning zero and publishing the diagnosis when the assertion
    /// runs. Under a *load-sensitive* suite that made the strict assertion below
    /// flaky — without weakening it. This wait orders the two, so
    /// the assertion keeps asking the same question: did the broker's stdout
    /// end cleanly, or did it carry a frame that was not LSP?
    fn read_error_text_after_eof(&self, bound: Duration) -> String {
        match self.stdout_closed.recv_timeout(bound) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => panic!(
                "the stdout reader did not report the end of the broker's stream within \
                 {bound:?}\n{}",
                self.read_error_text(),
            ),
        }
        self.read_error_text()
    }

    /// Receive the next framed message under the **silence** policy.
    ///
    /// `silence` bounds producing **nothing at all**: it is reset by every
    /// framed message and every stderr line the reader threads deliver, while
    /// [`MESSAGE_CEILING`] caps the call. The post-handshake waits pass
    /// [`WaitPolicy::silence`], which is what keeps the startup wait's relaxed
    /// detector from relaxing them too. A failure therefore names one of two
    /// distinct states instead of reporting a bare number: a broker that
    /// stopped producing output while still running ("not yet" became "not"),
    /// or one that went away (stdout closed, or the process was reaped).
    fn recv_message(&mut self, silence: Duration) -> Message {
        let ceiling = Instant::now() + self.policy.ceiling;
        self.recv_within(Some(silence), ceiling, "a broker message")
    }

    /// Receive the next framed message under the **startup** policy: the
    /// process's own liveness, or `ceiling`.
    ///
    /// The startup window has no progress channel to bound (see
    /// [`SLOW_START_WARNING`]), so the wait must not turn "this machine stopped
    /// for a while" into "the broker is broken". It ends on the broker's death
    /// immediately, on a `slow start` warning after `slow_start_warning` of
    /// silence, and on `ceiling`; only the last of those is a failure.
    ///
    /// `ceiling` is absolute and owned by the caller: the whole `initialize`
    /// window gets one deadline, so unrelated frames cannot renew it.
    fn recv_startup_message(&mut self, ceiling: Instant) -> Message {
        self.recv_within(None, ceiling, "the initialize response")
    }

    /// The one waiting loop both policies run through.
    ///
    /// `silence` is `Some` for a wait with a progress channel (any wait after
    /// the handshake) and `None` for the startup wait, which has none.
    ///
    /// `ceiling` is the **absolute** deadline of the whole wait, not of this
    /// call: the startup wait runs this loop once per message, so a deadline
    /// re-created here would let the peer renew its own timeout forever by
    /// sending unrelated frames.
    fn recv_within(
        &mut self,
        silence: Option<Duration>,
        ceiling: Instant,
        waiting_for: &str,
    ) -> Message {
        let start = Instant::now();
        let ceiling_bound = self.policy.ceiling;
        let mut silence_deadline = silence.map(|silence| start + silence);
        let mut warned = false;
        let mut progress = 0usize;
        let mut last_progress = start;
        loop {
            // A stderr line is observable progress even before any framed
            // message arrives: the fixture backends announce themselves there,
            // so their output proves the broker is past its own startup.
            while let Ok(line) = self.stderr_rx.try_recv() {
                self.stderr_log.push(line);
                progress += 1;
                last_progress = Instant::now();
                if let Some(silence) = silence {
                    silence_deadline = Some(last_progress + silence);
                }
                warned = false;
            }
            let now = Instant::now();
            if let Some(deadline) = silence_deadline
                && now >= deadline
            {
                let silence = silence.expect("a silence deadline implies a silence bound");
                panic!(
                    "the broker produced no output for {silence:?} while {waiting_for} was \
                     expected\n{}",
                    self.failure_state(waiting_for, start, progress, last_progress),
                );
            }
            if !warned && silence.is_none() && now >= start + self.policy.slow_start_warning {
                warned = true;
                self.warn_slow_start(waiting_for, progress);
            }
            if now >= ceiling {
                panic!(
                    "the broker is still running but never delivered {waiting_for} within {ceiling_bound:?}\n{}",
                    self.failure_state(waiting_for, start, progress, last_progress),
                );
            }
            let wait = silence_deadline
                .unwrap_or(ceiling)
                .min(ceiling)
                .saturating_duration_since(now)
                .min(PROGRESS_POLL);
            match self.rx.recv_timeout(wait) {
                Ok(message) => {
                    self.observed.push(describe(&message));
                    return message;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!(
                        "broker stdout closed while {waiting_for} was expected\n{}",
                        self.failure_state(waiting_for, start, progress, last_progress),
                    );
                }
            }
        }
    }

    /// Say that the startup wait is still waiting, and why that is not a
    /// failure.
    ///
    /// The line goes straight to file descriptor 2 instead of through
    /// `eprintln!`: libtest captures the standard streams of a *passing* test
    /// and discards them, and a slow start that then succeeds is exactly the
    /// case this line exists for. The same text is recorded on the process so a
    /// test can pin it without parsing a live log.
    fn warn_slow_start(&mut self, waiting_for: &str, progress: usize) {
        let silence = self.policy.slow_start_warning;
        let line = format!(
            "[lsp_process] slow start: pid {} produced no observable output for {silence:?} \
             while {waiting_for} was expected ({progress} event(s) so far); the machine may be \
             heavily loaded, so the wait continues while the process is alive (ceiling {:?})\n",
            self.pid, self.policy.ceiling,
        );
        #[cfg(unix)]
        {
            // A single short line, so one `write` cannot block on a full pipe.
            let _ = unsafe {
                libc::write(
                    2,
                    line.as_ptr().cast::<libc::c_void>(),
                    line.len() as libc::size_t,
                )
            };
        }
        #[cfg(not(unix))]
        eprint!("{line}");
        self.slow_start_warnings.push(line);
    }

    /// The broker's observable state at the moment a wait gave up.
    ///
    /// Every failure carries it: which wait expired, how long it waited, how
    /// many observable events arrived and when the last one did, whether the
    /// process is still alive, and the full stdout/stderr logs. That is what
    /// separates "the broker produced nothing" from "the broker was still
    /// working when the bound expired".
    fn failure_state(
        &mut self,
        waiting_for: &str,
        start: Instant,
        progress: usize,
        last_progress: Instant,
    ) -> String {
        let elapsed = start.elapsed().as_secs_f64();
        let liveness = match self.exit_rx.try_recv() {
            Ok(Ok(status)) => format!("the broker exited ({status})"),
            Ok(Err(error)) => format!("waiting for the broker failed: {error}"),
            Err(mpsc::TryRecvError::Empty) => "the broker is still running".to_owned(),
            Err(mpsc::TryRecvError::Disconnected) => "the broker exit reporter vanished".to_owned(),
        };
        let observed = if progress == 0 {
            "nothing observable arrived during the wait".to_owned()
        } else {
            format!(
                "{progress} observable event(s) arrived, the last {:.1}s ago",
                last_progress.elapsed().as_secs_f64()
            )
        };
        let warnings = if self.slow_start_warnings.is_empty() {
            "<none>".to_owned()
        } else {
            self.slow_start_warnings.join("").trim_end().to_owned()
        };
        format!(
            "gave up on {waiting_for} after {elapsed:.1}s (pid {})\n\
             broker state: {liveness}\n\
             progress: {observed}\n\
             slow-start warnings: {warnings}\n\
             stdout read error: {}\n\
             stdout so far:\n{}\n\
             stderr so far:\n{}",
            self.pid,
            self.read_error_text(),
            self.observed.join("\n"),
            self.stderr_log.join("\n"),
        )
    }

    /// Wait until the accumulated stderr text matches `regex` (DOTALL).
    ///
    /// Two backends share the broker's stderr pipe, so their writes can
    /// interleave at byte boundaries; matching the accumulated stream tolerates
    /// that while still pinning mode/project order within each backend's own
    /// output.
    ///
    /// Like [`Self::recv_message`] the bound is a *silence* bound, on this
    /// channel: each line the broker writes on stderr restarts it, so a backend
    /// that is talking is not failed for being slow, while a broker that writes
    /// nothing at all for the policy's silence bound ([`MESSAGE_TIMEOUT`] in
    /// production) still is. [`MESSAGE_CEILING`] caps the call. Stdout messages
    /// are deliberately **not** drained here — one this wait consumed would be
    /// lost to the wait that wanted it — so only stderr resets the clock; the
    /// failure report still lists whatever stdout already carried, which is how
    /// a failure says whether the broker was alive.
    fn expect_stderr_regex(&mut self, pattern: &str) {
        let regex = match regex::Regex::new(&format!("(?s){pattern}")) {
            Ok(regex) => regex,
            Err(error) => panic!("invalid stderr pattern {pattern:?}: {error}"),
        };
        let silence = self.policy.silence;
        let ceiling_bound = self.policy.ceiling;
        let start = Instant::now();
        let ceiling = start + ceiling_bound;
        let mut silence_deadline = start + silence;
        let mut progress = 0usize;
        let mut last_progress = start;
        loop {
            let text = self.stderr_log.join("\n");
            if regex.is_match(&text) {
                return;
            }
            let now = Instant::now();
            if now >= silence_deadline {
                panic!(
                    "the broker wrote no stderr for {silence:?} while {pattern:?} was \
                     expected\n{}",
                    self.failure_state("a matching stderr line", start, progress, last_progress),
                );
            }
            if now >= ceiling {
                panic!(
                    "the broker kept writing stderr for {ceiling_bound:?} without ever matching \
                     {pattern:?}\n{}",
                    self.failure_state("a matching stderr line", start, progress, last_progress),
                );
            }
            let wait = silence_deadline
                .min(ceiling)
                .saturating_duration_since(now)
                .min(PROGRESS_POLL);
            match self.stderr_rx.recv_timeout(wait) {
                Ok(line) => {
                    self.stderr_log.push(line);
                    progress += 1;
                    last_progress = Instant::now();
                    silence_deadline = last_progress + silence;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    panic!(
                        "broker stderr closed while {pattern:?} was expected\n{}",
                        self.failure_state(
                            "a matching stderr line",
                            start,
                            progress,
                            last_progress
                        ),
                    );
                }
            }
        }
    }

    /// Send the `initialize` request and return the single merged response.
    ///
    /// The wait runs under the **startup** policy, not the silence policy: this
    /// window has no progress channel, so the broker's death or the ceiling are
    /// its only sound detectors (see [`SLOW_START_WARNING`] and the reproduced
    ///  evidence). A silence of `slow_start_warning` is logged without
    /// failing, which keeps a genuine init hang visible early.
    fn initialize(&mut self, params: Value) -> Value {
        match self.initialize_response(params) {
            Ok(result) => {
                assert_eq!(
                    result["serverInfo"]["name"],
                    json!("hapx"),
                    "the merged initialize response must identify hapx"
                );
                result
            }
            Err(error) => panic!("initialize failed: {} {}", error.code, error.message),
        }
    }

    /// Send `initialize` and return the response result or its protocol error.
    fn initialize_response(&mut self, params: Value) -> Result<Value, ResponseError> {
        if let Err(error) = self.try_send(Message::Request(Request::new(
            RequestId::from(1),
            "initialize".to_owned(),
            params,
        ))) {
            let diagnosis = self.read_error_text_after_eof(Duration::from_secs(5));
            panic!(
                "broker stdout closed while the initialize response was expected: writing to the \
                 broker failed: {error}; stdout read error: {diagnosis}"
            );
        }
        let expected = RequestId::from(1);
        // The ceiling is fixed before the loop so that a stub (or a broken
        // broker) that keeps sending unrelated frames cannot extend the startup
        // window indefinitely: one `initialize` window, one absolute deadline.
        let ceiling = Instant::now() + self.policy.ceiling;
        let response = loop {
            match self.recv_startup_message(ceiling) {
                Message::Response(response) if response.id == expected => break response,
                _ => {}
            }
        };
        response.response_result
    }

    /// Forward the `initialized` notification to the backends.
    fn initialized(&mut self) {
        self.send(Message::Notification(Notification::new(
            "initialized".to_owned(),
            json!({}),
        )));
    }

    /// Send a request and wait for its response with the client's id restored.
    fn request(&mut self, id: i32, method: &str, params: Value) -> Response {
        self.send(Message::Request(Request::new(
            RequestId::from(id),
            method.to_owned(),
            params,
        )));
        self.expect_response(id)
    }

    /// Send `textDocument/didOpen` for `uri` (the fixture replies with
    /// diagnostics for that exact uri).
    fn did_open(&mut self, uri: &str) {
        self.send(Message::Notification(Notification::new(
            "textDocument/didOpen".to_owned(),
            json!({ "textDocument": { "uri": uri, "languageId": "ets", "version": 1, "text": "" } }),
        )));
    }

    /// Consume messages until the response carrying `id` arrives.
    ///
    /// Every stray message the broker sends (diagnostics, showMessage, backend
    /// requests) is itself observable progress, so the per-message silence
    /// bound keeps the wait alive; [`MESSAGE_CEILING`] is the only total bound.
    fn expect_response(&mut self, id: i32) -> Response {
        let expected = RequestId::from(id);
        let start = Instant::now();
        let ceiling = self.policy.ceiling;
        loop {
            match self.recv_message(self.policy.silence) {
                Message::Response(response) if response.id == expected => return response,
                // Anything else has already been logged; keep waiting.
                _ => assert!(
                    start.elapsed() < ceiling,
                    "the broker answered other messages for {ceiling:?} but never response \
                     id {id}"
                ),
            }
        }
    }

    /// Send a request whose expected outcome is a JSON-RPC error response.
    fn expect_response_error(&mut self, id: i32, method: &str, params: Value) -> ResponseError {
        let response = self.request(id, method, params);
        match response.response_result {
            Ok(value) => panic!("expected an error response for {method} (id {id}), got {value}"),
            Err(error) => error,
        }
    }

    /// Consume messages until a request with `method` arrives, with `silence`
    /// as the bound on the broker producing nothing at all.
    fn expect_request_within(&mut self, method: &str, silence: Duration) -> Request {
        let start = Instant::now();
        let ceiling = self.policy.ceiling;
        loop {
            match self.recv_message(silence) {
                Message::Request(request) if request.method == method => return request,
                _ => assert!(
                    start.elapsed() < ceiling,
                    "the broker sent other messages for {ceiling:?} but never a {method} \
                     request"
                ),
            }
        }
    }

    /// Consume messages until a notification with `method` arrives.
    ///
    /// A post-handshake wait like [`Self::expect_response`], so it reads the
    /// policy's **silence** bound: a broker that stays alive but stops
    /// producing output is a failure here, whatever the startup wait tolerates.
    fn expect_notification(&mut self, method: &str) -> Notification {
        let start = Instant::now();
        let ceiling = self.policy.ceiling;
        loop {
            match self.recv_message(self.policy.silence) {
                Message::Notification(notification) if notification.method == method => {
                    return notification;
                }
                _ => assert!(
                    start.elapsed() < ceiling,
                    "the broker produced messages for {ceiling:?} but never notification \
                     {method}"
                ),
            }
        }
    }

    /// Perform the happy-path lifecycle: shutdown, exit, prompt process exit.
    fn shutdown_and_exit(&mut self, shutdown_id: i32) {
        let response = self.request(shutdown_id, "shutdown", Value::Null);
        assert!(
            response.response_result.is_ok(),
            "shutdown must answer null"
        );
        self.send_exit();
        let status = self.wait_for_exit(SHUTDOWN_BOUND);
        assert!(
            status.success(),
            "hapx must exit cleanly after shutdown, got {status}"
        );
    }

    /// Send the `exit` notification.
    fn send_exit(&mut self) {
        self.send(Message::Notification(Notification::new(
            "exit".to_owned(),
            Value::Null,
        )));
    }

    /// Wait for the broker process to exit within `bound` and return its status.
    fn wait_for_exit(&mut self, bound: Duration) -> ExitStatus {
        // Closing our stdin handle lets the broker's stdio reader wind down.
        self.stdin.take();
        match self.exit_rx.recv_timeout(bound) {
            Ok(Ok(status)) => status,
            Ok(Err(error)) => panic!("waiting for the broker failed: {error}"),
            Err(mpsc::RecvTimeoutError::Timeout) => panic!(
                "broker did not exit within {bound:?} (pid {})\nstderr so far:\n{}",
                self.pid,
                self.stderr_log.join("\n"),
            ),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("broker exit reporter vanished (pid {})", self.pid)
            }
        }
    }
}

impl Drop for LspProcess {
    fn drop(&mut self) {
        let _ = self.stdin.take();
        #[cfg(unix)]
        {
            // The reaper thread owns the Child handle, so signal by pid.
            // SIGKILL is harmless if the process has already been reaped.
            // (On non-Unix the child is left to the OS process reaper.)
            unsafe {
                let _ = libc::kill(self.pid as libc::pid_t, libc::SIGKILL);
            }
        }
    }
}

/// Spawn `hapx serve lsp` with a hermetic toolchain store and piped stdio.
///
/// `state_dir` is exported as `HAPX_STATE_DIR`, which is where the debug-build
/// protocol trace writes: a test must never leave a trace in the user's real
/// hapx log directory.
fn start_broker(
    cwd: &Path,
    data_dir: &Path,
    state_dir: &Path,
    project_paths: &[&Path],
) -> LspProcess {
    start_broker_with_args(cwd, data_dir, state_dir, &[], project_paths)
}

/// [`start_broker`] with extra `hapx serve lsp` arguments.
fn start_broker_with_args(
    cwd: &Path,
    data_dir: &Path,
    state_dir: &Path,
    extra_args: &[&str],
    project_paths: &[&Path],
) -> LspProcess {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
    command.arg("serve").arg("lsp");
    for argument in extra_args {
        command.arg(argument);
    }
    for path in project_paths {
        command.arg("--project-path").arg(path);
    }
    command
        .current_dir(cwd)
        .env("HAPX_DATA_DIR", data_dir)
        .env("HAPX_STATE_DIR", state_dir)
        .env("HAPX_TOOLCHAIN", "api-6.0-ide-1.0");
    spawn_lsp_process(&mut command, WaitPolicy::production())
}

/// Spawn a program that is *not* `hapx serve lsp` inside the same harness, with
/// explicit wait bounds.
///
/// The failure detectors this harness relies on cannot be produced
/// deterministically by the real broker: it neither dies without answering nor
/// stays alive without ever answering, and it never answers a handshake and
/// then goes quiet. A stub can do all three, which is what keeps those branches
/// from existing untested.
#[cfg(unix)]
fn start_stub_broker(program: &str, args: &[&str], policy: WaitPolicy) -> LspProcess {
    let mut command = Command::new(program);
    command.args(args);
    spawn_lsp_process(&mut command, policy)
}

/// Attach the harness — piped stdio, the two reader threads and the reaper — to
/// a prepared `command`, and return the live [`LspProcess`].
fn spawn_lsp_process(command: &mut Command, policy: WaitPolicy) -> LspProcess {
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("failed to spawn the broker process");
    let pid = child.id();
    let stdin = child.stdin.take().expect("stdin was piped");
    let stdout = child.stdout.take().expect("stdout was piped");
    let stderr = child.stderr.take().expect("stderr was piped");

    let (tx, rx) = mpsc::channel();
    let read_error = Arc::new(Mutex::new(None));
    let reader_error = Arc::clone(&read_error);
    let (stdout_closed_tx, stdout_closed) = mpsc::channel();
    thread::Builder::new()
        .name("hapx-test-stdout".to_owned())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_message(&mut reader) {
                    Ok(Some(message)) => {
                        if tx.send(message).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {
                        *reader_error
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            Some("broker stdout reached EOF".to_owned());
                        break;
                    }
                    Err(error) => {
                        *reader_error
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            Some(format!("broker stdout framing error: {error}"));
                        break;
                    }
                }
            }
            // Publish the end of the stream *after* the diagnosis is stored, so
            // a waiter can never see the signal without the reason.
            let _ = stdout_closed_tx.send(());
        })
        .expect("failed to spawn the stdout reader");

    let (stderr_tx, stderr_rx) = mpsc::channel();
    thread::Builder::new()
        .name("hapx-test-stderr".to_owned())
        .spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if stderr_tx.send(line).is_err() {
                    break;
                }
            }
        })
        .expect("failed to spawn the stderr reader");

    let child = Arc::new(Mutex::new(child));
    let (exit_tx, exit_rx) = mpsc::channel();
    let reaper_child = Arc::clone(&child);
    thread::Builder::new()
        .name("hapx-test-reaper".to_owned())
        .spawn(move || {
            let result = match reaper_child.lock() {
                Ok(mut child) => child.wait(),
                Err(_) => Err(io::Error::other("child handle poisoned")),
            };
            let _ = exit_tx.send(result);
        })
        .expect("failed to spawn the reaper");

    LspProcess {
        pid,
        stdin: Some(BufWriter::new(stdin)),
        rx,
        read_error,
        stdout_closed,
        stderr_rx,
        exit_rx,
        observed: Vec::new(),
        stderr_log: Vec::new(),
        policy,
        slow_start_warnings: Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Fixtures on disk
// ---------------------------------------------------------------------------

/// Create a directory that discovery recognizes as a HarmonyOS project root.
///
/// `mock-mode.txt` inside the root selects the fixture's behavior, since the
/// broker starts each backend with the project root as its working directory.
fn project_fixture(parent: &Path, name: &str, mode: &str) -> PathBuf {
    let root = parent.join(name);
    std::fs::create_dir_all(root.join("hvigor")).unwrap();
    std::fs::write(root.join("hvigor/hvigor-config.json5"), "{}").unwrap();
    std::fs::write(root.join("build-profile.json5"), "{ modules: [] }").unwrap();
    std::fs::write(root.join("mock-mode.txt"), format!("{mode}\n")).unwrap();
    root
}

/// Lay down a fake `api-6.0-ide-1.0` toolchain whose Node executable is the
/// fixture binary and whose ace-server entry only needs to exist.
fn toolchain_fixture(data_dir: &Path, node_executable: &Path) {
    let ide = data_dir.join("toolchains/api-6.0-ide-1.0/ide");
    let node = ide.join("tools/node/bin/node");
    std::fs::create_dir_all(node.parent().unwrap()).unwrap();
    std::fs::copy(node_executable, &node).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&node).unwrap().permissions();
        permissions.set_mode(permissions.mode() | 0o111);
        std::fs::set_permissions(&node, permissions).unwrap();
    }
    let entry = ide.join("plugins/openharmony/ace-server/out/standardIndex/index.js");
    std::fs::create_dir_all(entry.parent().unwrap()).unwrap();
    std::fs::write(&entry, "// the fixture ignores its arguments").unwrap();
    // The broker validates the toolchain SDK before starting a backend; the
    // fixture only needs the identity file the validator checks.
    let sdk = ide.join("sdk/default");
    std::fs::create_dir_all(&sdk).unwrap();
    std::fs::write(sdk.join("sdk-pkg.json"), "{}").unwrap();
}

/// Canonical paths for a two-project workspace plus its isolated toolchain
/// store. macOS `tempfile` paths under `/var` are symlinks to `/private/var`;
/// the broker canonicalizes project roots, so everything is created under the
/// canonical path.
struct TestWorkspace {
    _tempdir: tempfile::TempDir,
    parent: PathBuf,
    /// Project 0: sorted first, always in `normal` unless a test says otherwise.
    app_a: PathBuf,
    /// Project 1: the second project, mode chosen per test.
    app_b: PathBuf,
    data_dir: PathBuf,
    /// The hermetic `HAPX_STATE_DIR`: the debug-build trace writes below it.
    state_dir: PathBuf,
}

impl TestWorkspace {
    fn new(mode_a: &str, mode_b: &str) -> Self {
        let tempdir = tempfile::tempdir().unwrap();
        let parent = tempdir.path().canonicalize().unwrap();
        let data_dir = parent.join("data");
        toolchain_fixture(&data_dir, &lsp_fixture::binary());
        let app_a = project_fixture(&parent, "app-a", mode_a);
        let app_b = project_fixture(&parent, "app-b", mode_b);
        let state_dir = parent.join("state");
        Self {
            _tempdir: tempdir,
            parent,
            app_a,
            app_b,
            data_dir,
            state_dir,
        }
    }
}

/// Percent-encode a filesystem path into a `file:` URI.
///
/// A raw `format!("file://{}", path.display())` is not a URI: the canonical
/// temp directory can sit under a volume whose name contains a space, and the
/// language server re-serialises the URI percent-encoded. Building the URI the
/// same way a real client does keeps the expectations below byte-identical to
/// what the broker emits.
fn file_uri(path: &Path) -> String {
    url::Url::from_file_path(path)
        .expect("test fixture paths are absolute")
        .to_string()
}

/// A document inside a project root (owner routing only needs the prefix).
fn document_uri(root: &Path) -> String {
    file_uri(&root.join("entry/src/main/ets/Page.ets"))
}

/// `mock mode=<mode> initialized folders=[...]` stderr output proves each
/// backend received exactly one project root. The two backends concurrently
/// stream their lines into the broker's shared stderr pipe, so the match is
/// made against the accumulated stream instead of one atomic line, and the
/// `["<uri>"]` brackets are not required to be adjacent to the uri.
fn expect_backend_initialized(
    client: &mut LspProcess,
    mode_a: &str,
    mode_b: &str,
    uri_a: &str,
    uri_b: &str,
) {
    client.expect_stderr_regex(&format!(
        "mock mode=.*?{}.*?initialized folders=.*?{}",
        regex::escape(mode_a),
        regex::escape(uri_a),
    ));
    client.expect_stderr_regex(&format!(
        "mock mode=.*?{}.*?initialized folders=.*?{}",
        regex::escape(mode_b),
        regex::escape(uri_b),
    ));
}

/// `mock mode=<mode> cwd=<project root>` lines pin the backend working
/// directory to each project root.
fn expect_backend_cwd(client: &mut LspProcess, mode_a: &str, mode_b: &str, a: &Path, b: &Path) {
    client.expect_stderr_regex(&format!(
        "mock mode=.*?{} cwd={}",
        regex::escape(mode_a),
        regex::escape(
            &arkts_lsp::text::normalize_path_spelling(
                a.canonicalize().unwrap_or_else(|_| a.to_path_buf()),
            )
            .display()
            .to_string()
        ),
    ));
    client.expect_stderr_regex(&format!(
        "mock mode=.*?{} cwd={}",
        regex::escape(mode_b),
        regex::escape(
            &arkts_lsp::text::normalize_path_spelling(
                b.canonicalize().unwrap_or_else(|_| b.to_path_buf()),
            )
            .display()
            .to_string()
        ),
    ));
}

fn hover_params(uri: &str) -> Value {
    json!({ "textDocument": { "uri": uri } })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// A toolchain whose SDK identity is missing fails `initialize` with the
/// project and toolchain named, instead of starting a backend with no SDK.
#[test]
fn a_toolchain_without_an_sdk_fails_initialize_with_an_actionable_error() {
    let workspace = TestWorkspace::new("normal", "normal");
    std::fs::remove_file(
        workspace
            .data_dir
            .join("toolchains/api-6.0-ide-1.0/ide/sdk/default/sdk-pkg.json"),
    )
    .expect("the fixture wrote the SDK identity");

    let mut client = start_broker(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.state_dir,
        &[&workspace.app_a],
    );
    let error = client
        .initialize_response(json!({
            "processId": null,
            "rootUri": file_uri(&workspace.parent),
            "workspaceFolders": [{ "uri": file_uri(&workspace.app_a), "name": "app-a" }],
            "capabilities": {},
        }))
        .expect_err("a missing SDK must fail initialize");

    assert_eq!(error.code, -32603);
    assert!(
        error.message.contains("no usable SDK"),
        "the error must name the missing SDK: {}",
        error.message
    );
    assert!(
        error.message.contains("api-6.0-ide-1.0"),
        "the error must name the toolchain: {}",
        error.message
    );
    let status = client.wait_for_exit(Duration::from_secs(10));
    assert!(
        !status.success(),
        "the broker must not keep the session alive"
    );
}

/// Explicit `--project-path` values win over the client's workspace folders:
/// Explicit `--project-path` values win over the client's workspace folders:
/// both projects initialize even though the client only listed one folder.
#[test]
fn explicit_projects_win_over_workspace_folders() {
    let workspace = TestWorkspace::new("normal", "normal");
    let uri_a = file_uri(&workspace.app_a);
    let uri_b = file_uri(&workspace.app_b);

    let mut client = start_broker(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.state_dir,
        &[&workspace.app_a, &workspace.app_b],
    );
    let merged = client.initialize(json!({
        "processId": null,
        "rootUri": file_uri(&workspace.parent),
        "workspaceFolders": [{ "uri": uri_a.clone(), "name": "app-a" }],
        "capabilities": {},
    }));
    client.initialized();

    // Both explicit projects initialized with exactly one folder each.
    expect_backend_initialized(&mut client, "normal", "normal", &uri_a, &uri_b);
    expect_backend_cwd(
        &mut client,
        "normal",
        "normal",
        &workspace.app_a,
        &workspace.app_b,
    );

    // The merged initialize result arrived in one response with hapx's identity.
    assert!(
        merged["capabilities"]["hoverProvider"].as_bool() == Some(true),
        "merged capabilities must keep the backend's hover provider"
    );

    // Hover routes to the owning project with the client's id restored.
    let hover_a = client.request(
        2,
        "textDocument/hover",
        hover_params(&document_uri(&workspace.app_a)),
    );
    assert_eq!(
        hover_a.response_result.ok().unwrap()["contents"]["value"],
        json!("mock hover")
    );
    let hover_b = client.request(
        3,
        "textDocument/hover",
        hover_params(&document_uri(&workspace.app_b)),
    );
    assert_eq!(
        hover_b.response_result.ok().unwrap()["contents"]["value"],
        json!("mock hover")
    );

    client.shutdown_and_exit(4);
}

/// Without `--project-path`, the broker scans the workspace root downward and
/// finds both projects; document traffic routes per project.
#[test]
fn downward_discovery_finds_both_projects() {
    let workspace = TestWorkspace::new("normal", "normal");
    let uri_a = file_uri(&workspace.app_a);
    let uri_b = file_uri(&workspace.app_b);
    let document_a = document_uri(&workspace.app_a);
    let document_b = document_uri(&workspace.app_b);

    let mut client = start_broker(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.state_dir,
        &[],
    );
    let _merged = client.initialize(json!({
        "workspaceFolders": [{ "uri": file_uri(&workspace.parent), "name": "parent" }],
        "capabilities": {},
    }));
    client.initialized();

    expect_backend_initialized(&mut client, "normal", "normal", &uri_a, &uri_b);
    expect_backend_cwd(
        &mut client,
        "normal",
        "normal",
        &workspace.app_a,
        &workspace.app_b,
    );

    // didOpen in B produces diagnostics carrying B's exact uri.
    client.did_open(&document_b);
    let diagnostics = client.expect_notification("window/publishDiagnostics");
    assert_eq!(diagnostics.params["uri"], json!(document_b));
    let message = diagnostics.params["diagnostics"][0]["message"]
        .as_str()
        .expect("fixture diagnostics carry a message");
    assert!(message.contains("Page.ets"), "{message}");

    // hover in A and definition in B both round-trip with restored ids.
    let hover = client.request(3, "textDocument/hover", hover_params(&document_a));
    assert_eq!(
        hover.response_result.ok().unwrap()["contents"]["value"],
        json!("mock hover")
    );
    let definition = client.request(4, "textDocument/definition", hover_params(&document_b));
    assert_eq!(definition.response_result.ok().unwrap(), json!([]));

    // A second didOpen in A proves diagnostics from A carry A's uri too.
    client.did_open(&document_a);
    let diagnostics = client.expect_notification("window/publishDiagnostics");
    assert_eq!(diagnostics.params["uri"], json!(document_a));

    client.shutdown_and_exit(5);
}

/// The `rootUri` fallback (no `workspaceFolders`) reaches the same discovery
/// path and finds both projects below the parent.
#[test]
fn root_uri_fallback_discovers_both_projects() {
    let workspace = TestWorkspace::new("normal", "normal");
    let uri_a = file_uri(&workspace.app_a);
    let uri_b = file_uri(&workspace.app_b);

    let mut client = start_broker(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.state_dir,
        &[],
    );
    let _merged = client.initialize(json!({
        "workspaceFolders": null,
        "rootUri": file_uri(&workspace.parent),
        "capabilities": {},
    }));
    client.initialized();

    expect_backend_initialized(&mut client, "normal", "normal", &uri_a, &uri_b);
    expect_backend_cwd(
        &mut client,
        "normal",
        "normal",
        &workspace.app_a,
        &workspace.app_b,
    );

    // Traffic still routes per project.
    let hover = client.request(
        2,
        "textDocument/hover",
        hover_params(&document_uri(&workspace.app_a)),
    );
    assert_eq!(
        hover.response_result.ok().unwrap()["contents"]["value"],
        json!("mock hover")
    );

    client.shutdown_and_exit(3);
}

/// Backend-originated requests get project-namespaced ids; answering them keeps
/// the broker's own id bookkeeping consistent.
#[test]
fn duplicate_backend_ids_are_remapped() {
    let workspace = TestWorkspace::new("duplicate-ids", "duplicate-ids");

    let mut client = start_broker(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.state_dir,
        &[],
    );
    let _merged = client.initialize(json!({
        "workspaceFolders": [{ "uri": file_uri(&workspace.parent), "name": "parent" }],
        "capabilities": {},
    }));
    client.initialized();

    // Both fixtures emit a `workspace/configuration` request with the numeric
    // id 1 right after initialize; the broker must remap them to distinct
    // project-namespaced request ids before showing them to the client. The
    // remap must restore the project index and keep the sequence distinct.
    let mut namespaces = Vec::new();
    for _ in 0..2 {
        let request =
            client.expect_request_within("workspace/configuration", Duration::from_secs(8));
        let request_id = serde_json::to_value(&request.id).expect("request id serializes");
        let text = request_id.as_str().expect("remapped ids are strings");
        let rest = text
            .strip_prefix("hapx/backend/")
            .expect("remapped ids are namespaced per project");
        let (project, sequence) = rest.split_once('/').expect("remapped id has a sequence");
        namespaces.push((project.to_owned(), sequence.to_owned()));
        client.send(Message::Response(Response::new_ok(
            request.id,
            json!({ "items": [] }),
        )));
    }
    namespaces.sort();
    assert_eq!(
        namespaces[0].0, "0",
        "one remapped request must belong to project 0: {namespaces:?}"
    );
    assert_eq!(
        namespaces[1].0, "1",
        "one remapped request must belong to project 1: {namespaces:?}"
    );
    assert_ne!(
        namespaces[0].1, namespaces[1].1,
        "the two remapped request ids must be distinct: {namespaces:?}"
    );

    // The fixtures only start serving once their configuration requests were
    // answered; a working hover proves the broker stayed consistent.
    let hover = client.request(
        2,
        "textDocument/hover",
        hover_params(&document_uri(&workspace.app_a)),
    );
    assert_eq!(
        hover.response_result.ok().unwrap()["contents"]["value"],
        json!("mock hover")
    );

    client.shutdown_and_exit(3);
}

/// A crashing backend takes only its own project down; the survivor keeps
/// serving and broadcast results exclude the dead project.
#[test]
fn crash_isolation() {
    let workspace = TestWorkspace::new("normal", "crash-after-initialize");

    let mut client = start_broker(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.state_dir,
        &[],
    );
    // The startup wait is bounded by the broker's liveness, not by wall clock:
    // this window has no observable progress to bound (a loaded machine can
    // starve it past any short bound without the broker being wrong). A genuine
    // init deadlock still fails at `MESSAGE_CEILING`, with a `slow start` line
    // at `SLOW_START_WARNING`.
    let _merged = client.initialize(json!({
        "workspaceFolders": [{ "uri": file_uri(&workspace.parent), "name": "parent" }],
        "capabilities": {},
    }));
    client.initialized();

    expect_backend_initialized(
        &mut client,
        "normal",
        "crash-after-initialize",
        &file_uri(&workspace.app_a),
        &file_uri(&workspace.app_b),
    );

    // The broker announces the crash with the project root and an exit code.
    // The code itself races: the backend reader reports -1 for the broken
    // stream while the reaper reports the real status 3, and whichever event
    // the broker processes first wins.
    let crash = client.expect_notification("window/showMessage");
    let message = crash.params["message"]
        .as_str()
        .expect("showMessage carries a message");
    assert!(
        message.contains(&workspace.app_b.display().to_string()),
        "showMessage must name the crashed project: {message}"
    );
    assert!(
        message.contains("code 3") || message.contains("code -1"),
        "showMessage must carry an exit code: {message}"
    );

    // Documents of the dead project are rejected, documents of the survivor work.
    let error = client.expect_response_error(
        2,
        "textDocument/hover",
        hover_params(&document_uri(&workspace.app_b)),
    );
    assert_eq!(error.code, ErrorCode::InternalError as i32);
    assert!(
        error
            .message
            .contains("backend for project 1 is not running"),
        "unexpected error: {}",
        error.message
    );

    let hover = client.request(
        3,
        "textDocument/hover",
        hover_params(&document_uri(&workspace.app_a)),
    );
    assert_eq!(
        hover.response_result.ok().unwrap()["contents"]["value"],
        json!("mock hover")
    );

    // workspace/symbol broadcasts only to the living project.
    let symbols = client.request_value(4, "workspace/symbol", Value::Null);
    let names = symbols
        .as_array()
        .expect("workspace/symbol merges into an array")
        .iter()
        .filter_map(|symbol| symbol["name"].as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, vec!["MockSymbol-app-a"]);

    client.shutdown_and_exit(5);
}

impl LspProcess {
    /// Send a request and return its successful result value.
    fn request_value(&mut self, id: i32, method: &str, params: Value) -> Value {
        let response = self.request(id, method, params);
        match response.response_result {
            Ok(value) => value,
            Err(error) => panic!(
                "request {method} (id {id}) returned error {} {}",
                error.code, error.message
            ),
        }
    }
}

/// Garbage on a backend's stdout kills only that backend; the other project
/// keeps working and the broker's own stdout stays pure framed LSP.
#[test]
#[cfg(unix)]
fn malformed_output_is_isolated() {
    let workspace = TestWorkspace::new("normal", "malformed-output");

    let mut client = start_broker(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.state_dir,
        &[],
    );
    // Same startup policy as `crash_isolation`: liveness plus the ceiling, not
    // a wall-clock guess (see the comment there).
    let _merged = client.initialize(json!({
        "workspaceFolders": [{ "uri": file_uri(&workspace.parent), "name": "parent" }],
        "capabilities": {},
    }));
    client.initialized();

    expect_backend_initialized(
        &mut client,
        "normal",
        "malformed-output",
        &file_uri(&workspace.app_a),
        &file_uri(&workspace.app_b),
    );

    // The malformed backend is torn down and reported. The reader detects the
    // broken stream (code -1) before the reaper can report any real status,
    // so -1 is deterministic here.
    let crash = client.expect_notification("window/showMessage");
    let message = crash.params["message"]
        .as_str()
        .expect("showMessage carries a message");
    assert!(
        message.contains(&workspace.app_b.display().to_string()),
        "showMessage must name the malformed project: {message}"
    );
    assert!(
        message.contains("code -1"),
        "showMessage must carry code -1: {message}"
    );

    // Everything that follows keeps parsing: the broker's stdout only ever
    // carries framed LSP messages.
    let error = client.expect_response_error(
        2,
        "textDocument/hover",
        hover_params(&document_uri(&workspace.app_b)),
    );
    assert_eq!(error.code, ErrorCode::InternalError as i32);
    assert!(
        error
            .message
            .contains("backend for project 1 is not running"),
        "unexpected error: {}",
        error.message
    );

    let hover = client.request(
        3,
        "textDocument/hover",
        hover_params(&document_uri(&workspace.app_a)),
    );
    assert_eq!(
        hover.response_result.ok().unwrap()["contents"]["value"],
        json!("mock hover")
    );

    client.shutdown_and_exit(4);
}

/// `ignore-shutdown` never answers `shutdown`; the broker finalizes on its own
/// deadline, still answers the client, and exits cleanly after `exit`.
#[test]
fn ignore_shutdown_still_finalizes() {
    let workspace = TestWorkspace::new("normal", "ignore-shutdown");

    let mut client = start_broker(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.state_dir,
        &[],
    );
    let _merged = client.initialize(json!({
        "workspaceFolders": [{ "uri": file_uri(&workspace.parent), "name": "parent" }],
        "capabilities": {},
    }));
    client.initialized();

    expect_backend_initialized(
        &mut client,
        "normal",
        "ignore-shutdown",
        &file_uri(&workspace.app_a),
        &file_uri(&workspace.app_b),
    );

    let shutdown_id = 2;
    client.send(Message::Request(Request::new(
        RequestId::from(shutdown_id),
        "shutdown".to_owned(),
        Value::Null,
    )));

    // The broker must not answer before its 5s deadline (nothing else is
    // expected on the wire during that window either).
    match client.rx.recv_timeout(Duration::from_secs(1)) {
        Err(mpsc::RecvTimeoutError::Timeout) => {}
        Ok(message) => panic!(
            "shutdown was answered before the broker deadline: {}",
            describe(&message)
        ),
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!(
            "broker stdout closed while the shutdown was still pending\nstderr:\n{}",
            client.stderr_log.join("\n")
        ),
    }

    // After the deadline the broker finalizes and answers the pending shutdown.
    // The wait is the same policy as everywhere else in this harness: the
    // broker's own output (including its finalize chatter on stderr) keeps it
    // alive, and only a broker that says nothing for the policy's silence bound
    // ([`MESSAGE_TIMEOUT`] in production) is declared gone.
    let start = Instant::now();
    let ceiling = client.policy.ceiling;
    loop {
        match client.recv_message(client.policy.silence) {
            Message::Response(response) if response.id == RequestId::from(shutdown_id) => {
                assert!(
                    response.response_result.is_ok(),
                    "finalized shutdown must answer null"
                );
                break;
            }
            _ => assert!(
                start.elapsed() < ceiling,
                "the broker produced messages for {ceiling:?} but never the finalized \
                 shutdown response"
            ),
        }
    }

    client.send_exit();
    let status = client.wait_for_exit(SHUTDOWN_BOUND);
    assert!(
        status.success(),
        "hapx must exit cleanly after the finalize, got {status}"
    );
}

/// Happy path with two healthy backends: initialize, hover both projects,
/// shutdown (prompt null), exit, clean process exit.
#[test]
fn clean_shutdown_and_child_cleanup() {
    let workspace = TestWorkspace::new("normal", "normal");

    let mut client = start_broker(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.state_dir,
        &[],
    );
    let _merged = client.initialize(json!({
        "workspaceFolders": [{ "uri": file_uri(&workspace.parent), "name": "parent" }],
        "capabilities": {},
    }));
    client.initialized();

    expect_backend_initialized(
        &mut client,
        "normal",
        "normal",
        &file_uri(&workspace.app_a),
        &file_uri(&workspace.app_b),
    );

    let hover_a = client.request(
        2,
        "textDocument/hover",
        hover_params(&document_uri(&workspace.app_a)),
    );
    assert_eq!(
        hover_a.response_result.ok().unwrap()["contents"]["value"],
        json!("mock hover")
    );
    let hover_b = client.request(
        3,
        "textDocument/hover",
        hover_params(&document_uri(&workspace.app_b)),
    );
    assert_eq!(
        hover_b.response_result.ok().unwrap()["contents"]["value"],
        json!("mock hover")
    );

    // Shutdown answers null once every backend answered; the process then
    // leaves promptly with status 0 and no child is left behind.
    let shutdown = client.request(4, "shutdown", Value::Null);
    assert!(shutdown.response_result.is_ok());
    client.send_exit();
    let started = Instant::now();
    let status = client.wait_for_exit(SHUTDOWN_BOUND);
    assert!(status.success(), "hapx must exit 0, got {status}");
    assert!(
        started.elapsed() < SHUTDOWN_BOUND,
        "the clean shutdown must not approach the finalize bound"
    );
}

// ---------------------------------------------------------------------------
// The wait policies' three failure detectors
// ---------------------------------------------------------------------------
//
// The startup window has no progress channel (see `SLOW_START_WARNING`), so the
// startup wait ends only on the process's death or on the ceiling. Every wait
// *after* the handshake still ends on silence. The real broker cannot be made
// to do any of those deterministically, so all three are pinned here with a
// stub that can: these tests are what keeps the relaxed startup detector honest
// — "the machine was slow" must not become "anything goes", and relaxing the
// startup wait must not relax the waits that follow it.

/// The text of a caught panic, for asserting on a failure's diagnosis.
#[cfg(unix)]
fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<String>() {
        return text.clone();
    }
    if let Some(text) = payload.downcast_ref::<&str>() {
        return (*text).to_owned();
    }
    "<non-string panic>".to_owned()
}

/// A stub broker that dies before answering fails **at once**: stdout closes
/// and the reader says so, long before the ceiling could expire.
#[cfg(unix)]
#[test]
fn a_broker_that_dies_without_answering_fails_at_once() {
    let mut client = start_stub_broker(
        "/bin/sh",
        &["-c", "exit 7"],
        WaitPolicy {
            ceiling: Duration::from_secs(60),
            silence: Duration::from_secs(30),
            slow_start_warning: Duration::from_secs(30),
        },
    );
    let started = Instant::now();
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.initialize(json!({ "capabilities": {} }));
    }))
    .expect_err("a broker that never answers must not satisfy initialize");
    let elapsed = started.elapsed();
    let text = panic_text(failure);
    assert!(
        text.contains("broker stdout closed while the initialize response was expected"),
        "the death is reported as a closed stream: {text}"
    );
    assert!(
        text.contains("stdout read error: broker stdout reached EOF"),
        "the reader's own diagnosis is attached: {text}"
    );
    assert!(
        elapsed < Duration::from_secs(30),
        "death must be detected without waiting any bound out, took {elapsed:?}"
    );
}

/// A stub broker that stays alive without ever answering fails **at the
/// ceiling** — and logs the slow start before that, so a real init hang is
/// still visible early.
///
/// The ceiling is injectable so this branch is pinned by a test that runs in
/// milliseconds instead of by one that waits the production 300 s.
#[cfg(unix)]
#[test]
fn a_broker_that_never_answers_fails_at_the_ceiling() {
    let ceiling = Duration::from_millis(900);
    let slow_start_warning = Duration::from_millis(300);
    let mut client = start_stub_broker(
        "/bin/sh",
        &["-c", "exec /bin/sleep 60"],
        WaitPolicy {
            ceiling,
            silence: Duration::from_secs(30),
            slow_start_warning,
        },
    );
    let started = Instant::now();
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.initialize(json!({ "capabilities": {} }));
    }))
    .expect_err("a broker that never answers must not satisfy initialize");
    let elapsed = started.elapsed();
    let text = panic_text(failure);
    assert!(
        text.contains("still running but never delivered the initialize response"),
        "the ceiling is reported as a liveness timeout: {text}"
    );
    assert!(
        text.contains("nothing observable arrived"),
        "the report says the broker never produced output: {text}"
    );
    assert!(
        text.contains("slow start"),
        "the silence was logged before the ceiling: {text}"
    );
    assert_eq!(
        client.slow_start_warnings.len(),
        1,
        "exactly one slow-start line, not one per poll: {:?}",
        client.slow_start_warnings
    );
    assert!(
        elapsed >= ceiling && elapsed < Duration::from_secs(30),
        "the wait lasts the ceiling and no longer, took {elapsed:?}"
    );
}

/// A broker that **answers the handshake** and then falls silent still fails a
/// post-handshake wait on the silence bound: relaxing the startup detector did
/// not relax the waits that follow it.
///
/// The stub writes one valid `initialize` response and then produces nothing
/// else while staying alive — exactly the state the startup wait now tolerates.
/// The silence bound is injectable, so the wait that follows is pinned in
/// milliseconds instead of by the production 30 s.
///
/// Mutation evidence: making the post-handshake waits liveness-only (passing no
/// silence bound, i.e. letting the startup relaxation spread to every wait)
/// walks into the injectable `ceiling` instead of failing on silence, and this
/// test then reddens on both the diagnosis and `elapsed`.
#[cfg(unix)]
#[test]
fn a_broker_that_answers_then_goes_silent_still_fails_the_handshake_bound() {
    let silence = Duration::from_millis(400);
    let ceiling = Duration::from_secs(5);
    // One framed `initialize` response on stdout, then silence: the process
    // stays alive (and holds the pipe open) but never says another word.
    let script = concat!(
        "body='{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"serverInfo\":{\"name\":\"hapx\"}}}'; ",
        "printf 'Content-Length: %s\\r\\n\\r\\n%s' \"${#body}\" \"$body\"; ",
        "exec /bin/sleep 60",
    );
    let mut client = start_stub_broker(
        "/bin/sh",
        &["-c", script],
        WaitPolicy {
            ceiling,
            silence,
            slow_start_warning: Duration::from_secs(30),
        },
    );
    // Returning at all means the handshake was answered; `initialize` already
    // pinned the response's identity, so what follows is the post-handshake
    // path and not the startup wait in disguise.
    let _merged = client.initialize(json!({ "capabilities": {} }));

    let started = Instant::now();
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.expect_notification("textDocument/publishDiagnostics");
    }))
    .expect_err("a live but silent broker must not satisfy a post-handshake wait");
    let elapsed = started.elapsed();
    let text = panic_text(failure);
    assert!(
        text.contains(&format!("the broker produced no output for {silence:?}")),
        "the silence bound is what ended the post-handshake wait: {text}"
    );
    assert!(
        text.contains("the broker is still running"),
        "the failure distinguishes a silent broker from a dead one: {text}"
    );
    assert!(
        elapsed >= silence && elapsed < ceiling,
        "the wait ends on silence, not on the ceiling, took {elapsed:?}"
    );
}

/// A stub that keeps sending **unrelated** frames and never answers
/// `initialize` still fails at the injected ceiling.
///
/// The startup wait runs its receive loop once per message, so a deadline
/// re-created inside that loop would let the peer renew its own timeout
/// forever. This is the regression for that scope: the same stub stays alive
/// and keeps talking for four seconds, while the wait must already have failed
/// at the injected ceiling — the assertion on `elapsed` is what separates "the
/// ceiling ended the wait" from "the frame stream stopped".
#[cfg(unix)]
#[test]
fn unrelated_startup_frames_cannot_extend_the_ceiling() {
    let ceiling = Duration::from_millis(700);
    let script = r#"
        body='{"jsonrpc":"2.0","method":"window/logMessage","params":{"type":3,"message":"unrelated"}}'
        i=0
        while [ $i -lt 80 ]; do
            printf 'Content-Length: %s\r\n\r\n%s' "${#body}" "$body"
            sleep 0.05
            i=$((i + 1))
        done
        exec /bin/sleep 60
    "#;
    let mut client = start_stub_broker(
        "/bin/sh",
        &["-c", script],
        WaitPolicy {
            ceiling,
            silence: Duration::from_secs(30),
            slow_start_warning: Duration::from_millis(200),
        },
    );
    let started = Instant::now();
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.initialize(json!({ "capabilities": {} }));
    }))
    .expect_err("unrelated frames must not satisfy initialize");
    let elapsed = started.elapsed();
    let text = panic_text(failure);
    assert!(
        text.contains("still running but never delivered the initialize response"),
        "the injected ceiling is what ended the wait: {text}"
    );
    assert!(
        text.contains("window/logMessage"),
        "the failure report lists the unrelated frames it consumed: {text}"
    );
    assert!(
        elapsed >= ceiling && elapsed < Duration::from_secs(2),
        "one initialize window has one absolute deadline, so the wait ends at \
         {ceiling:?} and not when the frame stream stops: {elapsed:?}"
    );
}

/// The absolute ceiling must not fail a startup that is slow but still
/// progressing: a stub that sends unrelated frames for a while and then answers
/// `initialize` before the ceiling passes.
///
/// This is the control for the test above — the fix moves the deadline, it does
/// not shorten the window a legal startup may use.
#[cfg(unix)]
#[test]
fn a_slow_startup_with_unrelated_frames_still_passes_before_the_ceiling() {
    let ceiling = Duration::from_secs(15);
    let script = r#"
        stray='{"jsonrpc":"2.0","method":"window/logMessage","params":{"type":3,"message":"unrelated"}}'
        i=0
        while [ $i -lt 20 ]; do
            printf 'Content-Length: %s\r\n\r\n%s' "${#stray}" "$stray"
            sleep 0.05
            i=$((i + 1))
        done
        body='{"jsonrpc":"2.0","id":1,"result":{"serverInfo":{"name":"hapx"},"capabilities":{}}}'
        printf 'Content-Length: %s\r\n\r\n%s' "${#body}" "$body"
        exec /bin/sleep 60
    "#;
    let mut client = start_stub_broker(
        "/bin/sh",
        &["-c", script],
        WaitPolicy {
            ceiling,
            silence: Duration::from_secs(30),
            slow_start_warning: Duration::from_secs(30),
        },
    );
    let started = Instant::now();
    let merged = client.initialize(json!({ "capabilities": {} }));
    let elapsed = started.elapsed();
    assert_eq!(
        merged["serverInfo"]["name"],
        json!("hapx"),
        "the delayed response is the one that satisfies the wait"
    );
    assert!(
        elapsed < ceiling,
        "the wait ends when the response arrives, not at the ceiling: {elapsed:?}"
    );
    assert!(
        client
            .observed
            .iter()
            .filter(|line| line.contains("window/logMessage"))
            .count()
            >= 20,
        "the unrelated frames really were consumed before the response: {:?}",
        client.observed
    );
}

/// The loop-level anti-livelock guard reads the **injected** ceiling.
///
/// A stub that answers other response ids forever must fail `expect_response`
/// at the injected bound: with the production constant hard-coded there, this
/// path could only be exercised by waiting 300 s.
#[cfg(unix)]
#[test]
fn the_loop_level_ceiling_is_the_injected_policy_bound() {
    let ceiling = Duration::from_millis(600);
    let script = r#"
        i=100
        while [ $i -lt 300 ]; do
            body="{\"jsonrpc\":\"2.0\",\"id\":$i,\"result\":null}"
            printf 'Content-Length: %s\r\n\r\n%s' "${#body}" "$body"
            sleep 0.02
            i=$((i + 1))
        done
        exec /bin/sleep 60
    "#;
    let mut client = start_stub_broker(
        "/bin/sh",
        &["-c", script],
        WaitPolicy {
            ceiling,
            silence: Duration::from_secs(30),
            slow_start_warning: Duration::from_secs(30),
        },
    );
    let started = Instant::now();
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.expect_response(2);
    }))
    .expect_err("a stub that never answers id 2 must not satisfy expect_response");
    let elapsed = started.elapsed();
    let text = panic_text(failure);
    assert!(
        text.contains("never response id 2"),
        "the loop-level guard is what ended the wait: {text}"
    );
    assert!(
        elapsed >= ceiling && elapsed < Duration::from_secs(5),
        "the loop-level bound is the injected {ceiling:?}, not the production \
         constant: {elapsed:?}"
    );
}

// ---------------------------------------------------------------------------
// Debug-build protocol trace
// ---------------------------------------------------------------------------

/// Every trace file below `root`, as `(directory name, file name, parsed
/// lines)`.
#[cfg(debug_assertions)]
fn trace_files(root: &Path) -> Vec<(String, String, Vec<Value>)> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root)
        .unwrap_or_else(|error| panic!("the trace root {} is unreadable: {error}", root.display()))
    {
        let entry = entry.expect("a directory entry");
        let directory = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().expect("a file type").is_dir() {
            continue;
        }
        for file in std::fs::read_dir(entry.path()).expect("a project directory") {
            let file = file.expect("a trace file").path();
            let name = file
                .file_name()
                .expect("a trace file name")
                .to_string_lossy()
                .into_owned();
            let text = std::fs::read_to_string(&file).expect("a trace file is UTF-8");
            assert!(text.ends_with('\n'), "every trace line is complete");
            let lines: Vec<Value> = text
                .lines()
                .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
                .collect();
            files.push((directory.clone(), name, lines));
        }
    }
    files.sort_by(|left, right| {
        (left.0.clone(), left.1.clone()).cmp(&(right.0.clone(), right.1.clone()))
    });
    files
}

/// The default trace root for a hermetic state directory.
#[cfg(debug_assertions)]
fn trace_root(state_dir: &Path) -> PathBuf {
    state_dir.join("logs").join("lsp-trace")
}

/// A real broker session writes its protocol trace below `HAPX_STATE_DIR`, one
/// directory per project, recording both boundaries of a routed call with the
/// rewritten request ids — and stdout still carries nothing but LSP frames.
#[cfg(debug_assertions)]
#[test]
fn the_broker_process_records_its_protocol_below_the_hapx_log_directory() {
    let workspace = TestWorkspace::new("normal", "normal");
    let mut client = start_broker(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.state_dir,
        &[],
    );
    let merged = client.initialize(json!({
        "workspaceFolders": [{ "uri": file_uri(&workspace.parent), "name": "parent" }],
        "capabilities": {},
    }));
    assert!(merged["capabilities"].is_object());
    client.initialized();

    let hover = client.request(
        2,
        "textDocument/hover",
        hover_params(&document_uri(&workspace.app_a)),
    );
    assert_eq!(
        hover.response_result.ok().unwrap()["contents"]["value"],
        json!("mock hover")
    );
    client.shutdown_and_exit(3);

    // The client's end of stdout closed on a frame boundary, not in the middle
    // of one: nothing but framed LSP messages was ever written there. The wait
    // is bounded and explicit, because the reader thread publishes its
    // diagnosis on its own schedule (see `read_error_text_after_eof`); the
    // assertion itself is unchanged.
    assert_eq!(
        client.read_error_text_after_eof(Duration::from_secs(10)),
        "broker stdout reached EOF",
        "stdout must carry only framed LSP messages"
    );

    let files = trace_files(&trace_root(&workspace.state_dir));
    let directories: Vec<&str> = files.iter().map(|(name, _, _)| name.as_str()).collect();
    assert_eq!(
        directories,
        vec![
            "_session-common",
            &*format!(
                "app-a-{}",
                files[1].0.strip_prefix("app-a-").expect("the app-a prefix")
            ),
            &*format!(
                "app-b-{}",
                files[2].0.strip_prefix("app-b-").expect("the app-b prefix")
            ),
        ],
        "one directory per project plus the session-common one: {directories:?}"
    );
    // Every directory of the session carries the same file name, and the
    // file id is the `session` every line of that file names.
    let names: Vec<&str> = files.iter().map(|(_, name, _)| name.as_str()).collect();
    assert_eq!(names.len(), 3, "one file per sink directory: {files:?}");
    assert!(
        names.windows(2).all(|pair| pair[0] == pair[1]),
        "the session-common and project sinks share the file name: {names:?}"
    );
    let parsed = arkts_lsp::trace::managed_file(names[0])
        .unwrap_or_else(|| panic!("a managed session file name: {}", names[0]));
    for (_, _, lines) in &files {
        assert_eq!(
            lines[0]["session"],
            json!(parsed.session.as_str()),
            "the file id is the line id"
        );
    }
    let common = &files[0].2;
    let project = &files[1].2;

    let request = project
        .iter()
        .find(|line| {
            line["event"] == json!("send")
                && line["boundary"] == json!("backend")
                && line["message"]["method"] == json!("textDocument/hover")
        })
        .unwrap_or_else(|| panic!("the backend-bound hover request: {project:#?}"));
    assert_eq!(request["direction"], json!("client_to_server"));
    assert_eq!(request["outcome"], json!("sent"));
    assert_eq!(
        request["project_root"],
        json!(file_uri_path(&workspace.app_a))
    );
    assert_eq!(
        request["correlation"],
        json!({ "client_id": 2, "backend_id": "hapx/req/0" }),
        "the client id and the rewritten backend id are on one line"
    );
    assert!(
        request["backend"]["entry"]
            .as_str()
            .is_some_and(|entry| entry.ends_with("index.js")),
        "the project's backend is named: {}",
        request["backend"]
    );

    assert!(
        common.iter().any(|line| line["event"] == json!("message")
            && line["message"]["method"] == json!("initialize")),
        "the client initialize request is recorded: {common:#?}"
    );
    assert!(
        common.iter().any(|line| line["event"] == json!("send")
            && line["message"]["id"] == json!(1)
            && line["message"]["result"]["serverInfo"]["name"] == json!("hapx")),
        "the merged initialize response is recorded: {common:#?}"
    );
    let closed = common
        .iter()
        .find(|line| line["event"] == json!("stream_closed"))
        .unwrap_or_else(|| panic!("the end of the client stream: {common:#?}"));
    assert_eq!(closed["reason"], json!("eof"));
    let end = common
        .last()
        .filter(|line| line["event"] == json!("session"))
        .unwrap_or_else(|| panic!("the session end marker: {common:#?}"));
    assert_eq!(end["phase"], json!("end"));
    assert_eq!(end["dropped"], json!(0));
}

/// The protocol-log predicate still discriminates: a stdout stream that ended
/// **mid-frame** is not a clean EOF, and the strict assertion the real-broker
/// test makes rejects it.
///
/// This is the counter-example that keeps the fix from degenerating into
/// "wait until something shows up": the wait only changes *when* the diagnosis
/// is read, never what counts as a passing one.
#[cfg(unix)]
#[test]
fn a_malformed_broker_stream_is_not_mistaken_for_a_clean_eof() {
    // A well-formed `Content-Length` header followed by a body that is not
    // JSON: the reader stops on a framing error instead of an EOF.
    let client = start_stub_broker(
        "/bin/sh",
        &[
            "-c",
            "printf 'Content-Length: 8\\r\\n\\r\\nnot json'; exec /bin/sleep 60",
        ],
        WaitPolicy::production(),
    );
    let text = client.read_error_text_after_eof(Duration::from_secs(10));
    assert_ne!(
        text, "broker stdout reached EOF",
        "a malformed frame must not pass the clean-EOF assertion"
    );
    assert!(
        text.contains("framing error"),
        "the diagnosis names the framing failure: {text}"
    );
}

/// "The stream has not ended yet" is a distinct, bounded failure from "the
/// stream ended badly", and neither is reported as a clean EOF.
///
/// A stub that writes one valid frame and then keeps stdout open with the
/// process alive is exactly the state a too-early snapshot used to mistake for
/// a finished stream.
#[cfg(unix)]
#[test]
fn a_stdout_reader_that_has_not_finished_fails_the_bounded_wait() {
    let script = concat!(
        "body='{\"jsonrpc\":\"2.0\",\"method\":\"window/logMessage\",",
        "\"params\":{\"type\":3,\"message\":\"open\"}}'; ",
        "printf 'Content-Length: %s\\r\\n\\r\\n%s' \"${#body}\" \"$body\"; ",
        "exec /bin/sleep 60",
    );
    let mut client = start_stub_broker("/bin/sh", &["-c", script], WaitPolicy::production());
    match client.recv_message(Duration::from_secs(5)) {
        Message::Notification(notification) => {
            assert_eq!(notification.method, "window/logMessage");
        }
        other => panic!("expected the stub's frame, got {other:?}"),
    }

    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        client.read_error_text_after_eof(Duration::from_millis(150));
    }))
    .expect_err("an open stream must not be reported as an ended one");
    let text = panic_text(failure);
    assert!(
        text.contains("did not report the end of the broker's stream"),
        "the failure distinguishes 'not ended yet' from 'ended badly': {text}"
    );
}

/// The canonical path of a project root, which is what a project's trace
/// records as `project_root`.
#[cfg(debug_assertions)]
fn file_uri_path(root: &Path) -> PathBuf {
    root.canonicalize().unwrap_or_else(|_| root.to_path_buf())
}

/// `--no-lsp-trace` writes nothing, and `--lsp-trace-dir` moves the whole
/// trace where the operator asked for it.
#[cfg(debug_assertions)]
#[test]
fn the_broker_process_honours_the_trace_options() {
    let workspace = TestWorkspace::new("normal", "normal");

    let mut disabled = start_broker_with_args(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.state_dir,
        &["--no-lsp-trace"],
        &[],
    );
    let merged = disabled.initialize(json!({ "capabilities": {} }));
    assert!(
        merged["capabilities"].is_object(),
        "the session serves even when the trace is off"
    );
    disabled.initialized();
    disabled.shutdown_and_exit(2);
    assert!(
        !trace_root(&workspace.state_dir).exists(),
        "--no-lsp-trace must not create the trace directory"
    );

    let override_dir = workspace.parent.join("elsewhere").join("trace");
    let mut moved = start_broker_with_args(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.state_dir,
        &[
            "--lsp-trace-dir",
            override_dir.to_str().expect("UTF-8 path"),
        ],
        &[],
    );
    let merged = moved.initialize(json!({ "capabilities": {} }));
    assert!(merged["capabilities"].is_object());
    moved.initialized();
    moved.shutdown_and_exit(2);
    assert!(
        !trace_root(&workspace.state_dir).exists(),
        "an explicit directory replaces the default, it does not add to it"
    );
    let files = trace_files(&override_dir);
    assert!(
        files.iter().any(|(name, _, _)| name == "_session-common"),
        "the trace landed in the requested directory: {files:?}"
    );
}

/// A trace that cannot be written disables itself with one stderr line and the
/// session keeps serving: recording is never on the protocol's critical path.
#[cfg(debug_assertions)]
#[test]
fn an_unwritable_trace_is_reported_once_and_the_session_keeps_serving() {
    let workspace = TestWorkspace::new("normal", "normal");
    // A regular file where the state directory should be: creating
    // `<state>/logs/lsp-trace` cannot succeed.
    let blocked_state = workspace.parent.join("blocked-state");
    std::fs::write(&blocked_state, "not a directory").unwrap();

    let mut client = start_broker(&workspace.parent, &workspace.data_dir, &blocked_state, &[]);
    let merged = client.initialize(json!({ "capabilities": {} }));
    assert!(
        merged["capabilities"].is_object(),
        "the broker serves even when its trace cannot be written"
    );
    client.initialized();
    client.expect_stderr_regex("lsp-trace: disabled after an I/O error");
    client.shutdown_and_exit(2);

    let stderr = client.stderr_log.join("\n");
    assert_eq!(
        stderr.matches("lsp-trace: disabled").count(),
        1,
        "the failure is reported exactly once:\n{stderr}"
    );
}

/// A corrupt sibling manifest is a **partial** broker scan, not a failed
/// session: the readable projects still initialize, and both stderr and the
/// client's LSP log say which candidate was not usable.
/// This asserts the actual process output, not only that no error was returned.
#[test]
fn a_corrupt_sibling_is_reported_as_partial_coverage() {
    let workspace = TestWorkspace::new("normal", "normal");
    let broken = workspace.parent.join("broken");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("build-profile.json5"), "{ not json5").unwrap();

    let mut client = start_broker(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.state_dir,
        &[],
    );
    let merged = client.initialize(json!({
        "processId": null,
        "rootUri": file_uri(&workspace.parent),
        "workspaceFolders": [{ "uri": file_uri(&workspace.parent), "name": "ws" }],
        "capabilities": {},
    }));
    assert!(
        merged["capabilities"]["hoverProvider"].as_bool() == Some(true),
        "the readable projects still serve: {merged}"
    );
    assert!(
        merged["capabilities"]["workspaceSymbolProvider"].as_bool() == Some(true),
        "the fixture advertises the workspace-wide answer this test is about: {merged}"
    );

    // The broker's stderr line is not a protocol message: a client that never
    // reads the server's stderr still sees `workspaceSymbolProvider` and gets
    // an answer over the readable projects only, with nothing saying the
    // enumeration was bounded. Partial coverage must reach the client through
    // LSP as well.
    let notice = client.expect_notification("window/logMessage");
    assert_eq!(
        notice.params["type"],
        json!(2),
        "the bounded-coverage notice is a warning: {}",
        notice.params
    );
    let message = notice.params["message"]
        .as_str()
        .expect("logMessage carries a message");
    println!("CLIENT partial-coverage notice: {message}");
    let normalized = message.replace('\\', "/");
    let broken_manifest =
        arkts_lsp::text::normalize_path_spelling(broken.join("build-profile.json5"));
    let broken_manifest = broken_manifest.to_string_lossy().replace('\\', "/");
    assert!(
        message.contains("coverage is partial"),
        "the client is told the coverage is partial: {message}"
    );
    assert!(
        normalized.contains(&broken_manifest),
        "the notice names the unusable candidate: {message}"
    );
    assert!(
        message.contains("workspace/symbol"),
        "the notice names the bounded workspace-wide answers: {message}"
    );

    client.initialized();

    client.expect_stderr_regex("coverage=partial");
    let broken_manifest_pattern = regex::escape(&broken_manifest).replace('/', r"[/\\]");
    client.expect_stderr_regex(&format!("{}.*invalid JSON5", broken_manifest_pattern));

    client.shutdown_and_exit(2);
}

/// Too many automatic projects is a startup error whose recovery the broker
/// can actually honour: `--project-path` or a narrower workspace. The broker
/// reads no exploration values, so suggesting `--max-projects` would be a
/// dead end, including when the flag is passed.
#[test]
fn too_many_projects_is_an_actionable_broker_error() {
    let workspace = TestWorkspace::new("normal", "normal");
    for index in 0..15 {
        project_fixture(&workspace.parent, &format!("extra-{index:02}"), "normal");
    }
    // `app-a` + `app-b` + 15 = 17 automatic projects, one past the budget.
    let folder = file_uri(&workspace.parent);

    for extra_args in [&[][..], &["--max-projects", "100"][..]] {
        let mut client = start_broker_with_args(
            &workspace.parent,
            &workspace.data_dir,
            &workspace.state_dir,
            extra_args,
            &[],
        );
        let error = client.expect_response_error(
            1,
            "initialize",
            json!({
                "processId": null,
                "rootUri": folder,
                "workspaceFolders": [{ "uri": folder, "name": "ws" }],
                "capabilities": {},
            }),
        );
        assert_eq!(error.code, ErrorCode::InternalError as i32, "{error:?}");
        assert!(
            error.message.contains("--project-path"),
            "the recovery names a path the broker reads: {error:?}"
        );
        assert!(
            error.message.contains("does not read --max-projects"),
            "the diagnosis says why raising the flag cannot help: {error:?}"
        );
        assert!(
            !error.message.contains("raise --max-projects"),
            "the broker must not recommend a flag it ignores: {error:?}"
        );
    }
}

/// A project just past the broker's fixed depth is **not found**, not an error
/// and not a truncated search: reaching the depth boundary completes the scan
/// within its configured scope. The broker therefore
/// initializes with empty capabilities and no failure.
#[test]
fn a_project_beyond_the_broker_depth_is_not_found_and_not_truncated() {
    let workspace = TestWorkspace::new("normal", "normal");
    let root = workspace.parent.join("deep-workspace");
    // Default depth is 8; nine directories down is outside it.
    let deep_parent = root.join("a/b/c/d/e/f/g/h");
    let deep = project_fixture(&deep_parent, "deep-app", "normal");
    assert!(deep.join("build-profile.json5").is_file());

    let mut client = start_broker(&root, &workspace.data_dir, &workspace.state_dir, &[]);
    let merged = client.initialize(json!({
        "processId": null,
        "rootUri": file_uri(&root),
        "workspaceFolders": [{ "uri": file_uri(&root), "name": "ws" }],
        "capabilities": {},
    }));
    assert!(
        merged["capabilities"]["hoverProvider"].as_bool() != Some(true),
        "no backend serves a project that was not found: {merged}"
    );

    let stderr = client.stderr_log.join("\n");
    assert!(
        !stderr.contains("coverage=truncated") && !stderr.contains("was truncated"),
        "a depth boundary is not a truncation: {stderr}"
    );

    client.initialized();
    client.shutdown_and_exit(2);
}
