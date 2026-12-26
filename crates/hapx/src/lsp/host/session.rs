// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! One shared-host connection: standard LSP lifecycle, per-connection dispatch
//! and bidirectional message isolation.
//!
//! Each accepted connection owns three threads and one queue each:
//!
//! * a **reader** turns framed client messages into [`SessionEvent`]s on a
//!   bounded channel;
//! * this **session** thread owns the connection's LSP state (phase, roots,
//!   client features, pending request ids, server-request ids) and is the only
//!   writer of responses;
//! * a **writer** drains a bounded outbound queue, so a slow client applies
//!   backpressure to its own session only and never to the accept loop or to
//!   another connection.
//!
//! Requests whose answer may scan a project are computed on one bounded job
//! worker per connection. The worker receives a *prepared* snapshot (base +
//! this connection's overlay) and never holds the shared host lock while a
//! feature runs. When the answer returns, the session re-checks the view stamp
//! that was captured before the computation; a result from an older document or
//! base generation is answered `ContentModified` instead of being published.
//!
//! Every id is connection-local. Client request id `1` on two connections is
//! two entries in two maps; server request ids carry the connection id even
//! though they stay ordinary LSP `string` ids on the wire. Responses to a
//! server request are looked up in this session's map only, so a client cannot
//! answer another connection's request by guessing its id.

use std::{
    collections::HashMap,
    io::BufReader,
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use arkts_lsp::{
    ServerConfig,
    analysis::check::CheckProfile,
    cancel::CancelToken,
    features::{routing, workspace_symbol},
    shared_host::{
        DocumentScope, ProjectContextIdentity, SessionCapabilities, SharedWorkspaceHost,
        SnapshotLease, ViewStamp, WorkspaceOutcome,
    },
};
use crossbeam_channel::{Receiver, Sender, bounded};
use lsp_server::{ErrorCode, Message, Notification, Request, RequestId, Response};
use lsp_types::{
    CancelParams, DidChangeTextDocumentParams, DidChangeWatchedFilesParams,
    DidChangeWorkspaceFoldersParams, DidCloseTextDocumentParams, DidOpenTextDocumentParams,
    DidSaveTextDocumentParams, DocumentDiagnosticParams, GotoDefinitionParams, OneOf,
    ProgressToken, WorkspaceDiagnosticParams, WorkspaceSymbolParams,
};
use serde_json::{Value, json};

use super::{HostFacts, config::SessionConfigFactory, protocol, transport::HostStream};

/// How many client messages one connection may have waiting for its session
/// thread. A full queue blocks that connection's reader; it never blocks the
/// listener or another connection.
const INBOUND_QUEUE: usize = 64;
/// How many outbound frames one connection may have waiting for its writer.
const OUTBOUND_QUEUE: usize = 64;
/// How many prepared requests one connection may have queued for its worker.
const JOB_QUEUE: usize = 16;
/// The largest number of symbols one `workspace/symbol` answer returns. The
/// native server's own feature limit is lower; this is only the multi-project
/// merge cap.
const MAX_WORKSPACE_SYMBOLS: usize = 1024;
/// How many workspace-diagnostic reports one `$/progress` chunk carries.
const WORKSPACE_DIAGNOSTIC_CHUNK: usize = 128;
/// How many symbols one `$/progress` chunk carries.
const WORKSPACE_SYMBOL_CHUNK: usize = 64;
/// How long a closing connection waits for its job worker and writer before
/// abandoning them. The host's shutdown budget still bounds the process.
const CLOSE_GRACE: Duration = Duration::from_millis(500);
/// How often a blocking reader wakes to observe the connection's stop flag.
const READ_POLL: Duration = Duration::from_millis(100);
/// How many server-to-client requests one connection may have unanswered. A
/// client that never answers `workspace/diagnostic/refresh` must not grow the
/// table without bound.
const MAX_SERVER_REQUESTS: usize = 32;

/// The host-owned services every connection shares.
#[derive(Clone)]
pub(crate) struct ConnectionServices {
    pub shared: Arc<Mutex<SharedWorkspaceHost>>,
    pub config: Arc<dyn SessionConfigFactory>,
    /// Process-level facts the connection reports in `hapx/hostStatus`.
    pub host: HostFacts,
    pub verbose: bool,
    pub shutdown_timeout: Duration,
}

/// Serve one accepted connection until it closes, fails or says `exit`.
pub(crate) fn serve_connection(
    stream: HostStream,
    connection_id: u64,
    services: ConnectionServices,
) -> Result<()> {
    stream
        .set_nonblocking(false)
        .context("cannot make the lsp-host connection blocking")?;
    let reader_stream = stream
        .try_clone()
        .context("cannot clone the lsp-host reader stream")?;
    reader_stream
        .set_read_timeout(Some(READ_POLL))
        .context("cannot arm the lsp-host reader poll")?;
    let writer_stream = stream
        .try_clone()
        .context("cannot clone the lsp-host writer stream")?;
    let control = stream
        .try_clone()
        .context("cannot clone the lsp-host control stream")?;

    let (events_tx, events_rx) = bounded::<SessionEvent>(INBOUND_QUEUE);
    let (outbound_tx, outbound_rx) = bounded::<Outgoing>(OUTBOUND_QUEUE);
    let (jobs_tx, jobs_rx) = bounded::<Job>(JOB_QUEUE);
    let (worker_done_tx, worker_done_rx) = bounded::<()>(1);
    let (writer_done_tx, writer_done_rx) = bounded::<()>(1);
    let stop = Arc::new(AtomicBool::new(false));

    let writer_events = events_tx.clone();
    let writer = thread::Builder::new()
        .name(format!("hapx-lsp-host-{connection_id}-writer"))
        .spawn(move || writer_loop(writer_stream, outbound_rx, writer_events, writer_done_tx))
        .context("cannot start an lsp-host writer thread")?;

    let reader_events = events_tx.clone();
    let reader_stop = Arc::clone(&stop);
    let reader = thread::Builder::new()
        .name(format!("hapx-lsp-host-{connection_id}-reader"))
        .spawn(move || reader_loop(reader_stream, reader_events, reader_stop))
        .context("cannot start an lsp-host reader thread")?;

    let job_events = events_tx.clone();
    let worker = thread::Builder::new()
        .name(format!("hapx-lsp-host-{connection_id}-worker"))
        .spawn(move || job_loop(jobs_rx, job_events, worker_done_tx))
        .context("cannot start an lsp-host job worker")?;

    let mut session = Session::new(connection_id, services, stream, outbound_tx, jobs_tx, stop);
    let outcome = session.run(events_rx);
    session.cleanup();

    // Let the writer put already-queued frames on the wire, but never let a
    // client that stopped reading pin this connection or the host. The stream
    // shutdown is what wakes both the writer and the reader.
    drop(session);
    // The writer drains frames already queued for this client (including an
    // error response followed by a protocol close) before the stream is shut
    // down. A client that stopped reading is bounded by `CLOSE_GRACE`.
    let _ = writer_done_rx.recv_timeout(CLOSE_GRACE);
    // The writer may already have shut the socket down after its `Close`
    // frame; a `NotConnected` result is the expected second close, not a
    // reason to report an error for a session that has already ended.
    let _ = control.shutdown();
    let deadline = Instant::now() + CLOSE_GRACE;
    let _ = worker_done_rx.recv_timeout(CLOSE_GRACE);
    join_within(worker, deadline);
    join_within(writer, deadline);
    join_within(reader, deadline);
    outcome
}

fn join_within(handle: JoinHandle<()>, deadline: Instant) {
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return;
        }
        thread::sleep(Duration::from_millis(2));
    }
    let _ = handle.join();
}

