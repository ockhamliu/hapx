// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The black-box LSP session: a child process, framed JSON-RPC, one in-flight
//! request.
//!
//! # Black-box boundary
//!
//! The driver starts an independent process through [`ServerCommand`], writes
//! standard LSP frames to its stdin and reads them from its stdout. It never
//! links the server, never reads its memory and never calls an analysis
//! function. The only things it knows are the public command line, the
//! standard protocol and the process's exit status.
//!
//! # Threads and framing
//!
//! Each session has one reader thread and one writer thread around a pair of
//! channels. The reader parses `Content-Length` frames (bounded header and body
//! sizes) and timestamps the JSON parse; the writer serializes frames and
//! records the first write failure. Requests are synchronous: one request is in
//! flight and the driver waits for its terminal response, a bounded timeout, or
//! process death before sending the next.
//!
//! # Notifications and server requests
//!
//! Notifications are counted while the driver waits for its own response.
//! Server-to-client requests are answered according to a fixed policy:
//! `workspace/configuration` gets a null per item, registration and progress
//! creation and diagnostic refresh get `null`, `workspace/applyEdit` is refused
//! (this tool never edits the user's project), workspace folders returns the
//! frozen root, and everything else gets `MethodNotFound`. Ignoring these would
//! let a server wait forever for a reply.
//!
//! # Time, cancellation and restarts
//!
//! A request that exceeds the timeout is cancelled with `$/cancelRequest` and
//! then given a bounded grace period to answer. A server that answers with
//! `RequestCancelled` yields `cancelled`; one that ignored the cancel but
//! answered yields its result; one that never answers is killed, the case is
//! `timeout`, and the caller starts a fresh session. A process that dies is
//! reported as `crashed` with its exit code. Late responses are collected and
//! attributed to no case.

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, RecvTimeoutError, Sender, channel},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use serde_json::{Value, json};

use crate::{
    coords::{ProtocolEncoding, ProtocolEncodingChoice},
    jsonl::{Phases, WireError},
};

/// The largest header block the reader accepts.
const MAX_HEADER_BYTES: usize = 16 * 1024;
/// The hard frame cap; a body above it kills the session instead of allocating
/// without bound. The per-run response budget is a separate, reportable limit.
const HARD_FRAME_BYTES: usize = 256 * 1024 * 1024;
/// How long a cancelled request is given to produce its terminal response.
const CANCEL_GRACE: Duration = Duration::from_millis(750);
/// How long a dead server is given to report its exit status.
const EXIT_POLL: Duration = Duration::from_millis(500);
/// How long a graceful `exit` may take before cleanup kills the child.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);
/// The exact command line used to start the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: PathBuf,
}

impl ServerCommand {
    /// The command line as recorded in the report.
    pub fn line(&self) -> Vec<String> {
        let mut line = vec![self.program.display().to_string()];
        line.extend(self.args.iter().cloned());
        line
    }
}

/// Driver limits.
#[derive(Debug, Clone)]
pub struct DriverOptions {
    /// Bound for one ordinary request.
    pub timeout: Duration,
    /// Bound for `initialize`; cold servers load projects and SDKs.
    pub initialize_timeout: Duration,
    /// How many times the caller may restart a session.
    pub max_restarts: u32,
    pub project_root: PathBuf,
    pub client_capabilities: Value,
    pub offered_encodings: Vec<ProtocolEncoding>,
}

impl DriverOptions {
    pub fn new(project_root: PathBuf, timeout: Duration, max_restarts: u32) -> Self {
        Self {
            timeout,
            initialize_timeout: Duration::from_secs(60),
            max_restarts,
            project_root,
            client_capabilities: client_capabilities(),
            offered_encodings: ProtocolEncoding::ALL.to_vec(),
        }
    }
}

/// A session lifecycle event, in run-relative milliseconds.
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub session: u32,
    pub kind: String,
    pub at_ms: f64,
    pub duration_ms: Option<f64>,
    pub pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub reason: Option<String>,
}

/// The handshake result of one session.
#[derive(Debug, Clone)]
pub struct InitializeInfo {
    pub session: u32,
    pub pid: u32,
    pub duration_ms: f64,
    pub encoding: ProtocolEncodingChoice,
    pub capabilities: Value,
    pub server_info: Value,
}

impl InitializeInfo {
    /// A concise identity line for diagnostics and reports.
    pub fn server_name(&self) -> String {
        let name = self
            .server_info
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let version = self
            .server_info
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        format!("{name} {version}")
    }
}

/// Counts of asynchronous traffic the driver absorbed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Traffic {
    pub notifications: BTreeMap<String, u64>,
    pub server_requests: BTreeMap<String, u64>,
    pub late_responses: u64,
}

/// The terminal outcome of one request.
#[derive(Debug, Clone)]
pub enum CallKind {
    /// A result value, including the legitimate `null` and `[]` answers.
    Result {
        result: Value,
        /// The driver sent `$/cancelRequest` and the server still answered.
        cancel_requested: bool,
    },
    /// A JSON-RPC error response.
    Error {
        error: WireError,
        cancel_requested: bool,
    },
    /// The server answered `RequestCancelled` after the cancel request.
    Cancelled { error: Option<WireError> },
    /// No terminal response within the timeout (and cancel grace).
    Timeout { reason: String },
    /// The process exited or its stream closed.
    Crashed {
        reason: String,
        exit_code: Option<i32>,
    },
    /// The request could not be written at all.
    NotSent { reason: String },
}

impl CallKind {
    /// The JSON-RPC error this outcome carries, if any.
    pub fn error(&self) -> Option<&WireError> {
        match self {
            CallKind::Error { error, .. } | CallKind::Cancelled { error: Some(error) } => {
                Some(error)
            }
            _ => None,
        }
    }
}

/// One request and everything observed while it was in flight.
#[derive(Debug, Clone)]
pub struct CallOutcome {
    pub session: u32,
    pub request_id: Value,
    pub kind: CallKind,
    pub duration_ms: f64,
    pub phases: Phases,
    pub response_bytes: u64,
    /// IDs of responses that arrived for other (usually cancelled) requests.
    pub late: Vec<Value>,
}

/// The framed reader's message to the driver.
enum Incoming {
    Response {
        id: Value,
        payload: Value,
        bytes: u64,
        parse_ms: f64,
    },
    Notification {
        method: String,
    },
    ServerRequest {
        id: Value,
        method: String,
        params: Value,
    },
    Closed {
        reason: String,
    },
}

struct Session {
    child: Child,
    writer: Option<Sender<Value>>,
    incoming: Receiver<Incoming>,
    reader: Option<JoinHandle<()>>,
    writer_thread: Option<JoinHandle<()>>,
    writer_error: Arc<Mutex<Option<String>>>,
    pid: u32,
    spawned: Instant,
    initialized: bool,
    /// Notifications seen while waiting for responses, so a caller may wait
    /// for one that already arrived after `initialized`.
    pending_notifications: Vec<String>,
    encoding: Option<ProtocolEncodingChoice>,
    capabilities: Value,
    server_info: Value,
}

impl Session {
    fn send(&self, message: Value) -> std::result::Result<(), String> {
        let Some(writer) = &self.writer else {
            return Err("the session writer is gone".to_owned());
        };
        writer
            .send(message)
            .map_err(|_| "the session writer thread stopped".to_owned())?;
        if let Some(error) = self.writer_error.lock().expect("writer error slot").clone() {
            return Err(format!("writing to the server failed: {error}"));
        }
        Ok(())
    }
}

/// The live driver and its current session.
pub struct Driver {
    command: ServerCommand,
    options: DriverOptions,
    started: Instant,
    session: Option<Session>,
    session_index: u32,
    restarts: u32,
    next_id: i64,
    events: Vec<Event>,
    traffic: Traffic,
    first_usable_ms: Option<f64>,
}

impl Driver {
    /// Start the first session and perform the `initialize` handshake.
    pub fn open(
        command: ServerCommand,
        options: DriverOptions,
    ) -> Result<(Driver, InitializeInfo)> {
        let mut driver = Driver {
            command,
            options,
            started: Instant::now(),
            session: None,
            session_index: 1,
            restarts: 0,
            next_id: 1,
            events: Vec::new(),
            traffic: Traffic::default(),
            first_usable_ms: None,
        };
        let info = driver.start_session()?;
        Ok((driver, info))
    }

    /// Start a fresh session after a crash or timeout.
    ///
    /// The caller must compare the new encoding and capabilities with the ones
    /// the plan was frozen against; a changed encoding invalidates every
    /// planned position and is a fatal run error.
    pub fn restart(&mut self) -> Result<InitializeInfo> {
        if self.restarts >= self.options.max_restarts {
            bail!(
                "the server was restarted {} time(s), reaching --max-restarts",
                self.restarts
            );
        }
        self.restarts += 1;
        let previous = self.session_index;
        self.session_index += 1;
        self.events.push(Event {
            session: previous,
            kind: "restart".to_owned(),
            at_ms: self.elapsed_ms(),
            duration_ms: None,
            pid: None,
            exit_code: None,
            reason: Some("previous session ended without a terminal response".to_owned()),
        });
        self.drop_session();
        self.start_session()
    }