enum Outgoing {
    Message(Message),
    Close,
}

enum SessionEvent {
    Message(Message),
    Closed(Option<String>),
    WriterClosed,
    JobDone(JobDone),
}

fn reader_loop(mut stream: HostStream, events: Sender<SessionEvent>, stop: Arc<AtomicBool>) {
    let mut reader = BufReader::new(&mut stream);
    loop {
        match arkts_lsp::server::read_message(&mut reader) {
            Ok(Some(message)) => {
                if events.send(SessionEvent::Message(message)).is_err() {
                    return;
                }
            }
            Ok(None) => {
                let _ = events.send(SessionEvent::Closed(None));
                return;
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) && !stop.load(Ordering::SeqCst) =>
            {
                continue;
            }
            Err(error) => {
                let _ = events.send(SessionEvent::Closed(Some(format!(
                    "malformed frame or closed stream: {error}"
                ))));
                return;
            }
        }
    }
}

fn writer_loop(
    mut stream: HostStream,
    outbound: Receiver<Outgoing>,
    events: Sender<SessionEvent>,
    done: Sender<()>,
) {
    while let Ok(outgoing) = outbound.recv() {
        match outgoing {
            Outgoing::Message(message) => {
                if message.write(&mut stream).is_err() {
                    let _ = events.send(SessionEvent::WriterClosed);
                    break;
                }
            }
            Outgoing::Close => {
                // Close only after everything already queued was written: an
                // error response followed by a protocol close must reach the
                // client before the socket is shut down.
                let _ = stream.shutdown();
                break;
            }
        }
    }
    let _ = done.send(());
}

fn job_loop(jobs: Receiver<Job>, events: Sender<SessionEvent>, done: Sender<()>) {
    for job in jobs {
        let finished = job.run();
        if events.send(SessionEvent::JobDone(finished)).is_err() {
            break;
        }
    }
    let _ = done.send(());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Uninitialized,
    Running,
    Shutdown,
    Closed,
}

struct Session {
    connection_id: u64,
    services: ConnectionServices,
    stream: HostStream,
    outbound: Sender<Outgoing>,
    jobs: Sender<Job>,
    phase: Phase,
    shared_session: Option<u64>,
    config: Option<ServerConfig>,
    roots: Vec<PathBuf>,
    client: protocol::ClientFeatures,
    initialized_seen: bool,
    shutdown_deadline: Option<Instant>,
    pending: HashMap<RequestId, PendingRequest>,
    server_requests: HashMap<RequestId, ServerRequestKind>,
    next_server_request: u64,
    stop: Arc<AtomicBool>,
}

struct PendingRequest {
    token: CancelToken,
    work_done: Option<ProgressToken>,
    partial: Option<ProgressToken>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ServerRequestKind {
    Configuration,
    RegisterWatchedFiles,
    WorkDoneCreate(ProgressToken),
    DiagnosticRefresh,
}

impl Session {
    fn new(
        connection_id: u64,
        services: ConnectionServices,
        stream: HostStream,
        outbound: Sender<Outgoing>,
        jobs: Sender<Job>,
        stop: Arc<AtomicBool>,
    ) -> Self {
        Self {
            connection_id,
            services,
            stream,
            outbound,
            jobs,
            phase: Phase::Uninitialized,
            shared_session: None,
            config: None,
            roots: Vec::new(),
            client: protocol::ClientFeatures::default(),
            initialized_seen: false,
            shutdown_deadline: None,
            pending: HashMap::new(),
            server_requests: HashMap::new(),
            next_server_request: 0,
            stop,
        }
    }