    /// Send one request and wait for its terminal outcome.
    ///
    /// A dead session yields [`CallKind::NotSent`]: the caller restarts and
    /// records the case as not run rather than inventing an answer.
    pub fn request(&mut self, method: &str, params: Value) -> CallOutcome {
        let session_index = self.session_index;
        let id = Value::from(self.next_id);
        self.next_id += 1;
        let started = Instant::now();
        if !self
            .session
            .as_ref()
            .is_some_and(|session| session.initialized)
        {
            return CallOutcome {
                session: session_index,
                request_id: id,
                kind: CallKind::NotSent {
                    reason: "no live initialized session".to_owned(),
                },
                duration_ms: 0.0,
                phases: Phases::default(),
                response_bytes: 0,
                late: Vec::new(),
            };
        }
        let write_started = Instant::now();
        let sent = self.session.as_ref().expect("checked above").send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        let write_ms = elapsed_ms(write_started);
        if let Err(reason) = sent {
            self.mark_dead(&reason);
            return CallOutcome {
                session: session_index,
                request_id: id,
                kind: CallKind::NotSent { reason },
                duration_ms: elapsed_ms(started),
                phases: Phases {
                    write_ms,
                    wait_ms: 0.0,
                    parse_ms: 0.0,
                },
                response_bytes: 0,
                late: Vec::new(),
            };
        }
        let deadline = Instant::now() + self.options.timeout;
        let (mut late, wait) = self.wait_for(session_index, &id, deadline);
        match wait {
            Wait::Response(response) => {
                let duration_ms = elapsed_ms(started);
                let bytes = response.bytes;
                let parse_ms = response.parse_ms;
                let kind = classify(response, false);
                CallOutcome {
                    session: session_index,
                    request_id: id,
                    kind,
                    duration_ms,
                    phases: Phases {
                        write_ms,
                        wait_ms: duration_ms,
                        parse_ms,
                    },
                    response_bytes: bytes,
                    late,
                }
            }
            Wait::Closed { reason, exit_code } => {
                let duration_ms = elapsed_ms(started);
                self.mark_dead(&reason);
                CallOutcome {
                    session: session_index,
                    request_id: id,
                    kind: CallKind::Crashed { reason, exit_code },
                    duration_ms,
                    phases: Phases {
                        write_ms,
                        wait_ms: duration_ms,
                        parse_ms: 0.0,
                    },
                    response_bytes: 0,
                    late,
                }
            }
            Wait::TimedOut => {
                if let Some(session) = self.session.as_ref() {
                    let _ = session.send(json!({
                        "jsonrpc": "2.0",
                        "method": "$/cancelRequest",
                        "params": { "id": id },
                    }));
                }
                let grace_deadline = Instant::now() + CANCEL_GRACE;
                let (more_late, second) = self.wait_for(session_index, &id, grace_deadline);
                late.extend(more_late);
                let duration_ms = elapsed_ms(started);
                match second {
                    Wait::Response(response) => {
                        let bytes = response.bytes;
                        let parse_ms = response.parse_ms;
                        let cancel_error = response
                            .payload
                            .get("error")
                            .and_then(|error| error.get("code"))
                            .and_then(Value::as_i64)
                            == Some(-32800);
                        let kind = if cancel_error {
                            CallKind::Cancelled {
                                error: Some(wire_error(&response.payload)),
                            }
                        } else {
                            classify(response, true)
                        };
                        CallOutcome {
                            session: session_index,
                            request_id: id,
                            kind,
                            duration_ms,
                            phases: Phases {
                                write_ms,
                                wait_ms: duration_ms,
                                parse_ms,
                            },
                            response_bytes: bytes,
                            late,
                        }
                    }
                    Wait::Closed { reason, exit_code } => {
                        self.mark_dead(&reason);
                        CallOutcome {
                            session: session_index,
                            request_id: id,
                            kind: CallKind::Crashed { reason, exit_code },
                            duration_ms,
                            phases: Phases {
                                write_ms,
                                wait_ms: duration_ms,
                                parse_ms: 0.0,
                            },
                            response_bytes: 0,
                            late,
                        }
                    }
                    Wait::TimedOut => {
                        self.events.push(Event {
                            session: session_index,
                            kind: "timeout".to_owned(),
                            at_ms: self.elapsed_ms(),
                            duration_ms: Some(duration_ms),
                            pid: self.session.as_ref().map(|session| session.pid),
                            exit_code: None,
                            reason: Some(format!(
                                "no response within {:?}, and none after cancellation",
                                self.options.timeout
                            )),
                        });
                        self.drop_session();
                        CallOutcome {
                            session: session_index,
                            request_id: id,
                            kind: CallKind::Timeout {
                                reason: format!(
                                    "no response within {:?}; the session was killed",
                                    self.options.timeout
                                ),
                            },
                            duration_ms,
                            phases: Phases {
                                write_ms,
                                wait_ms: duration_ms,
                                parse_ms: 0.0,
                            },
                            response_bytes: 0,
                            late,
                        }
                    }
                }
            }
        }
    }

    /// Send a notification without waiting for a response.
    ///
    /// The writer channel is FIFO, so a `didOpen` sent before a request is on
    /// the wire before it.
    pub fn notify(&mut self, method: &str, params: Value) -> std::result::Result<(), String> {
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| "no live session".to_owned())?;
        session.send(json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
    }