    fn run(&mut self, events: Receiver<SessionEvent>) -> Result<()> {
        loop {
            let timeout = self
                .shutdown_deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()))
                .unwrap_or(Duration::from_millis(250));
            match events.recv_timeout(timeout) {
                Ok(event) => self.handle_event(event),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    self.close("the session event channel closed");
                }
            }
            if self.phase == Phase::Closed {
                return Ok(());
            }
            if let Some(deadline) = self.shutdown_deadline
                && Instant::now() >= deadline
            {
                self.close("the client did not send `exit` within the shutdown budget");
            }
        }
    }

    fn cleanup(&mut self) {
        self.close("connection closed");
    }

    fn handle_event(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::Message(message) => self.handle_message(message),
            SessionEvent::Closed(reason) => {
                self.close(reason.as_deref().unwrap_or("client closed the connection"));
            }
            SessionEvent::WriterClosed => self.close("the connection writer failed"),
            SessionEvent::JobDone(done) => self.handle_job_done(done),
        }
    }

    fn handle_message(&mut self, message: Message) {
        match message {
            Message::Request(request) => self.handle_request(request),
            Message::Notification(notification) => self.handle_notification(notification),
            Message::Response(response) => self.handle_server_response(response),
        }
    }

    fn handle_request(&mut self, request: Request) {
        if self.phase == Phase::Closed {
            return;
        }
        if self.phase == Phase::Uninitialized {
            if request.method == "initialize" {
                self.initialize(request);
            } else {
                self.reply_error(
                    &request,
                    ErrorCode::ServerNotInitialized,
                    "hapx lsp-host requires an LSP `initialize` request as the first message",
                );
                self.close("a request arrived before initialize");
            }
            return;
        }
        if self.phase == Phase::Shutdown {
            self.reply_error(
                &request,
                ErrorCode::InvalidRequest,
                "the connection is shutting down",
            );
            return;
        }
        match request.method.as_str() {
            "initialize" => self.reply_error(
                &request,
                ErrorCode::InvalidRequest,
                "the connection is already initialized",
            ),
            "shutdown" => self.shutdown(request),
            "textDocument/diagnostic" => self.document_diagnostic(request),
            "textDocument/definition" => self.document_definition(request),
            "workspace/symbol" => self.workspace_symbols(request),
            "workspace/diagnostic" => self.workspace_diagnostic(request),
            "workspace/executeCommand" => self.execute_command(request),
            "hapx/hostStatus" => self.host_status(request),
            other => {
                let message = format!(
                    "hapx lsp-host does not serve `{other}`; this native technical-preview host \
                     serves lifecycle, document sync, pull diagnostics, workspace diagnostics, \
                     workspace symbols and definition"
                );
                self.reply_error(&request, ErrorCode::MethodNotFound, &message);
            }
        }
    }

    /// The optional read-only host diagnostics request.
    ///
    /// It reports the host's existing status record plus process facts a
    /// connection cannot know. It triggers no load, reload, overlay or session
    /// change; the status walk only prunes already-dead weak slots, which is
    /// bookkeeping and has no semantic effect. It is not advertised in the
    /// capability answer and is not part of any standard client flow; a client
    /// that never sends it behaves exactly as before.
    fn host_status(&mut self, request: Request) {
        let status = {
            let host = self.lock_host();
            protocol::host_status(&host.status(), &self.services.host)
        };
        self.send_response(request.id, status);
    }

    fn initialize(&mut self, request: Request) {
        let init = match protocol::parse_initialize(&request.params) {
            Ok(init) => init,
            Err(error) => {
                self.reply_error(&request, ErrorCode::InvalidParams, &error);
                self.close("initialize params were refused");
                return;
            }
        };
        let config = match self.services.config.config_for(&init.roots) {
            Ok(config) => {
                // The host's command line is the operator's explicit choice and
                // wins over the client's initialize option. The client fills
                // the choice only when `hapx serve lsp-host` did not name one.
                let host_language_mode = config.language_mode();
                config.with_language_mode(host_language_mode.or(init.language_mode))
            }
            Err(error) => {
                self.reply_error(
                    &request,
                    ErrorCode::InternalError,
                    &format!("initialize failed: {error:#}"),
                );
                self.close("the session configuration could not be resolved");
                return;
            }
        };
        let discovery = init.discovery.resolve(Vec::new());
        let opened = {
            let mut host = self.lock_host();
            host.open_session(
                config.clone(),
                discovery,
                SessionCapabilities {
                    workspace_folders: init.client.workspace_folders,
                    watched_files: init.client.dynamic_watched_files,
                    // The server chooses incremental sync and records that
                    // choice; LSP has no client capability that would decide
                    // it for us.
                    incremental_changes: true,
                },
            )
        };
        let session_id = match opened {
            Ok(session_id) => session_id,
            Err(error) => {
                // A host-wide budget refusal is answered to this client and
                // closes only this connection: no initialized session is
                // evicted to admit a new one.
                self.reply_error(&request, ErrorCode::RequestFailed, &error.message());
                self.close("the host connection budget refused this connection");
                return;
            }
        };
        let outcome = {
            let mut host = self.lock_host();
            match host.set_workspace(session_id, &init.roots, init.source) {
                Ok(outcome) => outcome,
                Err(error) => {
                    let _ = host.close_session(session_id);
                    drop(host);
                    self.reply_error(
                        &request,
                        ErrorCode::InternalError,
                        &format!("initialize failed: {}", error.message()),
                    );
                    self.close("the workspace could not be resolved");
                    return;
                }
            }
        };
        self.shared_session = Some(session_id);
        self.config = Some(config);
        self.roots = init.roots.clone();
        self.client = init.client;
        self.phase = Phase::Running;
        let workspace = self.workspace_facts(&outcome);
        let result = match serde_json::to_value(protocol::initialize_result(
            init.client,
            init.position_encoding,
            &workspace,
        )) {
            Ok(result) => result,
            Err(error) => {
                self.reply_error(
                    &request,
                    ErrorCode::InternalError,
                    &format!("initialize result could not be serialised: {error}"),
                );
                self.close("initialize result could not be serialised");
                return;
            }
        };
        self.send(Message::Response(Response::new_ok(request.id, result)));
        self.report_workspace(&outcome);
    }

    /// The load facts of the bases this connection just attached.
    ///
    /// A reusing client needs the same completeness inputs the standalone
    /// native backend uses. Standard LSP response shapes carry none of them, so
    /// they travel once in the initialize capability answer.
    fn workspace_facts(&self, outcome: &WorkspaceOutcome) -> protocol::WorkspaceFacts {
        let host = self.lock_host();
        let attached = outcome
            .attached
            .iter()
            .filter_map(|identity| host.store().get(identity))
            .map(|base| protocol::WorkspaceBaseFacts {
                root: base.root().to_path_buf(),
                sdk_root: base.identity().sdk_root().to_path_buf(),
                toolchain_root: base.identity().deveco_root().map(|root| root.to_path_buf()),
                inputs_complete: base.snapshot().project_inputs_complete(),
                sdk_available: base.sdk().is_available(),
                load_truncated: base.load().report.truncated,
                input_failures: base.load().report.failures.len(),
                targets: base.load().targets.len(),
            })
            .collect();
        protocol::WorkspaceFacts {
            roots: outcome.roots.clone(),
            attached,
            degraded: outcome.degraded.clone(),
        }
    }

    fn report_workspace(&mut self, outcome: &WorkspaceOutcome) {
        if self.roots.is_empty() {
            // A client that advertised no root is intentionally detached; the
            // initialize result already says so. Do not put a warning in every
            // rootless client's log.
        } else if let Some(degraded) = &outcome.degraded {
            self.send_notification(
                "window/logMessage",
                json!({
                    "type": 3,
                    "message": format!("hapx lsp-host: {degraded}"),
                }),
            );
        }
        // A budget refusal or load failure is partial coverage, not silence:
        // the answer this connection can produce is complete only for the
        // projects it attached. Name the root and the recovery so a client
        // never reports a truncated workspace as complete.
        for (root, error) in &outcome.errors {
            self.send_notification(
                "window/logMessage",
                json!({
                    "type": 2,
                    "message": format!(
                        "hapx lsp-host: {} was not attached: {}",
                        root.display(),
                        error.message()
                    ),
                }),
            );
        }
        if self.services.verbose && !outcome.attached.is_empty() {
            eprintln!(
                "lsp-host: connection {} attached {} project(s)",
                self.connection_id,
                outcome.attached.len()
            );
        }
    }

    fn shutdown(&mut self, request: Request) {
        self.cancel_all();
        self.send(Message::Response(Response::new_ok(request.id, Value::Null)));
        self.phase = Phase::Shutdown;
        self.shutdown_deadline = Some(Instant::now() + self.services.shutdown_timeout);
        let _ = self
            .stream
            .set_read_timeout(Some(self.services.shutdown_timeout));
    }

    fn handle_notification(&mut self, notification: Notification) {
        if self.phase == Phase::Closed {
            return;
        }
        if self.phase == Phase::Uninitialized {
            if self.services.verbose {
                eprintln!(
                    "lsp-host: closing connection {} before initialize; the first message was the `{}` notification",
                    self.connection_id, notification.method
                );
            }
            self.close("a notification arrived before initialize");
            return;
        }
        match notification.method.as_str() {
            "exit" => self.close("the client sent exit"),
            "initialized" => self.initialized(),
            "$/cancelRequest" => self.cancel_request(&notification),
            "textDocument/didOpen" => self.did_open(notification),
            "textDocument/didChange" => self.did_change(notification),
            "textDocument/didClose" => self.did_close(notification),
            "textDocument/didSave" => self.did_save(notification),
            "workspace/didChangeWorkspaceFolders" => {
                self.did_change_workspace_folders(notification)
            }
            "workspace/didChangeWatchedFiles" => self.did_change_watched_files(notification),
            "workspace/didChangeConfiguration" => {
                // Configuration is fixed for the connection at `initialize`;
                // the standard notification is accepted so a client is not
                // forced to restart merely because a setting event arrived.
            }
            "$/setTrace" | "window/workDoneProgress/cancel" => {}
            _ => {}
        }
    }

    fn initialized(&mut self) {
        if self.initialized_seen || self.phase != Phase::Running {
            return;
        }
        self.initialized_seen = true;
        if self.client.configuration {
            self.send_server_request(
                "workspace/configuration",
                json!({ "items": [{ "section": "hapx" }] }),
                ServerRequestKind::Configuration,
            );
        }
        if self.client.dynamic_watched_files {
            let id = format!("hapx-host-{}-watchers", self.connection_id);
            self.send_server_request(
                "client/registerCapability",
                json!({
                    "registrations": [{
                        "id": id,
                        "method": "workspace/didChangeWatchedFiles",
                        "registerOptions": {
                            "watchers": [{ "globPattern": "**/*.{ets,ts,json5,json}" }]
                        }
                    }]
                }),
                ServerRequestKind::RegisterWatchedFiles,
            );
        }
        if self.client.work_done_progress {
            let token = ProgressToken::String(format!("hapx-host-{}-ready", self.connection_id));
            self.send_server_request(
                "window/workDoneProgress/create",
                json!({ "token": token }),
                ServerRequestKind::WorkDoneCreate(token),
            );
        }
    }

    fn cancel_request(&mut self, notification: &Notification) {
        let params = match notification
            .clone()
            .extract::<CancelParams>("$/cancelRequest")
        {
            Ok(params) => params,
            Err(_) => return,
        };
        let id = match params.id {
            lsp_types::NumberOrString::Number(number) => RequestId::from(number),
            lsp_types::NumberOrString::String(string) => RequestId::from(string),
        };
        if let Some(pending) = self.pending.get(&id) {
            pending.token.cancel();
        }
    }

    fn did_open(&mut self, notification: Notification) {
        let params = match notification.extract::<DidOpenTextDocumentParams>("textDocument/didOpen")
        {
            Ok(params) => params,
            Err(error) => {
                self.log_message(&format!("invalid textDocument/didOpen params: {error}"));
                return;
            }
        };
        let Some(session_id) = self.shared_session else {
            return;
        };
        let result = self.lock_host().did_open(
            session_id,
            params.text_document.uri.as_str(),
            params.text_document.version,
            params.text_document.text,
        );
        match result {
            Ok(DocumentScope::Detached) => {}
            Ok(DocumentScope::Owned(_)) => {}
            Err(error) => self.log_message(&error.message()),
        }
    }

    fn did_change(&mut self, notification: Notification) {
        let params =
            match notification.extract::<DidChangeTextDocumentParams>("textDocument/didChange") {
                Ok(params) => params,
                Err(error) => {
                    self.log_message(&format!("invalid textDocument/didChange params: {error}"));
                    return;
                }
            };
        let Some(session_id) = self.shared_session else {
            return;
        };
        let edits = protocol::session_edits(params.content_changes);
        let result = {
            let mut host = self.lock_host();
            host.did_change(
                session_id,
                params.text_document.uri.as_str(),
                params.text_document.version,
                &edits,
            )
        };
        if let Err(error) = result {
            self.log_message(&error.message());
        }
    }

    fn did_close(&mut self, notification: Notification) {
        let params =
            match notification.extract::<DidCloseTextDocumentParams>("textDocument/didClose") {
                Ok(params) => params,
                Err(error) => {
                    self.log_message(&format!("invalid textDocument/didClose params: {error}"));
                    return;
                }
            };
        let Some(session_id) = self.shared_session else {
            return;
        };
        let result = {
            let mut host = self.lock_host();
            host.did_close(session_id, params.text_document.uri.as_str())
        };
        if let Err(error) = result {
            self.log_message(&error.message());
        }
    }

    fn did_save(&mut self, notification: Notification) {
        let params = match notification.extract::<DidSaveTextDocumentParams>("textDocument/didSave")
        {
            Ok(params) => params,
            Err(error) => {
                self.log_message(&format!("invalid textDocument/didSave params: {error}"));
                return;
            }
        };
        let Some(session_id) = self.shared_session else {
            return;
        };
        let result = {
            let mut host = self.lock_host();
            host.did_save(session_id, params.text_document.uri.as_str())
        };
        match result {
            Ok(Some(outcome)) => {
                if self.services.verbose {
                    eprintln!(
                        "lsp-host: connection {} saved version {}; {} base change(s)",
                        self.connection_id,
                        outcome.version,
                        outcome.observation.changes.len()
                    );
                }
                // Detached/foreign saves record the version for this
                // connection but publish no shared observation, so there is no
                // base change to tell this client to refresh.
                if outcome.observation.changed() {
                    self.refresh_diagnostics();
                }
            }
            Ok(None) => {}
            Err(error) => self.log_message(&error.message()),
        }
    }

    fn did_change_workspace_folders(&mut self, notification: Notification) {
        let params = match notification
            .extract::<DidChangeWorkspaceFoldersParams>("workspace/didChangeWorkspaceFolders")
        {
            Ok(params) => params,
            Err(error) => {
                self.log_message(&format!(
                    "invalid workspace/didChangeWorkspaceFolders params: {error}"
                ));
                return;
            }
        };
        let Some(session_id) = self.shared_session else {
            return;
        };
        let roots = protocol::changed_workspace_roots(&self.roots, params);
        let outcome = {
            let mut host = self.lock_host();
            host.set_workspace(
                session_id,
                &roots,
                arkts_lsp::WorkspaceSource::WorkspaceFolders,
            )
        };
        match outcome {
            Ok(outcome) => {
                self.roots = roots;
                self.report_workspace(&outcome);
            }
            Err(error) => self.log_message(&format!(
                "the workspace folders were refused: {}",
                error.message()
            )),
        }
    }

    fn did_change_watched_files(&mut self, notification: Notification) {
        let params = match notification
            .extract::<DidChangeWatchedFilesParams>("workspace/didChangeWatchedFiles")
        {
            Ok(params) => params,
            Err(error) => {
                self.log_message(&format!(
                    "invalid workspace/didChangeWatchedFiles params: {error}"
                ));
                return;
            }
        };
        let changes = protocol::watched_changes(params);
        if changes.is_empty() {
            return;
        }
        let Some(session_id) = self.shared_session else {
            return;
        };
        // A client may watch paths outside the workspace it advertised (a
        // stale registration, or a deliberately foreign path). Only changes
        // this connection owns may move a shared base; otherwise connection A
        // could reload connection B's project.
        let changes: Vec<_> = {
            let host = self.lock_host();
            let Some(session) = host.session(session_id) else {
                return;
            };
            changes
                .into_iter()
                .filter(|change| session.owns_path(&change.path))
                .collect()
        };
        if changes.is_empty() {
            return;
        }
        let _report = self.lock_host().did_change_watched_files(&changes);
        self.refresh_diagnostics();
    }

    fn refresh_diagnostics(&mut self) {
        if self.client.diagnostic_refresh && self.phase == Phase::Running {
            self.send_server_request(
                "workspace/diagnostic/refresh",
                Value::Null,
                ServerRequestKind::DiagnosticRefresh,
            );
        }
    }

    fn document_diagnostic(&mut self, request: Request) {
        let params = match request
            .clone()
            .extract::<DocumentDiagnosticParams>("textDocument/diagnostic")
        {
            Ok((_, params)) => params,
            Err(error) => {
                self.reply_error(
                    &request,
                    ErrorCode::InvalidParams,
                    &format!("invalid textDocument/diagnostic params: {error}"),
                );
                return;
            }
        };
        let uri = params.text_document.uri.as_str().to_owned();
        let Some(view) = self.prepare_document(&uri, &request) else {
            // Detached document: the standard empty full report, with no shared
            // base borrowed from another connection.
            let report = lsp_types::DocumentDiagnosticReportResult::Report(
                lsp_types::DocumentDiagnosticReport::Full(
                    lsp_types::RelatedFullDocumentDiagnosticReport {
                        related_documents: None,
                        full_document_diagnostic_report: lsp_types::FullDocumentDiagnosticReport {
                            result_id: None,
                            items: Vec::new(),
                        },
                    },
                ),
            );
            self.send_response(
                request.id,
                serde_json::to_value(report).unwrap_or(Value::Null),
            );
            return;
        };
        let work_done = params.work_done_progress_params.work_done_token.clone();
        self.begin_progress(work_done.clone(), "hapx document diagnostics");
        let query = Query::DocumentDiagnostic { view, params };
        self.enqueue(request.id, query, work_done, None);
    }

    fn document_definition(&mut self, request: Request) {
        let params = match request
            .clone()
            .extract::<GotoDefinitionParams>("textDocument/definition")
        {
            Ok((_, params)) => params,
            Err(error) => {
                self.reply_error(
                    &request,
                    ErrorCode::InvalidParams,
                    &format!("invalid textDocument/definition params: {error}"),
                );
                return;
            }
        };
        let uri = params
            .text_document_position_params
            .text_document
            .uri
            .as_str()
            .to_owned();
        let Some(view) = self.prepare_document(&uri, &request) else {
            self.send_response(request.id, Value::Null);
            return;
        };
        let work_done = params.work_done_progress_params.work_done_token.clone();
        self.begin_progress(work_done.clone(), "hapx definition");
        let query = Query::Definition { view, params };
        self.enqueue(request.id, query, work_done, None);
    }

    fn workspace_symbols(&mut self, request: Request) {
        let params = match request
            .clone()
            .extract::<WorkspaceSymbolParams>("workspace/symbol")
        {
            Ok((_, params)) => params,
            Err(error) => {
                self.reply_error(
                    &request,
                    ErrorCode::InvalidParams,
                    &format!("invalid workspace/symbol params: {error}"),
                );
                return;
            }
        };
        let views = match self.prepare_workspace(&request) {
            Ok(views) => views,
            Err(()) => return,
        };
        let work_done = params.work_done_progress_params.work_done_token.clone();
        let partial = params.partial_result_params.partial_result_token.clone();
        self.begin_progress(work_done.clone(), "hapx workspace symbols");
        let query = Query::WorkspaceSymbol { views, params };
        self.enqueue(request.id, query, work_done, partial);
    }

    fn workspace_diagnostic(&mut self, request: Request) {
        let params = match request
            .clone()
            .extract::<WorkspaceDiagnosticParams>("workspace/diagnostic")
        {
            Ok((_, params)) => params,
            Err(error) => {
                self.reply_error(
                    &request,
                    ErrorCode::InvalidParams,
                    &format!("invalid workspace/diagnostic params: {error}"),
                );
                return;
            }
        };
        let mut views = match self.prepare_workspace(&request) {
            Ok(views) => views,
            Err(()) => return,
        };
        let Some(session_id) = self.shared_session else {
            return;
        };
        {
            let host = self.lock_host();
            let session = host.session(session_id);
            for view in &mut views {
                if let Some(base) = host.store().get(&view.identity) {
                    view.targets = base
                        .load()
                        .targets
                        .iter()
                        .filter(|target| session.is_some_and(|session| session.owns_path(target)))
                        .cloned()
                        .collect();
                }
            }
        }
        let work_done = params.work_done_progress_params.work_done_token.clone();
        let partial = params.partial_result_params.partial_result_token.clone();
        self.begin_progress(work_done.clone(), "hapx workspace diagnostics");
        let query = Query::WorkspaceDiagnostic { views, params };
        self.enqueue(request.id, query, work_done, partial);
    }

    /// `workspace/executeCommand` for the project lifecycle commands the native
    /// server already owns (`arkts.unloadProject` / `arkts.reloadProject`).
    ///
    /// The shared host has no private notification for unloading: reusing the
    /// command ids, argument schema and semantics of keeps one
    /// owner for the mechanism and lets a client that knows the native server
    /// drive the shared host the same way.
    fn execute_command(&mut self, request: Request) {
        let params = match request
            .clone()
            .extract::<lsp_types::ExecuteCommandParams>("workspace/executeCommand")
        {
            Ok((_, params)) => params,
            Err(error) => {
                self.reply_error(
                    &request,
                    ErrorCode::InvalidParams,
                    &format!("invalid workspace/executeCommand params: {error}"),
                );
                return;
            }
        };
        let Some(session_id) = self.shared_session else {
            self.reply_error(
                &request,
                ErrorCode::ServerNotInitialized,
                "the connection is not initialized",
            );
            return;
        };
        let root = match self.command_root(session_id, &params.command, &params.arguments) {
            Ok(root) => root,
            Err(message) => {
                self.reply_error(&request, ErrorCode::InvalidParams, &message);
                return;
            }
        };
        let result = match params.command.as_str() {
            arkts_lsp::server::commands::UNLOAD_PROJECT => self
                .lock_host()
                .unload_project(session_id, &root)
                .map(|outcome| {
                    json!({
                        "root": outcome.root.display().to_string(),
                        "alreadyUnloaded": outcome.already_unloaded,
                        "releasedContexts": outcome.released_contexts.len(),
                        "watchersReleased": outcome.watchers_released.len(),
                        "detachedDocuments": outcome.detached_documents,
                        "remainingContexts": outcome.remaining_contexts,
                        "rootStillLeased": outcome.root_still_leased,
                    })
                }),
            arkts_lsp::server::commands::RELOAD_PROJECT => self
                .lock_host()
                .reload_project(session_id, &root)
                .map(|outcome| {
                    json!({
                        "root": outcome.root.display().to_string(),
                        "resumed": outcome.resumed,
                        "reloaded": outcome.observation.changed(),
                        "generation": outcome.observation.generation,
                    })
                }),
            other => {
                self.reply_error(
                    &request,
                    ErrorCode::MethodNotFound,
                    &format!(
                        "hapx lsp-host does not serve the command `{other}`; it serves \
                         `arkts.unloadProject` and `arkts.reloadProject`"
                    ),
                );
                return;
            }
        };
        match result {
            Ok(value) => self.send_response(request.id, value),
            Err(error) => {
                self.reply_job_error(request.id, ErrorCode::RequestFailed, &error.message())
            }
        }
    }

    /// Resolve the project root a lifecycle command names.
    ///
    /// The `{uri}` argument is the same owner hint defines. With no
    /// hint a connection that leases exactly one project uses it; with several
    /// the command names the ambiguity instead of guessing which project to
    /// unload.
    fn command_root(
        &self,
        session_id: u64,
        command: &str,
        arguments: &[Value],
    ) -> Result<PathBuf, String> {
        let parsed = match command {
            arkts_lsp::server::commands::UNLOAD_PROJECT => {
                arkts_lsp::server::commands::parse_unload_project_arguments(arguments)
            }
            arkts_lsp::server::commands::RELOAD_PROJECT => {
                arkts_lsp::server::commands::parse_reload_project_arguments(arguments)
            }
            other => {
                return Err(format!(
                    "hapx lsp-host does not serve the command `{other}`; it serves \
                     `arkts.unloadProject` and `arkts.reloadProject`"
                ));
            }
        }
        .map_err(|error| error.message().to_string())?;
        if let Some(uri) = parsed.uri {
            return arkts_lsp::text::uri_to_path(&uri).ok_or_else(|| {
                format!("`{command}` needs a file: URI naming the project, got {uri}")
            });
        }
        let host = self.lock_host();
        let Some(session) = host.session(session_id) else {
            return Err("the connection's shared-host session is gone".to_string());
        };
        let roots: Vec<PathBuf> = session
            .identities()
            .into_iter()
            .map(|identity| identity.root().to_path_buf())
            .collect();
        match roots.as_slice() {
            [only] => Ok(only.clone()),
            [] => Err(format!(
                "`{command}` needs the project root: this connection leases no project, so pass \
                 {{ \"uri\": \"file:///absolute/project/path\" }}"
            )),
            many => Err(format!(
                "`{command}` needs the project root: this connection leases {} projects ({}); pass \
                 {{ \"uri\": \"file:///absolute/project/path\" }}",
                many.len(),
                many.iter()
                    .map(|root| root.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    fn prepare_document(&mut self, uri: &str, request: &Request) -> Option<View> {
        let Some(session_id) = self.shared_session else {
            self.reply_error(
                request,
                ErrorCode::ServerNotInitialized,
                "the connection is not initialized",
            );
            return None;
        };
        let path = arkts_lsp::text::uri_to_path(uri)?;
        let mut host = self.lock_host();
        let Some(session) = host.session(session_id) else {
            drop(host);
            self.reply_error(
                request,
                ErrorCode::InternalError,
                "the connection's shared-host session is gone",
            );
            return None;
        };
        let base = session.base_for_path(&path)?;
        let identity = base.identity().clone();
        let stamp = session.view_stamp(&identity)?;
        let snapshot = match host.snapshot_for(session_id, &identity) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                drop(host);
                self.reply_error(request, ErrorCode::InternalError, &error.message());
                return None;
            }
        };
        Some(View {
            snapshot,
            identity,
            stamp,
            targets: Vec::new(),
        })
    }

    fn prepare_workspace(&mut self, request: &Request) -> Result<Vec<View>, ()> {
        let Some(session_id) = self.shared_session else {
            self.reply_error(
                request,
                ErrorCode::ServerNotInitialized,
                "the connection is not initialized",
            );
            return Err(());
        };
        let mut host = self.lock_host();
        let identities = host
            .session(session_id)
            .map(|session| session.identities())
            .unwrap_or_default();
        let mut views = Vec::with_capacity(identities.len());
        for identity in identities {
            let stamp = host
                .session(session_id)
                .and_then(|session| session.view_stamp(&identity));
            let Some(stamp) = stamp else {
                continue;
            };
            let snapshot = match host.snapshot_for(session_id, &identity) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    drop(host);
                    self.reply_error(request, ErrorCode::InternalError, &error.message());
                    return Err(());
                }
            };
            views.push(View {
                snapshot,
                identity,
                stamp,
                targets: Vec::new(),
            });
        }
        Ok(views)
    }

    fn enqueue(
        &mut self,
        id: RequestId,
        query: Query,
        work_done: Option<ProgressToken>,
        partial: Option<ProgressToken>,
    ) {
        if self.pending.contains_key(&id) {
            self.send(Message::Response(Response::new_err(
                id,
                ErrorCode::InvalidRequest as i32,
                "a request with this id is already in flight on this connection".to_string(),
            )));
            return;
        }
        let token = CancelToken::new();
        self.pending.insert(
            id.clone(),
            PendingRequest {
                token: token.clone(),
                work_done,
                partial,
            },
        );
        let job = Job {
            id: id.clone(),
            token,
            query,
        };
        if let Err(error) = self.jobs.try_send(job) {
            self.pending.remove(&id);
            let (code, message) = match error {
                crossbeam_channel::TrySendError::Full(_) => (
                    ErrorCode::ServerCancelled,
                    "this connection has too many in-flight requests; retry after one completes",
                ),
                crossbeam_channel::TrySendError::Disconnected(_) => (
                    ErrorCode::InternalError,
                    "the connection's request worker is not running",
                ),
            };
            self.send(Message::Response(Response::new_err(
                id,
                code as i32,
                message.to_string(),
            )));
        }
    }

    fn handle_job_done(&mut self, done: JobDone) {
        let Some(pending) = self.pending.remove(&done.id) else {
            return;
        };
        let cancelled = done.token.is_cancelled();
        let stale = self.view_changed(&done.views);
        self.end_progress(pending.work_done.clone(), "hapx request finished");
        if cancelled {
            self.reply_job_error(done.id, ErrorCode::RequestCanceled, "request cancelled");
            return;
        }
        if stale {
            self.reply_job_error(
                done.id,
                ErrorCode::ContentModified,
                "document or project content changed while the request was computed",
            );
            return;
        }
        match self.filter_job_outcome(done.outcome) {
            JobOutcome::Value(value) => {
                if let Some(token) = &pending.partial {
                    self.partial_results(token, &value);
                }
                let response = match (&pending.partial, &value) {
                    (Some(_), JobValue::WorkspaceSymbols(_)) => Value::Null,
                    (Some(_), JobValue::WorkspaceDiagnostics(_)) => json!({ "items": [] }),
                    _ => value.into_json(),
                };
                self.send_response(done.id, response);
            }
            JobOutcome::Failed { code, message } => self.reply_job_error(done.id, code, &message),
        }
    }

    fn partial_results(&mut self, token: &ProgressToken, value: &JobValue) {
        match value {
            JobValue::WorkspaceSymbols(symbols) => {
                // The LSP partial-result value for `workspace/symbol` is the
                // symbol array itself, not an object wrapping it.
                for chunk in symbols.chunks(WORKSPACE_SYMBOL_CHUNK) {
                    self.progress(token, json!(chunk));
                }
            }
            JobValue::WorkspaceDiagnostics(reports) => {
                for chunk in reports.chunks(WORKSPACE_DIAGNOSTIC_CHUNK) {
                    self.progress(token, json!({ "items": chunk }));
                }
            }
            JobValue::Value(_) => {}
        }
    }

    /// Drop symbols/reports outside this connection's effective workspace.
    ///
    /// A base can reach above the roots a client advertised (discovery attaches
    /// the enclosing project). The model already refuses such paths at
    /// `base_for_path`/`owns_path`; whole-project answers must apply the same
    /// boundary, otherwise a subdirectory workspace would see its parent
    /// project's other roots.
    fn filter_job_outcome(&mut self, outcome: JobOutcome) -> JobOutcome {
        let JobOutcome::Value(value) = outcome else {
            return outcome;
        };
        let Some(session_id) = self.shared_session else {
            return JobOutcome::Value(JobValue::Value(Value::Null));
        };
        let host = self.lock_host();
        let Some(session) = host.session(session_id) else {
            return JobOutcome::Value(JobValue::Value(Value::Null));
        };
        let value = match value {
            JobValue::WorkspaceSymbols(mut symbols) => {
                symbols.retain(|symbol| {
                    symbol_path(symbol).is_some_and(|path| session.owns_path(&path))
                });
                JobValue::WorkspaceSymbols(symbols)
            }
            JobValue::WorkspaceDiagnostics(mut reports) => {
                reports.retain(|report| {
                    report_path(report).is_some_and(|path| session.owns_path(&path))
                });
                JobValue::WorkspaceDiagnostics(reports)
            }
            value @ JobValue::Value(_) => value,
        };
        JobOutcome::Value(value)
    }

    fn view_changed(&mut self, views: &[ViewStampCheck]) -> bool {
        if views.is_empty() {
            return false;
        }
        let Some(session_id) = self.shared_session else {
            return true;
        };
        let host = self.lock_host();
        let Some(session) = host.session(session_id) else {
            return true;
        };
        views
            .iter()
            .any(|view| !session.accepts(&view.identity, view.stamp))
    }

    fn send_server_request(&mut self, method: &str, params: Value, kind: ServerRequestKind) {
        if self.server_requests.len() >= MAX_SERVER_REQUESTS {
            if self.services.verbose {
                eprintln!(
                    "lsp-host: connection {} has {MAX_SERVER_REQUESTS} unanswered server requests; \
                     not sending `{method}`",
                    self.connection_id
                );
            }
            return;
        }
        let id = RequestId::from(format!(
            "hapx-host-{}-{}",
            self.connection_id, self.next_server_request
        ));
        self.next_server_request += 1;
        self.server_requests.insert(id.clone(), kind);
        self.send(Message::Request(Request::new(
            id,
            method.to_string(),
            params,
        )));
    }

    fn handle_server_response(&mut self, response: Response) {
        if self.phase == Phase::Uninitialized {
            if self.services.verbose {
                eprintln!(
                    "lsp-host: closing connection {} before initialize; the first message was a response",
                    self.connection_id
                );
            }
            self.close("a response arrived before initialize");
            return;
        }
        let Some(kind) = self.server_requests.remove(&response.id) else {
            // A response to an id this connection never issued (including an id
            // another connection issued) has no pending request to answer.
            return;
        };
        match kind {
            ServerRequestKind::WorkDoneCreate(token) => {
                if response.response_result.is_ok() {
                    self.progress(
                        &token,
                        json!({ "kind": "begin", "title": "hapx shared host" }),
                    );
                    self.progress(&token, json!({ "kind": "end", "message": "ready" }));
                }
            }
            ServerRequestKind::Configuration
            | ServerRequestKind::RegisterWatchedFiles
            | ServerRequestKind::DiagnosticRefresh => {}
        }
    }

    fn begin_progress(&mut self, token: Option<ProgressToken>, title: &str) {
        if let Some(token) = token {
            self.progress(&token, json!({ "kind": "begin", "title": title }));
        }
    }

    fn end_progress(&mut self, token: Option<ProgressToken>, message: &str) {
        if let Some(token) = token {
            self.progress(&token, json!({ "kind": "end", "message": message }));
        }
    }

    fn progress(&mut self, token: &ProgressToken, value: Value) {
        self.send_notification("$/progress", json!({ "token": token, "value": value }));
    }

    fn send_response(&mut self, id: RequestId, result: Value) {
        self.send(Message::Response(Response::new_ok(id, result)));
    }

    fn reply_job_error(&mut self, id: RequestId, code: ErrorCode, message: &str) {
        self.send(Message::Response(Response::new_err(
            id,
            code as i32,
            message.to_string(),
        )));
    }

    fn reply_error(&mut self, request: &Request, code: ErrorCode, message: &str) {
        self.send(Message::Response(Response::new_err(
            request.id.clone(),
            code as i32,
            message.to_string(),
        )));
    }

    fn log_message(&mut self, message: &str) {
        self.send_notification(
            "window/logMessage",
            json!({
                "type": 2,
                "message": format!("hapx lsp-host: {message}"),
            }),
        );
    }

    fn send_notification(&mut self, method: &str, params: Value) {
        self.send(Message::Notification(Notification::new(
            method.to_string(),
            params,
        )));
    }

    fn send(&mut self, message: Message) {
        // A full outbound queue blocks this connection's session until its
        // writer drains. That is per-connection backpressure: the accept loop,
        // the shared host and every other session keep running.
        if self.outbound.send(Outgoing::Message(message)).is_err() {
            self.close("the connection's outbound queue closed");
        }
    }

    fn cancel_all(&mut self) {
        for pending in self.pending.values() {
            pending.token.cancel();
        }
    }

    fn close(&mut self, reason: &str) {
        if self.phase == Phase::Closed {
            return;
        }
        self.phase = Phase::Closed;
        self.stop.store(true, Ordering::SeqCst);
        self.cancel_all();
        self.pending.clear();
        self.server_requests.clear();
        if self.services.verbose && !reason.is_empty() {
            eprintln!(
                "lsp-host: connection {} closed: {reason}",
                self.connection_id
            );
        }
        if let Some(session_id) = self.shared_session.take() {
            let mut host = self.lock_host();
            if let Err(error) = host.close_session(session_id)
                && self.services.verbose
            {
                eprintln!(
                    "lsp-host: connection {} could not release its session: {}",
                    self.connection_id,
                    error.message()
                );
            }
        }
        let _ = self.outbound.try_send(Outgoing::Close);
    }

    fn lock_host(&self) -> MutexGuard<'_, SharedWorkspaceHost> {
        self.services
            .shared
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

struct View {
    snapshot: SnapshotLease,
    identity: ProjectContextIdentity,
    stamp: ViewStamp,
    targets: Vec<PathBuf>,
}

#[derive(Clone)]
struct ViewStampCheck {
    identity: ProjectContextIdentity,
    stamp: ViewStamp,
}

struct Job {
    id: RequestId,
    token: CancelToken,
    query: Query,
}

enum Query {
    DocumentDiagnostic {
        view: View,
        params: DocumentDiagnosticParams,
    },
    Definition {
        view: View,
        params: GotoDefinitionParams,
    },
    WorkspaceSymbol {
        views: Vec<View>,
        params: WorkspaceSymbolParams,
    },
    WorkspaceDiagnostic {
        views: Vec<View>,
        params: WorkspaceDiagnosticParams,
    },
}

struct JobDone {
    id: RequestId,
    token: CancelToken,
    views: Vec<ViewStampCheck>,
    outcome: JobOutcome,
}

enum JobOutcome {
    Value(JobValue),
    Failed { code: ErrorCode, message: String },
}

enum JobValue {
    Value(Value),
    WorkspaceSymbols(Vec<lsp_types::WorkspaceSymbol>),
    WorkspaceDiagnostics(Vec<lsp_types::WorkspaceDocumentDiagnosticReport>),
}

impl JobValue {
    fn into_json(self) -> Value {
        match self {
            JobValue::Value(value) => value,
            JobValue::WorkspaceSymbols(symbols) => {
                serde_json::to_value(lsp_types::WorkspaceSymbolResponse::Nested(symbols))
                    .unwrap_or(Value::Null)
            }
            JobValue::WorkspaceDiagnostics(reports) => {
                serde_json::to_value(lsp_types::WorkspaceDiagnosticReport { items: reports })
                    .unwrap_or_else(|_| json!({ "items": [] }))
            }
        }
    }
}

fn symbol_path(symbol: &lsp_types::WorkspaceSymbol) -> Option<PathBuf> {
    let uri = match &symbol.location {
        OneOf::Left(location) => &location.uri,
        OneOf::Right(location) => &location.uri,
    };
    arkts_lsp::text::uri_to_path(uri.as_str())
}

fn report_path(report: &lsp_types::WorkspaceDocumentDiagnosticReport) -> Option<PathBuf> {
    let uri = match report {
        lsp_types::WorkspaceDocumentDiagnosticReport::Full(report) => &report.uri,
        lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(report) => &report.uri,
    };
    arkts_lsp::text::uri_to_path(uri.as_str())
}

impl Job {
    fn run(self) -> JobDone {
        let Job { id, token, query } = self;
        let checks: Vec<ViewStampCheck> = match &query {
            Query::DocumentDiagnostic { view, .. } | Query::Definition { view, .. } => {
                vec![ViewStampCheck {
                    identity: view.identity.clone(),
                    stamp: view.stamp,
                }]
            }
            Query::WorkspaceSymbol { views, .. } | Query::WorkspaceDiagnostic { views, .. } => {
                views
                    .iter()
                    .map(|view| ViewStampCheck {
                        identity: view.identity.clone(),
                        stamp: view.stamp,
                    })
                    .collect()
            }
        };
        let outcome = match query {
            Query::DocumentDiagnostic { view, params } => {
                let snapshot = (*view.snapshot).clone().with_cancellation(token.clone());
                let report =
                    routing::pull_document_diagnostics(&snapshot, &params, CheckProfile::Full);
                if token.is_cancelled() || snapshot.cancelled() {
                    return cancelled(id, token, checks);
                }
                match serde_json::to_value(report) {
                    Ok(value) => JobOutcome::Value(JobValue::Value(value)),
                    Err(error) => JobOutcome::Failed {
                        code: ErrorCode::InternalError,
                        message: format!("diagnostic report could not be serialised: {error}"),
                    },
                }
            }
            Query::Definition { view, params } => {
                let snapshot = (*view.snapshot).clone().with_cancellation(token.clone());
                let answer = routing::document_definition(&snapshot, &params);
                if token.is_cancelled() || snapshot.cancelled() {
                    return cancelled(id, token, checks);
                }
                match serde_json::to_value(answer) {
                    Ok(value) => JobOutcome::Value(JobValue::Value(value)),
                    Err(error) => JobOutcome::Failed {
                        code: ErrorCode::InternalError,
                        message: format!("definition result could not be serialised: {error}"),
                    },
                }
            }
            Query::WorkspaceSymbol { views, params } => {
                let mut symbols = Vec::new();
                for view in &views {
                    let snapshot = (*view.snapshot).clone().with_cancellation(token.clone());
                    match workspace_symbol::workspace_symbols(&snapshot, &params.query, false) {
                        Ok(mut found) => {
                            if token.is_cancelled() || snapshot.cancelled() {
                                return cancelled(id, token, checks);
                            }
                            symbols.append(&mut found);
                            if symbols.len() >= MAX_WORKSPACE_SYMBOLS {
                                symbols.truncate(MAX_WORKSPACE_SYMBOLS);
                                break;
                            }
                        }
                        Err(refusal) => {
                            return JobDone {
                                id,
                                token,
                                views: checks,
                                outcome: JobOutcome::Failed {
                                    code: ErrorCode::RequestFailed,
                                    message: refusal.message,
                                },
                            };
                        }
                    }
                }
                JobOutcome::Value(JobValue::WorkspaceSymbols(symbols))
            }
            Query::WorkspaceDiagnostic { views, params } => {
                let mut reports = Vec::new();
                for view in &views {
                    let snapshot = (*view.snapshot).clone().with_cancellation(token.clone());
                    let outcome = routing::workspace_diagnostic_report(
                        &snapshot,
                        &view.targets,
                        &params,
                        CheckProfile::Full,
                    );
                    if outcome.cancelled || token.is_cancelled() || snapshot.cancelled() {
                        return cancelled(id, token, checks);
                    }
                    reports.extend(outcome.reports);
                }
                JobOutcome::Value(JobValue::WorkspaceDiagnostics(reports))
            }
        };
        JobDone {
            id,
            token,
            views: checks,
            outcome,
        }
    }
}

fn cancelled(id: RequestId, token: CancelToken, views: Vec<ViewStampCheck>) -> JobDone {
    JobDone {
        id,
        token,
        views,
        outcome: JobOutcome::Failed {
            code: ErrorCode::RequestCanceled,
            message: "request cancelled".to_string(),
        },
    }
}