    /// Whether an initialized session is currently alive.
    pub fn is_alive(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|session| session.initialized)
    }

    /// Wait for a server notification with `method`, returning how long it
    /// took from this call (0.0 when it had already arrived).
    ///
    /// This is how the official `standardIndex.js` readiness signal is
    /// observed: `aceProject/onModuleInitFinish` is a vendor notification, not
    /// standard LSP, so it is only used for the official server and never
    /// replaces the measured server's `ready: unavailable`.
    pub fn wait_for_notification(
        &mut self,
        method: &str,
        timeout: Duration,
    ) -> std::result::Result<f64, String> {
        let started = Instant::now();
        if let Some(session) = self.session.as_mut()
            && let Some(index) = session
                .pending_notifications
                .iter()
                .position(|pending| pending == method)
        {
            session.pending_notifications.remove(index);
            return Ok(0.0);
        }
        let deadline = started + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(format!(
                    "the server did not send {method} within {timeout:?}"
                ));
            }
            let polled = match self.session.as_mut() {
                None => Poll::Disconnected,
                Some(session) => match session.incoming.recv_timeout(remaining) {
                    Ok(incoming) => Poll::Incoming(incoming),
                    Err(RecvTimeoutError::Timeout) => Poll::Timeout,
                    Err(RecvTimeoutError::Disconnected) => Poll::Disconnected,
                },
            };
            match polled {
                Poll::Timeout => {
                    return Err(format!(
                        "the server did not send {method} within {timeout:?}"
                    ));
                }
                Poll::Disconnected => {
                    return Err("the server closed stdout before its readiness signal".to_owned());
                }
                Poll::Incoming(Incoming::Response { id, .. }) => {
                    self.traffic.late_responses += 1;
                    self.events.push(Event {
                        session: self.session_index,
                        kind: "late_response".to_owned(),
                        at_ms: self.elapsed_ms(),
                        duration_ms: None,
                        pid: self.session.as_ref().map(|session| session.pid),
                        exit_code: None,
                        reason: Some(format!("response for request id {id} before readiness")),
                    });
                }
                Poll::Incoming(Incoming::Notification { method: received }) => {
                    *self
                        .traffic
                        .notifications
                        .entry(received.clone())
                        .or_default() += 1;
                    if received == method {
                        return Ok(started.elapsed().as_secs_f64() * 1000.0);
                    }
                    if let Some(session) = self.session.as_mut()
                        && session.pending_notifications.len() < 64
                    {
                        session.pending_notifications.push(received);
                    }
                }
                Poll::Incoming(Incoming::ServerRequest { id, method, params }) => {
                    *self
                        .traffic
                        .server_requests
                        .entry(method.clone())
                        .or_default() += 1;
                    let root = self.options.project_root.clone();
                    let reply = server_request_reply(&method, &params, &root);
                    if let Some(session) = self.session.as_ref() {
                        let _ = session.send(reply_with_id(id, reply));
                    }
                }
                Poll::Incoming(Incoming::Closed { reason }) => {
                    return Err(format!(
                        "the server closed stdout before its readiness signal: {reason}"
                    ));
                }
            }
        }
    }

    /// Record the first successful result of the run, once.    /// Record the first successful result of the run, once.
    pub fn note_first_usable(&mut self) -> Option<f64> {
        if self.first_usable_ms.is_some() {
            return None;
        }
        let since = self
            .session
            .as_ref()
            .map(|session| elapsed_ms(session.spawned))
            .unwrap_or(0.0);
        self.first_usable_ms = Some(since);
        self.events.push(Event {
            session: self.session_index,
            kind: "first_usable".to_owned(),
            at_ms: self.elapsed_ms(),
            duration_ms: Some(since),
            pid: self.session.as_ref().map(|session| session.pid),
            exit_code: None,
            reason: None,
        });
        Some(since)
    }

    pub fn first_usable_ms(&self) -> Option<f64> {
        self.first_usable_ms
    }

    /// Stop gracefully: `shutdown`, `exit`, bounded wait, then kill.
    pub fn shutdown(&mut self) {
        let session_index = self.session_index;
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.initialized)
        {
            let id = Value::from(self.next_id);
            self.next_id += 1;
            if let Some(session) = self.session.as_ref() {
                let _ = session.send(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "method": "shutdown",
                    "params": null,
                }));
            }
            let deadline = Instant::now() + self.options.timeout;
            let _ = self.wait_for(session_index, &id, deadline);
            if let Some(session) = self.session.as_ref() {
                let _ = session.send(json!({
                    "jsonrpc": "2.0",
                    "method": "exit",
                    "params": null,
                }));
            }
            // Give a cooperative server a bounded window to exit before the
            // cleanup below kills it, so `exit` events can carry a real status.
            let deadline = Instant::now() + SHUTDOWN_WAIT;
            while let Some(session) = self.session.as_mut() {
                match session.child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => {}
                }
                if Instant::now() >= deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
        self.events.push(Event {
            session: session_index,
            kind: "shutdown".to_owned(),
            at_ms: self.elapsed_ms(),
            duration_ms: None,
            pid: self.session.as_ref().map(|session| session.pid),
            exit_code: None,
            reason: None,
        });
        self.drop_session();
    }

    pub fn events(&mut self) -> Vec<Event> {
        std::mem::take(&mut self.events)
    }

    pub fn traffic(&self) -> &Traffic {
        &self.traffic
    }

    pub fn session_index(&self) -> u32 {
        self.session_index
    }

    pub fn restarts(&self) -> u32 {
        self.restarts
    }

    pub fn initialize_info(&self) -> Option<InitializeInfo> {
        self.session.as_ref().and_then(|session| {
            session.encoding.clone().map(|encoding| InitializeInfo {
                session: self.session_index,
                pid: session.pid,
                duration_ms: 0.0,
                encoding,
                capabilities: session.capabilities.clone(),
                server_info: session.server_info.clone(),
            })
        })
    }

    fn start_session(&mut self) -> Result<InitializeInfo> {
        let command_line = self.command.line();
        let mut command = Command::new(&self.command.program);
        command
            .args(&self.command.args)
            .current_dir(&self.command.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn().with_context(|| {
            format!(
                "failed to start the measured server: {}",
                command_line.join(" ")
            )
        })?;
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .context("the server stdin was not piped")?;
        let stdout = child
            .stdout
            .take()
            .context("the server stdout was not piped")?;
        let (writer, writer_rx) = channel::<Value>();
        let writer_error = Arc::new(Mutex::new(None));
        let writer_thread = spawn_writer(stdin, writer_rx, Arc::clone(&writer_error));
        let (incoming_tx, incoming) = channel::<Incoming>();
        let reader = spawn_reader(stdout, incoming_tx);
        let spawned = Instant::now();
        self.events.push(Event {
            session: self.session_index,
            kind: "spawn".to_owned(),
            at_ms: self.elapsed_ms(),
            duration_ms: Some(0.0),
            pid: Some(pid),
            exit_code: None,
            reason: None,
        });
        self.session = Some(Session {
            child,
            writer: Some(writer),
            incoming,
            reader: Some(reader),
            writer_thread: Some(writer_thread),
            writer_error,
            pid,
            spawned,
            initialized: false,
            pending_notifications: Vec::new(),
            encoding: None,
            capabilities: Value::Null,
            server_info: Value::Null,
        });
        self.initialize()
    }

    fn initialize(&mut self) -> Result<InitializeInfo> {
        let id = Value::from(self.next_id);
        self.next_id += 1;
        let root_uri = crate::plan::file_uri(&self.options.project_root)?;
        let name = self
            .options
            .project_root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("workspace")
            .to_owned();
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": { "name": "hapx-debug", "version": env!("CARGO_PKG_VERSION") },
            "rootPath": self.options.project_root.display().to_string(),
            "rootUri": root_uri,
            "workspaceFolders": [{ "uri": root_uri, "name": name }],
            "capabilities": self.options.client_capabilities,
            "trace": "off",
        });
        let session_index = self.session_index;
        let started = Instant::now();
        {
            let session = self.session.as_ref().expect("session exists after spawn");
            if let Err(reason) = session.send(json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": "initialize",
                "params": params,
            })) {
                self.mark_dead(&reason);
                bail!("the measured server accepted no initialize frame: {reason}");
            }
        }
        let deadline = Instant::now() + self.options.initialize_timeout;
        let (late, wait) = self.wait_for(session_index, &id, deadline);
        self.traffic.late_responses += late.len() as u64;
        let response = match wait {
            Wait::Response(response) => response,
            Wait::TimedOut => {
                self.mark_dead("initialize timed out");
                bail!(
                    "the measured server did not answer initialize within {:?}",
                    self.options.initialize_timeout
                );
            }
            Wait::Closed { reason, exit_code } => {
                self.mark_dead(&reason);
                bail!("the measured server exited during initialize ({exit_code:?}): {reason}");
            }
        };
        let Some(result) = response.payload.get("result") else {
            let error = wire_error(&response.payload);
            self.mark_dead("initialize was refused");
            bail!("the measured server refused initialize: {}", error.message);
        };
        let capabilities = result.get("capabilities").cloned().unwrap_or(Value::Null);
        let server_info = result.get("serverInfo").cloned().unwrap_or(Value::Null);
        let encoding = ProtocolEncodingChoice::negotiated(
            &self.options.offered_encodings,
            capabilities.get("positionEncoding").and_then(Value::as_str),
        );
        let duration_ms = elapsed_ms(started);
        let (pid, initialized_frame) = {
            let session = self.session.as_mut().expect("session exists");
            session.initialized = true;
            session.encoding = Some(encoding.clone());
            session.capabilities = capabilities.clone();
            session.server_info = server_info.clone();
            let frame = json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} });
            (session.pid, frame)
        };
        if let Some(session) = self.session.as_ref()
            && let Err(reason) = session.send(initialized_frame)
        {
            self.mark_dead(&reason);
            bail!("the measured server accepted no initialized notification: {reason}");
        }
        self.events.extend([
            Event {
                session: session_index,
                kind: "initialize".to_owned(),
                at_ms: self.elapsed_ms(),
                duration_ms: Some(duration_ms),
                pid: Some(pid),
                exit_code: None,
                reason: None,
            },
            Event {
                session: session_index,
                kind: "ready".to_owned(),
                at_ms: self.elapsed_ms(),
                duration_ms: None,
                pid: Some(pid),
                exit_code: None,
                reason: Some(
                    "unavailable: standard LSP defines no readiness signal; no sleep was used"
                        .to_owned(),
                ),
            },
        ]);
        Ok(InitializeInfo {
            session: session_index,
            pid,
            duration_ms,
            encoding,
            capabilities,
            server_info,
        })
    }

    /// Wait for the response to `id`, absorbing notifications and server
    /// requests. Late responses are returned to the caller, not dropped.
    fn wait_for(
        &mut self,
        session_index: u32,
        id: &Value,
        deadline: Instant,
    ) -> (Vec<Value>, Wait) {
        let mut late = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return (late, Wait::TimedOut);
            }
            let polled = match self.session.as_mut() {
                None => Poll::Disconnected,
                Some(session) => match session.incoming.recv_timeout(remaining) {
                    Ok(incoming) => Poll::Incoming(incoming),
                    Err(RecvTimeoutError::Timeout) => Poll::Timeout,
                    Err(RecvTimeoutError::Disconnected) => Poll::Disconnected,
                },
            };
            match polled {
                Poll::Timeout => return (late, Wait::TimedOut),
                Poll::Disconnected => {
                    let exit_code = self.poll_exit();
                    return (
                        late,
                        Wait::Closed {
                            reason: "the reader thread ended without a terminal response"
                                .to_owned(),
                            exit_code,
                        },
                    );
                }
                Poll::Incoming(Incoming::Response {
                    id: response_id,
                    payload,
                    bytes,
                    parse_ms,
                }) => {
                    if response_id == *id {
                        return (
                            late,
                            Wait::Response(Response {
                                payload,
                                bytes,
                                parse_ms,
                            }),
                        );
                    }
                    self.traffic.late_responses += 1;
                    late.push(response_id.clone());
                    self.events.push(Event {
                        session: session_index,
                        kind: "late_response".to_owned(),
                        at_ms: self.elapsed_ms(),
                        duration_ms: None,
                        pid: self.session.as_ref().map(|session| session.pid),
                        exit_code: None,
                        reason: Some(format!("response for request id {response_id}")),
                    });
                }
                Poll::Incoming(Incoming::Notification { method }) => {
                    *self
                        .traffic
                        .notifications
                        .entry(method.clone())
                        .or_default() += 1;
                    if self
                        .session
                        .as_ref()
                        .is_some_and(|session| session.pending_notifications.len() < 64)
                        && let Some(session) = self.session.as_mut()
                    {
                        session.pending_notifications.push(method);
                    }
                }
                Poll::Incoming(Incoming::ServerRequest { id, method, params }) => {
                    *self
                        .traffic
                        .server_requests
                        .entry(method.clone())
                        .or_default() += 1;
                    let root = self.options.project_root.clone();
                    let reply = server_request_reply(&method, &params, &root);
                    if let Some(session) = self.session.as_ref()
                        && let Err(reason) = session.send(reply_with_id(id, reply))
                    {
                        self.events.push(Event {
                            session: session_index,
                            kind: "server_request_error".to_owned(),
                            at_ms: self.elapsed_ms(),
                            duration_ms: None,
                            pid: self.session.as_ref().map(|session| session.pid),
                            exit_code: None,
                            reason: Some(format!("{method}: {reason}")),
                        });
                    }
                }
                Poll::Incoming(Incoming::Closed { reason }) => {
                    let exit_code = self.poll_exit();
                    return (late, Wait::Closed { reason, exit_code });
                }
            }
        }
    }

    /// Poll for the child's exit status for a short bounded window.
    fn poll_exit(&mut self) -> Option<i32> {
        let deadline = Instant::now() + EXIT_POLL;
        loop {
            let session = self.session.as_mut()?;
            match session.child.try_wait() {
                Ok(Some(status)) => return status.code(),
                Ok(None) => {}
                Err(_) => return None,
            }
            if Instant::now() >= deadline {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn mark_dead(&mut self, reason: &str) {
        if self.session.is_some() {
            self.events.push(Event {
                session: self.session_index,
                kind: "crash".to_owned(),
                at_ms: self.elapsed_ms(),
                duration_ms: None,
                pid: self.session.as_ref().map(|session| session.pid),
                exit_code: None,
                reason: Some(reason.to_owned()),
            });
        }
        self.drop_session();
    }

    fn drop_session(&mut self) {
        if let Some(mut session) = self.session.take() {
            session.writer.take();
            let _ = session.child.kill();
            let status = session.child.wait().ok();
            if let Some(reader) = session.reader.take() {
                let _ = reader.join();
            }
            if let Some(writer) = session.writer_thread.take() {
                let _ = writer.join();
            }
            self.events.push(Event {
                session: self.session_index,
                kind: "exit".to_owned(),
                at_ms: self.elapsed_ms(),
                duration_ms: None,
                pid: Some(session.pid),
                exit_code: status.and_then(|status| status.code()),
                reason: None,
            });
        }
    }

    fn elapsed_ms(&self) -> f64 {
        elapsed_ms(self.started)
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.drop_session();
    }
}

struct Response {
    payload: Value,
    bytes: u64,
    parse_ms: f64,
}

enum Wait {
    Response(Response),
    TimedOut,
    Closed {
        reason: String,
        exit_code: Option<i32>,
    },
}

enum Poll {
    Incoming(Incoming),
    Timeout,
    Disconnected,
}

/// Classify one JSON-RPC response payload.
fn classify(response: Response, cancel_requested: bool) -> CallKind {
    if response.payload.get("error").is_some() {
        CallKind::Error {
            error: wire_error(&response.payload),
            cancel_requested,
        }
    } else if let Some(result) = response.payload.get("result") {
        CallKind::Result {
            result: result.clone(),
            cancel_requested,
        }
    } else {
        CallKind::Error {
            error: WireError {
                code: None,
                message: "the response carries neither result nor error".to_owned(),
                data: Some(response.payload),
                source: "driver".to_owned(),
            },
            cancel_requested,
        }
    }
}

fn wire_error(payload: &Value) -> WireError {
    match payload.get("error") {
        Some(error) => WireError {
            code: error.get("code").and_then(Value::as_i64),
            message: error
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("the server returned an error without a message")
                .to_owned(),
            data: error.get("data").cloned(),
            source: "server".to_owned(),
        },
        None => WireError {
            code: None,
            message: "the server returned a malformed response".to_owned(),
            data: Some(payload.clone()),
            source: "driver".to_owned(),
        },
    }
}

fn elapsed_ms(started: Instant) -> f64 {
    started.elapsed().as_secs_f64() * 1000.0
}

fn spawn_reader(stdout: ChildStdout, sender: Sender<Incoming>) -> JoinHandle<()> {
    thread::Builder::new()
        .name("hapx-debug-lsp-reader".to_owned())
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_frame(&mut reader) {
                    Ok(Some((payload, bytes, parse_ms))) => {
                        let incoming = classify_incoming(payload, bytes, parse_ms);
                        if sender.send(incoming).is_err() {
                            break;
                        }
                    }
                    Ok(None) => {
                        let _ = sender.send(Incoming::Closed {
                            reason: "the server closed stdout".to_owned(),
                        });
                        break;
                    }
                    Err(error) => {
                        let _ = sender.send(Incoming::Closed {
                            reason: format!("malformed frame from the server: {error}"),
                        });
                        break;
                    }
                }
            }
        })
        .expect("spawn the LSP reader thread")
}

fn classify_incoming(payload: Value, bytes: u64, parse_ms: f64) -> Incoming {
    let Some(method) = payload.get("method").and_then(Value::as_str) else {
        return match payload.get("id") {
            Some(id) => Incoming::Response {
                id: id.clone(),
                payload,
                bytes,
                parse_ms,
            },
            None => Incoming::Closed {
                reason: "a message has neither method nor id".to_owned(),
            },
        };
    };
    match payload.get("id") {
        Some(id) => Incoming::ServerRequest {
            id: id.clone(),
            method: method.to_owned(),
            params: payload.get("params").cloned().unwrap_or(Value::Null),
        },
        None => Incoming::Notification {
            method: method.to_owned(),
        },
    }
}

fn spawn_writer(
    stdin: ChildStdin,
    receiver: Receiver<Value>,
    error_slot: Arc<Mutex<Option<String>>>,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("hapx-debug-lsp-writer".to_owned())
        .spawn(move || {
            let mut writer = stdin;
            while let Ok(message) = receiver.recv() {
                if let Err(error) = write_frame(&mut writer, &message) {
                    *error_slot.lock().expect("writer error slot") = Some(error.to_string());
                    break;
                }
            }
        })
        .expect("spawn the LSP writer thread")
}

fn write_frame(writer: &mut impl Write, message: &Value) -> std::io::Result<()> {
    let body = serde_json::to_vec(message)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    write!(writer, "Content-Length: {}\r\n\r\n", body.len())?;
    writer.write_all(&body)?;
    writer.flush()
}

fn read_frame(reader: &mut BufReader<ChildStdout>) -> std::io::Result<Option<(Value, u64, f64)>> {
    let Some(length) = read_headers(reader)? else {
        return Ok(None);
    };
    if length > HARD_FRAME_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("a frame of {length} bytes exceeds the {HARD_FRAME_BYTES}-byte cap"),
        ));
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body)?;
    let parse_started = Instant::now();
    let value: Value = serde_json::from_slice(&body).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("the frame body is not JSON: {error}"),
        )
    })?;
    let parse_ms = elapsed_ms(parse_started);
    Ok(Some((value, length as u64, parse_ms)))
}

fn read_headers(reader: &mut impl BufRead) -> std::io::Result<Option<usize>> {
    let mut content_length: Option<usize> = None;
    let mut header_bytes = 0usize;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Ok(None);
        }
        header_bytes += read;
        if header_bytes > MAX_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("the header block exceeds {MAX_HEADER_BYTES} bytes"),
            ));
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Ok(content_length);
        }
        if let Some(value) = trimmed
            .strip_prefix("Content-Length:")
            .or_else(|| trimmed.strip_prefix("content-length:"))
        {
            content_length = Some(value.trim().parse::<usize>().map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid Content-Length value {:?}", value.trim()),
                )
            })?);
        }
    }
}

fn server_request_reply(method: &str, params: &Value, root: &Path) -> Value {
    match method {
        "workspace/configuration" => {
            let count = params
                .get("items")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            json!(vec![Value::Null; count])
        }
        "workspace/applyEdit" => json!({
            "applied": false,
            "failureReason": "hapx-debug does not edit the measured project",
        }),
        "workspace/workspaceFolders" => {
            let uri = crate::plan::file_uri(root).unwrap_or_default();
            let name = root
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("workspace");
            json!([{ "uri": uri, "name": name }])
        }
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create"
        | "window/showMessageRequest"
        | "workspace/diagnostic/refresh" => Value::Null,
        "window/showDocument" => json!({ "success": false }),
        _ => json!({
            "error": {
                "code": -32601,
                "message": format!("hapx-debug does not implement the server request {method}"),
            }
        }),
    }
}

fn reply_with_id(id: Value, reply: Value) -> Value {
    if let Some(error) = reply.get("error") {
        json!({ "jsonrpc": "2.0", "id": id, "error": error })
    } else {
        json!({ "jsonrpc": "2.0", "id": id, "result": reply })
    }
}

/// The client capabilities the driver advertises.
pub fn client_capabilities() -> Value {
    json!({
        "workspace": {
            "workspaceFolders": true,
            "configuration": true,
            "applyEdit": false,
            "didChangeWatchedFiles": { "dynamicRegistration": false },
            "diagnostic": { "refreshSupport": true },
            "symbol": { "symbolKind": { "valueSet": (1..=26).collect::<Vec<_>>() } },
        },
        "textDocument": {
            "synchronization": { "dynamicRegistration": false, "willSave": false, "willSaveWaitUntil": false, "didSave": false },
            "publishDiagnostics": { "relatedInformation": true },
            "hover": { "contentFormat": ["markdown", "plaintext"] },
            "definition": { "linkSupport": true },
            "references": {},
            "completion": {
                "contextSupport": true,
                "completionItem": {
                    "snippetSupport": false,
                    "documentChanges": true,
                    "resolveSupport": { "properties": ["documentation", "detail"] },
                },
            },
            "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
            "diagnostic": { "dynamicRegistration": false, "relatedDocumentSupport": false },
        },
        "general": {
            "positionEncodings": ["utf-8", "utf-16", "utf-32"],
            "markdown": { "parser": "none" },
        },
        "window": { "workDoneProgress": true },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn frames_round_trip_through_the_writer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("frame");
        let message = json!({ "jsonrpc": "2.0", "id": 1, "result": null });
        {
            let mut file = std::fs::File::create(&path).unwrap();
            write_frame(&mut file, &message).unwrap();
        }
        let bytes = std::fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"Content-Length: "));
        assert!(bytes.windows(4).any(|window| window == b"\r\n\r\n"));
        let body = &bytes[bytes
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4..];
        assert_eq!(serde_json::from_slice::<Value>(body).unwrap(), message);
    }

    #[test]
    fn header_parsing_accepts_extra_headers_and_rejects_a_missing_length() {
        let mut reader = BufReader::new(Cursor::new(
            b"Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: 2\r\n\r\n{}"
                .to_vec(),
        ));
        assert_eq!(read_headers(&mut reader).unwrap(), Some(2));

        let mut reader = BufReader::new(Cursor::new(b"Content-Type: x\r\n\r\n".to_vec()));
        assert_eq!(read_headers(&mut reader).unwrap(), None);

        let mut reader = BufReader::new(Cursor::new(b"Content-Length: nope\r\n\r\n".to_vec()));
        assert!(read_headers(&mut reader).is_err());
    }

    #[test]
    fn server_requests_get_protocol_replies_and_unknown_methods_fail() {
        let root = Path::new("/tmp/project");
        let configuration = server_request_reply(
            "workspace/configuration",
            &json!({ "items": [{}, {}, {}] }),
            root,
        );
        assert_eq!(configuration, json!([null, null, null]));
        let refresh = server_request_reply("workspace/diagnostic/refresh", &Value::Null, root);
        assert_eq!(refresh, Value::Null);
        let unknown = server_request_reply("window/unknown", &Value::Null, root);
        assert_eq!(unknown["error"]["code"], json!(-32601));
        let apply_edit = server_request_reply("workspace/applyEdit", &json!({}), root);
        assert_eq!(apply_edit["applied"], json!(false));
    }

    #[test]
    fn client_capabilities_offer_all_three_encodings_and_configuration() {
        let capabilities = client_capabilities();
        assert_eq!(
            capabilities["general"]["positionEncodings"],
            json!(["utf-8", "utf-16", "utf-32"])
        );
        assert_eq!(capabilities["workspace"]["configuration"], json!(true));
        assert_eq!(capabilities["workspace"]["applyEdit"], json!(false));
        assert_eq!(
            capabilities["workspace"]["diagnostic"]["refreshSupport"],
            json!(true)
        );
    }
}
