// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Client connection, initialize, and the main broker event loop.
//!
//! The broker is the multi-root server visible to the client. Each
//! `ace-server` backend receives an `initialize` request containing exactly
//! one HarmonyOS project root. All client and backend readers feed a single
//! broker event channel; the main loop is the only state mutator.
//!
//! Initialization is atomic: discovery, toolchain resolution, backend
//! startup, and every backend initialize response must all succeed or the
//! broker replies with a framed error and shuts every started child down.
//! After initialization, one backend crash marks only its project
//! unavailable; the other sessions keep running.
//!
//! All hapx logging and backend diagnostics go to stderr; stdout is reserved
//! exclusively for framed LSP messages.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::Display,
    io::Write as _,
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use arkts_lsp::server::{TraceLevel, commands, read_message};
use crossbeam_channel::bounded;
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};

use crate::{
    context::Context,
    lsp::{
        BackendSpawner, BrokerEvent, ProjectId, ProjectResolution, ProjectResolver,
        ResolvedProject, admission, aggregate, backend, discovery, ids, initialize, native, router,
        uri,
    },
    toolchain::ToolchainStore,
};
use std::sync::Arc;

#[cfg(debug_assertions)]
use arkts_lsp::trace::{Boundary, Correlation, Direction, Outcome, record};

/// Cap on how long any single protocol handshake may take.
const INIT_TIMEOUT: Duration = Duration::from_secs(60);
/// Time to wait for a backend to leave after the `exit` notification.
const EXIT_TIMEOUT: Duration = Duration::from_secs(5);

/// The multi-project broker serving one client connection.
pub struct LspServer {
    client: Connection,
    resolver: Box<dyn ProjectResolver>,
    spawner: Box<dyn BackendSpawner>,
    verbose: bool,
    /// This session's admission budgets and meters.
    admission: admission::BrokerAdmission,
    /// The debug-build protocol trace, when this session records one.
    #[cfg(debug_assertions)]
    trace: Option<Arc<crate::lsp::trace::BrokerTrace>>,
}

impl LspServer {
    /// Create a broker around `client` using `resolver` for discovery and
    /// `spawner` for backends. Tests pass in-memory connections, a recorded
    /// resolver, and [`crate::lsp::backend::mock::MockBackendSpawner`].
    pub fn new(
        client: Connection,
        resolver: impl ProjectResolver + 'static,
        spawner: impl BackendSpawner + 'static,
        verbose: bool,
    ) -> Self {
        Self {
            client,
            resolver: Box::new(resolver),
            spawner: Box::new(spawner),
            verbose,
            admission: admission::BrokerAdmission::default(),
            #[cfg(debug_assertions)]
            trace: None,
        }
    }

    /// Use explicit admission budgets and a shared [`admission::AdmissionReport`].
    ///
    /// Production keeps the defaults (see [`admission::INGRESS_BUDGET`] and
    /// [`admission::BACKEND_STDIN_BUDGET`]); a hermetic test shrinks the budgets
    /// and reads the meter of the same report it passed in, so the retention
    /// bound is verified with deterministic counters.
    pub fn with_admission(mut self, admission: admission::BrokerAdmission) -> Self {
        self.admission = admission;
        self
    }

    /// Record through `trace` for the life of this session (debug builds
    /// only).
    ///
    /// The caller owns the path policy and the session handle: `hapx serve
    /// lsp` starts the recorder from its own log directory and shuts it down
    /// after the transport is done, and a hermetic test starts one below a
    /// temporary directory. Starting never fails — an unusable root disables
    /// the recorder with one stderr line and the broker keeps serving.
    #[cfg(debug_assertions)]
    pub fn with_trace(mut self, trace: Arc<crate::lsp::trace::BrokerTrace>) -> Self {
        self.trace = Some(trace);
        self
    }

    /// Run the broker until shutdown, `exit`, client EOF, or fatal failure.
    pub fn run(self) -> Result<()> {
        // All client and backend readers feed one bounded ingress queue. The
        // readers block when it is full (backpressure to the client and to the
        // backends), which is what bounds the broker's retained memory; the
        // state thread below only ever receives from it.
        let ingress = self
            .admission
            .report
            .ingress_meter(self.admission.budgets.ingress);
        let (broker_tx, broker_rx) = admission::mailbox(
            self.admission.budgets.ingress,
            ingress,
            admission::retained_event_bytes,
        );
        let client_rx = self.client.receiver.clone();
        let client_reader_tx = broker_tx.clone();
        #[cfg(debug_assertions)]
        let trace = self.trace.clone();
        std::thread::Builder::new()
            .name("hapx-lsp-client-reader".to_owned())
            .spawn(move || {
                while let Ok(message) = client_rx.recv() {
                    if client_reader_tx.send(BrokerEvent::Client(message)).is_err() {
                        break;
                    }
                }
                // Recorded before the broker is told the client is gone, so the
                // end of the client stream is part of the trace rather than a
                // race with the session shutting the recorder down.
                #[cfg(debug_assertions)]
                if let Some(trace) = &trace {
                    trace
                        .common()
                        .record(record::stream_closed(Boundary::Client, "eof"));
                }
                let _ = client_reader_tx.send(BrokerEvent::ClientClosed);
            })
            .context("failed to spawn the client reader thread")?;

        let (init_id, init_params, mut buffered) = self.initialize_handshake(&broker_rx)?;

        let resolution = match self
            .resolver
            .resolve(&init_params, &std::env::current_dir()?)
        {
            Ok(resolution) => resolution,
            Err(error) => {
                self.reply_error(&init_id, &format!("{error:#}"), ErrorCode::InternalError);
                return Err(error);
            }
        };
        let coverage_notice = resolution.coverage_notice;

        #[cfg(debug_assertions)]
        if let Some(trace) = &self.trace {
            // Every project the broker serves gets its own trace directory,
            // named after the project root and isolated by its path hash.
            trace.register(&resolution.projects);
        }

        let mut broker = Broker {
            client_sender: self.client.sender.clone(),
            sessions: HashMap::new(),
            roots: Vec::new(),
            id_map: ids::IdMap::new(),
            command_owners: HashMap::new(),
            trace_level: None,
            client_initialized: false,
            #[cfg(debug_assertions)]
            trace: self.trace.clone(),
        };

        let mut init_requests = Vec::with_capacity(resolution.projects.len());
        for (index, resolved_project) in resolution.projects.into_iter().enumerate() {
            let project_id = ProjectId(index);
            let rewritten = initialize::rewritten_initialize(
                &init_params,
                &resolved_project.project,
                &resolved_project.toolchain,
            );
            init_requests.push((
                project_id,
                RequestId::from(format!("hapx/init/{index}")),
                rewritten,
            ));

            let plan = backend::BackendPlan {
                project: project_id,
                root: resolved_project.root.clone(),
                program: resolved_project.toolchain.node(),
                entry: resolved_project.server_entry.clone(),
                extra_args: backend::dev_eco_args(
                    &resolved_project.root,
                    &resolved_project.toolchain.sdk_platform_dir(),
                ),
                env: Vec::new(),
                toolchain_name: resolved_project.toolchain.name.clone(),
                stdin_budget: self.admission.budgets.backend_stdin,
                admission: Arc::clone(&self.admission.report),
            };
            self.verbose_plan(&plan);
            let connection = match self.spawner.spawn(&plan, broker_tx.clone()) {
                Ok(connection) => connection,
                Err(error) => {
                    broker.kill_all();
                    self.reply_error(&init_id, &format!("{error:#}"), ErrorCode::InternalError);
                    return Err(error);
                }
            };
            broker.sessions.insert(
                project_id,
                Session {
                    project: resolved_project.project,
                    connection,
                    alive: true,
                },
            );
            broker.roots.push(resolved_project.root);
        }
        broker.roots.sort();

        for (project_id, backend_id, rewritten) in &init_requests {
            let message = Message::Request(Request::new(
                backend_id.clone(),
                "initialize".to_owned(),
                rewritten.clone(),
            ));
            #[cfg(debug_assertions)]
            let payload = record::wire(&message);
            let session = broker.sessions.get_mut(project_id).expect("session exists");
            let send_result = session.connection.stdin.send(message);
            #[cfg(debug_assertions)]
            let sent = send_result.is_ok();
            if let Err(error) = send_result {
                broker.kill_all();
                self.reply_error(&init_id, &format!("{error:#}"), ErrorCode::InternalError);
                return Err(error.into());
            }
            // One rewritten request per project: the client's `initialize` id
            // and the id the backend sees are recorded together.
            #[cfg(debug_assertions)]
            record_backend_send(
                broker.trace.as_ref(),
                *project_id,
                &payload,
                Some(&init_id),
                Some(backend_id),
                sent,
            );
        }

        let mut init_results = vec![None; init_requests.len()];
        let deadline = Instant::now() + INIT_TIMEOUT;
        while init_results.iter().any(Option::is_none) {
            let event = match recv_bounded(&broker_rx, deadline) {
                Ok(event) => event,
                Err(error) => {
                    broker.kill_all();
                    self.reply_error(&init_id, &format!("{error:#}"), ErrorCode::InternalError);
                    return Err(error);
                }
            };
            match event {
                BrokerEvent::Client(message) => buffered.push_back(BrokerEvent::Client(message)),
                BrokerEvent::Backend {
                    project,
                    message: Message::Response(response),
                } => {
                    let Some(project_id) = init_requests.iter().position(|(pid, backend_id, _)| {
                        *pid == project && *backend_id == response.id
                    }) else {
                        continue;
                    };
                    match response.response_result {
                        Ok(result) => {
                            init_results[project_id] = Some(result);
                        }
                        Err(error) => {
                            broker.kill_all();
                            self.reply_error(
                                &init_id,
                                &format!("backend initialize failed: {}", error.message),
                                ErrorCode::InternalError,
                            );
                            return Err(anyhow::anyhow!("backend initialize failed"));
                        }
                    }
                }
                BrokerEvent::BackendStreamClosed { project }
                    if init_results.get(project.0).is_some_and(Option::is_none) =>
                {
                    broker.kill_all();
                    self.reply_error(
                        &init_id,
                        &format!(
                            "backend for project {} closed stdout before initialize",
                            project.0
                        ),
                        ErrorCode::InternalError,
                    );
                    return Err(anyhow::anyhow!(
                        "backend stdout closed during initialization"
                    ));
                }
                BrokerEvent::ClientClosed => {
                    broker.kill_all();
                    self.reply_error(
                        &init_id,
                        "client closed before the broker finished initializing",
                        ErrorCode::InternalError,
                    );
                    return Err(anyhow::anyhow!("client closed during initialization"));
                }
                event @ (BrokerEvent::Backend { .. }
                | BrokerEvent::BackendStreamClosed { .. }
                | BrokerEvent::BackendExited { .. }) => buffered.push_back(event),
            }
        }

        let mut results = Vec::with_capacity(init_results.len());
        for result in init_results {
            results.push(result.expect("all backends responded"));
        }
        broker.command_owners = collect_command_owners(&results);
        let merged = match initialize::merged_initialize_result(&results, env!("CARGO_PKG_VERSION"))
        {
            Ok(merged) => merged,
            Err(error) => {
                broker.kill_all();
                self.reply_error(&init_id, &format!("{error:#}"), ErrorCode::InternalError);
                return Err(error);
            }
        };
        self.reply(&init_id, merged);

        // A partial discovery still serves every readable project, so the
        // handshake succeeds. The client must not read the merged capabilities
        // and the broadcast answers as a whole-workspace enumeration though:
        // send the bound once, in the same channel the native server uses
        // A truncated search never reaches this point; it fails
        // the handshake instead.
        if let Some(notice) = coverage_notice {
            self.send_to_client(
                Message::Notification(Notification::new(
                    "window/logMessage".to_owned(),
                    json!({ "type": 2, "message": notice }),
                )),
                Attribution::Common,
                None,
                None,
                #[cfg(debug_assertions)]
                None,
            );
        }

        // Main event loop. `deadline` bounds how long the broker waits for a
        // slow `shutdown` (and then for the client's `exit` notification) so
        // an unresponsive backend cannot stall the session forever.
        let mut pending_shutdown: Option<RequestId> = None;
        let mut deadline: Option<Instant> = None;

        loop {
            let timeout =
                deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
            let event = match buffered.pop_front() {
                Some(event) => event,
                None => match timeout {
                    Some(duration) if duration.is_zero() => break,
                    Some(duration) => match broker_rx.recv_timeout(duration) {
                        Ok(event) => event,
                        Err(_) => break,
                    },
                    None => match broker_rx.recv() {
                        Ok(event) => event,
                        Err(_) => break,
                    },
                },
            };

            match event {
                BrokerEvent::Client(message) => {
                    if self.handle_client(
                        &mut broker,
                        message,
                        &mut pending_shutdown,
                        &mut deadline,
                    )? {
                        break;
                    }
                }
                BrokerEvent::Backend { project, message } => self.handle_backend(
                    &mut broker,
                    project,
                    message,
                    &mut pending_shutdown,
                    &mut deadline,
                )?,
                BrokerEvent::BackendStreamClosed { project } => {
                    self.handle_backend_exit(&mut broker, project, -1)?
                }
                BrokerEvent::BackendExited { project, code } => {
                    self.handle_backend_exit(&mut broker, project, code)?
                }
                BrokerEvent::ClientClosed => break,
            }
        }

        broker.finalize(pending_shutdown, &broker_rx);
        Ok(())
    }

    fn initialize_handshake(
        &self,
        broker_rx: &admission::MailboxReceiver<BrokerEvent>,
    ) -> Result<(RequestId, Value, VecDeque<BrokerEvent>)> {
        let deadline = Instant::now() + INIT_TIMEOUT;
        let mut buffered = VecDeque::new();
        loop {
            match recv_bounded(broker_rx, deadline)? {
                BrokerEvent::Client(Message::Request(request))
                    if request.method == "initialize" =>
                {
                    // The handshake happens before any project exists, so the
                    // message that starts it belongs to the session-common
                    // directory rather than to a project.
                    #[cfg(debug_assertions)]
                    if let Some(trace) = &self.trace {
                        trace.common().record(record::message(
                            Direction::ClientToServer,
                            Boundary::Client,
                            &record::wire(&request),
                        ));
                    }
                    return Ok((request.id, request.params, buffered));
                }
                BrokerEvent::Client(message) => buffered.push_back(BrokerEvent::Client(message)),
                BrokerEvent::ClientClosed => {
                    anyhow::bail!("client closed before sending initialize")
                }
                BrokerEvent::Backend { .. }
                | BrokerEvent::BackendStreamClosed { .. }
                | BrokerEvent::BackendExited { .. } => {
                    anyhow::bail!("backend event before initialization")
                }
            }
        }
    }

    fn handle_client(
        &self,
        broker: &mut Broker,
        message: Message,
        pending_shutdown: &mut Option<RequestId>,
        deadline: &mut Option<Instant>,
    ) -> Result<bool> {
        #[cfg(debug_assertions)]
        self.trace_client_observed(broker, &message);
        let exit_seen = match message {
            Message::Request(request) => {
                self.on_client_request(broker, request, pending_shutdown, deadline)?
            }
            Message::Notification(notification) => {
                self.on_client_notification(broker, notification)
            }
            Message::Response(response) => {
                if let Some((project, backend_id)) = broker.id_map.inbound_response(&response.id) {
                    let message = Message::Response(Response {
                        id: backend_id,
                        response_result: response.response_result,
                    });
                    #[cfg(debug_assertions)]
                    let payload = record::wire(&message);
                    // The answer a backend is waiting for is a message like any
                    // other: it goes through the same admission policy, so a
                    // full mailbox terminates the unresponsive backend instead
                    // of swallowing the answer.
                    let sent = self.try_write_to_backend(broker, project, message);
                    #[cfg(not(debug_assertions))]
                    let _ = sent;
                    #[cfg(debug_assertions)]
                    record_backend_send(
                        broker.trace.as_ref(),
                        project,
                        &payload,
                        Some(&response.id),
                        None,
                        sent,
                    );
                }
                false
            }
        };
        if exit_seen {
            deadline.get_or_insert(Instant::now() + EXIT_TIMEOUT);
        }
        Ok(exit_seen)
    }

    fn on_client_request(
        &self,
        broker: &mut Broker,
        request: Request,
        pending_shutdown: &mut Option<RequestId>,
        deadline: &mut Option<Instant>,
    ) -> Result<bool> {
        if request.method == "initialize" {
            self.reply_error(
                &request.id,
                "the broker is already initialized",
                ErrorCode::InvalidRequest,
            );
            return Ok(false);
        }
        if request.method == "workspace/executeCommand" {
            self.on_execute_command(broker, request);
            return Ok(false);
        }
        match router::route(&request.method) {
            router::RoutePolicy::Lifecycle => {
                self.reply_error(
                    &request.id,
                    "unexpected lifecycle request",
                    ErrorCode::MethodNotFound,
                );
                Ok(false)
            }
            router::RoutePolicy::BrokerHandled => {
                self.reply_error(
                    &request.id,
                    "unsupported broker-handled request",
                    ErrorCode::MethodNotFound,
                );
                Ok(false)
            }
            router::RoutePolicy::Unsupported => {
                self.reply_error(
                    &request.id,
                    &format!("unsupported method `{}`", request.method),
                    ErrorCode::MethodNotFound,
                );
                Ok(false)
            }
            router::RoutePolicy::Documents { .. } => {
                self.reply_error(
                    &request.id,
                    "this method is a notification",
                    ErrorCode::MethodNotFound,
                );
                Ok(false)
            }
            router::RoutePolicy::Document { uri_pointer } => {
                let owner = self.owner_of(broker, &request.params, uri_pointer);
                let Some(project) = owner else {
                    self.reply_error(
                        &request.id,
                        &self.unowned_message(broker),
                        ErrorCode::InvalidParams,
                    );
                    return Ok(false);
                };
                if !broker
                    .sessions
                    .get(&project)
                    .is_some_and(|session| session.alive)
                {
                    self.reply_error(
                        &request.id,
                        &format!("backend for project {} is not running", project.0),
                        ErrorCode::InternalError,
                    );
                    return Ok(false);
                }
                let backend_ids = broker.id_map.register(
                    request.id.clone(),
                    &request.method,
                    vec![project],
                    None,
                );
                track_partial_result(broker, &request.id, &request.params);
                let (_, backend_id) = &backend_ids[0];
                self.send_to_backend(
                    broker,
                    project,
                    Message::Request(Request::new(
                        backend_id.clone(),
                        request.method,
                        request.params,
                    )),
                );
                Ok(false)
            }
            router::RoutePolicy::Broadcast(aggregation) => {
                if request.method == "shutdown" {
                    *pending_shutdown = Some(request.id.clone());
                    // Bound how long the broker waits for every backend to
                    // answer `shutdown` before finalizing anyway.
                    deadline.get_or_insert(Instant::now() + EXIT_TIMEOUT);
                }
                let targets = alive_projects(broker);
                if targets.is_empty() {
                    self.reply(&request.id, empty_broadcast_result(aggregation));
                    return Ok(false);
                }
                let backend_ids = broker.id_map.register(
                    request.id.clone(),
                    &request.method,
                    targets,
                    Some(aggregation),
                );
                track_partial_result(broker, &request.id, &request.params);
                for (project, backend_id) in backend_ids {
                    self.send_to_backend(
                        broker,
                        project,
                        Message::Request(Request::new(
                            backend_id,
                            request.method.clone(),
                            request.params.clone(),
                        )),
                    );
                }
                Ok(false)
            }
        }
    }

    fn on_execute_command(&self, broker: &mut Broker, request: Request) {
        let params: lsp_types::ExecuteCommandParams =
            match serde_json::from_value(request.params.clone()) {
                Ok(params) => params,
                Err(error) => {
                    self.reply_error(
                        &request.id,
                        &format!("invalid `workspace/executeCommand` params: {error}"),
                        ErrorCode::InvalidParams,
                    );
                    return;
                }
            };
        let command = params.command;
        let owners = broker
            .command_owners
            .get(&command)
            .into_iter()
            .flatten()
            .copied()
            .filter(|project| {
                broker
                    .sessions
                    .get(project)
                    .is_some_and(|session| session.alive)
            })
            .collect::<Vec<_>>();
        let project = match owners.as_slice() {
            [] => {
                self.reply_error(
                    &request.id,
                    &format!("no running backend registered command `{command}`"),
                    ErrorCode::InvalidParams,
                );
                return;
            }
            _ if command == commands::RELOAD_PROJECT => {
                match commands::parse_reload_project_arguments(&params.arguments) {
                    Ok(arguments) => match arguments.uri.as_deref() {
                        // The URI is an explicit owner claim: it must name a
                        // project, and that project must be one of the
                        // backends that registered the command. A sole owner
                        // does not make a mismatched claim routable.
                        Some(uri) => match reload_command_owner(broker, uri) {
                            Some(project) if owners.contains(&project) => project,
                            Some(_) => {
                                self.reply_error(
                                    &request.id,
                                    &format!(
                                        "command `{command}` is not registered by the project owning `{uri}`"
                                    ),
                                    ErrorCode::InvalidParams,
                                );
                                return;
                            }
                            None => {
                                self.reply_error(
                                    &request.id,
                                    &format!(
                                        "argument `uri` = `{uri}` does not belong to any project"
                                    ),
                                    ErrorCode::InvalidParams,
                                );
                                return;
                            }
                        },
                        None if owners.len() == 1 => owners[0],
                        None => {
                            self.reply_error(
                                &request.id,
                                &format!(
                                    "command `{command}` is registered by multiple projects and requires `arguments[0].uri` to select one"
                                ),
                                ErrorCode::InvalidParams,
                            );
                            return;
                        }
                    },
                    Err(error) => {
                        self.reply_error(&request.id, error.message(), ErrorCode::InvalidParams);
                        return;
                    }
                }
            }
            [project] => *project,
            _ => match command_owner_from_arguments(broker, &request.params, &owners) {
                Some(project) => project,
                None => {
                    self.reply_error(
                        &request.id,
                        &format!(
                            "command `{command}` is registered by multiple projects and its arguments contain no owning file URI"
                        ),
                        ErrorCode::InvalidParams,
                    );
                    return;
                }
            },
        };

        let backend_ids = broker
            .id_map
            .register(request.id, &request.method, vec![project], None);
        let (_, backend_id) = &backend_ids[0];
        self.send_to_backend(
            broker,
            project,
            Message::Request(Request::new(
                backend_id.clone(),
                request.method,
                request.params,
            )),
        );
    }

    fn on_client_notification(&self, broker: &mut Broker, notification: Notification) -> bool {
        match notification.method.as_str() {
            "exit" => return true,
            "initialized" => {
                broker.client_initialized = true;
                for project in alive_projects(broker) {
                    self.send_to_backend(
                        broker,
                        project,
                        Message::Notification(notification.clone()),
                    );
                }
                // A level sent between initialize and initialized was stored,
                // not forwarded into a session whose handshake was unfinished.
                // Replay it now that every backend has its initialized.
                if let Some(level) = broker.trace_level.and_then(TraceLevel::wire_value) {
                    self.broadcast_trace_level(broker, level);
                }
                return false;
            }
            "$/cancelRequest" => {
                self.handle_cancel(broker, &notification);
                return false;
            }
            // Progress cancellation names the token the client saw. Resolving
            // it without consuming the mapping keeps the token's identity
            // alive for the reports the backend may still send.
            "window/workDoneProgress/cancel" => {
                self.handle_progress_cancel(broker, &notification);
                return false;
            }
            // The client's standard trace level. The broker has
            // one client session and one backend LSP session per project, so
            // the level is validated once here and forwarded to every running
            // backend: each backend keeps its own policy, and a change can
            // therefore never let one project's trace state bleed into
            // another's. An invalid value is ignored with the same bounded
            // warning the native server sends, and nothing is forwarded.
            "$/setTrace" => {
                self.handle_set_trace(broker, notification);
                return false;
            }
            // Dynamic workspace changes are deferred until routing and cleanup
            // are stable; the broker never forwards them. It advertises
            // `changeNotifications: false`, so a compliant client does not send
            // this; one that does gets a standard, actionable notice instead of
            // a silent drop.
            "workspace/didChangeWorkspaceFolders" => {
                self.verbose_detail(
                    "workspace/didChangeWorkspaceFolders is not yet supported; ignoring",
                );
                self.send_to_client(
                    Message::Notification(Notification::new(
                        "window/logMessage".to_owned(),
                        json!({
                            "type": 2,
                            "message": "workspace/didChangeWorkspaceFolders is not supported by the DevEco broker; restart `hapx serve lsp` so the new folders are discovered",
                        }),
                    )),
                    Attribution::Common,
                    None,
                    None,
                    #[cfg(debug_assertions)]
                    None,
                );
                return false;
            }
            _ => {}
        }

        let forwarded = match router::route(&notification.method) {
            router::RoutePolicy::Document { uri_pointer } => {
                match self.owner_of(broker, &notification.params, uri_pointer) {
                    Some(project) => {
                        self.send_to_backend(broker, project, Message::Notification(notification));
                        true
                    }
                    None => {
                        self.verbose_detail(format!(
                            "notification `{}` for an unowned URI was dropped",
                            notification.method
                        ));
                        false
                    }
                }
            }
            router::RoutePolicy::Documents { uri_pointers } => {
                self.partition_watched_files(broker, &notification, uri_pointers);
                true
            }
            router::RoutePolicy::Broadcast(_) => {
                for project in alive_projects(broker) {
                    self.send_to_backend(
                        broker,
                        project,
                        Message::Notification(notification.clone()),
                    );
                }
                true
            }
            router::RoutePolicy::Lifecycle
            | router::RoutePolicy::BrokerHandled
            | router::RoutePolicy::Unsupported => {
                self.verbose_detail(format!(
                    "notification `{}` was dropped by the broker",
                    notification.method
                ));
                false
            }
        };
        let _ = forwarded;
        false
    }

    /// Validate, remember and fan out the client's `$/setTrace`.
    ///
    /// The broker is a second LSP server on the same protocol, so it accepts
    /// exactly the values the native server accepts ([`TraceLevel`]) instead of
    /// forwarding an unchecked payload. A valid notification updates the
    /// broker's last level; once the client has sent `initialized` it is also
    /// sent to each alive project's own backend session, and a dead project
    /// receives nothing, exactly like every other broadcast. Before
    /// `initialized`, the level is only stored: the `initialized` arm replays it
    /// after every backend handshake. This broker spawns all backends during
    /// `initialize` and has no later backend-start path, so that replay covers
    /// every backend this session will ever have.
    fn handle_set_trace(&self, broker: &mut Broker, notification: Notification) {
        let level = match TraceLevel::from_params(&notification.params) {
            Ok(level) => level,
            Err(error) => {
                self.send_to_client(
                    Message::Notification(Notification::new(
                        "window/logMessage".to_owned(),
                        json!({ "type": 2, "message": error.notice() }),
                    )),
                    Attribution::Common,
                    None,
                    None,
                    #[cfg(debug_assertions)]
                    None,
                );
                return;
            }
        };
        broker.trace_level = Some(level);
        // Before `initialized` the backend sessions are not ready to consume
        // notifications; the value is replayed by the initialized arm.
        if broker.client_initialized {
            let Some(value) = level.wire_value() else {
                return;
            };
            self.broadcast_trace_level(broker, value);
        }
    }

    /// Send one `$/setTrace` with `value` to every alive backend session.
    ///
    /// One helper for the immediate path and the post-handshake replay, so the
    /// two cannot spell the notification differently.
    fn broadcast_trace_level(&self, broker: &mut Broker, value: &'static str) {
        for project in alive_projects(broker) {
            self.send_to_backend(
                broker,
                project,
                Message::Notification(Notification::new(
                    "$/setTrace".to_owned(),
                    json!({ "value": value }),
                )),
            );
        }
    }

    fn handle_cancel(&self, broker: &mut Broker, notification: &Notification) {
        let Some(client_id) = request_id_from_value(notification.params.get("id")) else {
            return;
        };
        if let Some((project, backend_id)) = broker.id_map.inbound_response(&client_id) {
            let cancel = Message::Notification(Notification::new(
                "$/cancelRequest".to_owned(),
                json!({ "id": backend_id }),
            ));
            self.send_to_backend(broker, project, cancel);
            return;
        }
        let targets = broker.id_map.cancel_targets(&client_id);
        if !targets.is_empty() {
            broker.id_map.mark_cancelled(&client_id);
            for (project, backend_id) in targets {
                let cancel = Message::Notification(Notification::new(
                    "$/cancelRequest".to_owned(),
                    json!({ "id": backend_id }),
                ));
                self.send_to_backend(broker, project, cancel);
            }
            return;
        }
        // A cancel may also reference a progress token the broker mapped.
        // Resolving it does not consume the mapping: the backend may still
        // report on the same token, and those reports must keep the identity
        // the client already knows.
        if let Some(id_value) = notification.params.get("id")
            && let Some((project, original)) = broker.id_map.resolve_token(id_value)
        {
            let cancel = Message::Notification(Notification::new(
                "window/workDoneProgress/cancel".to_owned(),
                json!({ "token": original }),
            ));
            self.send_to_backend(broker, project, cancel);
        }
    }

    /// Route the client's `window/workDoneProgress/cancel` to the backend that
    /// owns the token, restoring the backend's original token.
    ///
    /// An unknown token is not a protocol error: a work-done stream that
    /// already ended has no backend to cancel.
    fn handle_progress_cancel(&self, broker: &mut Broker, notification: &Notification) {
        let Some(token) = notification.params.get("token") else {
            return;
        };
        let Some((project, original)) = broker.id_map.resolve_token(token) else {
            self.verbose_detail("a progress cancel for an unknown token was dropped");
            return;
        };
        self.send_to_backend(
            broker,
            project,
            Message::Notification(Notification::new(
                "window/workDoneProgress/cancel".to_owned(),
                json!({ "token": original }),
            )),
        );
    }

    fn handle_backend(
        &self,
        broker: &mut Broker,
        project: ProjectId,
        message: Message,
        pending_shutdown: &mut Option<RequestId>,
        deadline: &mut Option<Instant>,
    ) -> Result<()> {
        #[cfg(debug_assertions)]
        self.trace_backend_observed(project, &message);
        match message {
            Message::Request(request) => {
                let backend_id = request.id.clone();
                let client_id = broker.id_map.inbound_request(project, backend_id.clone());
                let message = Message::Request(Request::new(
                    client_id.clone(),
                    request.method,
                    request.params,
                ));
                self.send_to_client(
                    message,
                    Attribution::Project(project),
                    Some(&client_id),
                    Some(&backend_id),
                    #[cfg(debug_assertions)]
                    None,
                );
            }
            Message::Response(response) => {
                let response_id = response.id.clone();
                match broker
                    .id_map
                    .backend_response(project, &response_id, response)
                {
                    ids::ResponseOutcome::Unknown => {
                        self.verbose_detail(format!("stale response from project {}", project.0));
                    }
                    ids::ResponseOutcome::StillPending => {}
                    ids::ResponseOutcome::Relay {
                        client_id,
                        response,
                    } => {
                        let Response {
                            id: _,
                            response_result,
                        } = response;
                        let message = Message::Response(Response {
                            id: client_id.clone(),
                            response_result,
                        });
                        self.send_to_client(
                            message,
                            Attribution::Project(project),
                            Some(&client_id),
                            Some(&response_id),
                            #[cfg(debug_assertions)]
                            None,
                        );
                    }
                    ids::ResponseOutcome::Complete {
                        client_id,
                        aggregation,
                        responses,
                    } => {
                        let finished_shutdown = pending_shutdown.as_ref() == Some(&client_id);
                        if finished_shutdown {
                            *pending_shutdown = None;
                            *deadline = Some(Instant::now() + EXIT_TIMEOUT);
                        }
                        let result = match aggregation {
                            router::Aggregation::AwaitAll => Value::Null,
                            router::Aggregation::First => {
                                responses.first().cloned().unwrap_or(Value::Null)
                            }
                            router::Aggregation::Concat => {
                                Value::Array(aggregate::concat_dedupe(&responses))
                            }
                            router::Aggregation::MergeWorkspaceDiagnostics => {
                                aggregate::merge_workspace_diagnostics(&responses)
                            }
                            router::Aggregation::MergeEdits => {
                                match aggregate::merge_workspace_edits(&responses) {
                                    Ok(result) => result,
                                    Err(error) => {
                                        self.reply_error(
                                            &client_id,
                                            &format!("{error:#}"),
                                            ErrorCode::InternalError,
                                        );
                                        return Ok(());
                                    }
                                }
                            }
                        };
                        self.reply(&client_id, result);
                    }
                    ids::ResponseOutcome::Failed { client_id, message } => {
                        self.reply_error(&client_id, &message, ErrorCode::InternalError);
                    }
                }
            }
            Message::Notification(notification) => {
                let Some(notification) = standard_backend_notification(notification) else {
                    return Ok(());
                };
                let notification = if notification.method == "$/progress" {
                    rewrite_progress_token(broker, project, notification)
                } else {
                    notification
                };
                // The token the client sees is the one the broker namespaced,
                // so a progress notification is recorded with both the project
                // and the rewritten token.
                #[cfg(debug_assertions)]
                let token = notification.params.get("token").cloned();
                let message = Message::Notification(notification);
                self.send_to_client(
                    message,
                    Attribution::Project(project),
                    None,
                    None,
                    #[cfg(debug_assertions)]
                    token,
                );
            }
        }
        Ok(())
    }

    fn handle_backend_exit(
        &self,
        broker: &mut Broker,
        project: ProjectId,
        code: i32,
    ) -> Result<()> {
        let root = {
            let Some(session) = broker.sessions.get_mut(&project) else {
                return Ok(());
            };
            if !session.alive {
                return Ok(());
            }
            session.alive = false;
            session.project.root.display().to_string()
        };
        self.stop_backend(
            broker,
            project,
            format!("backend for project {root} exited (code {code})"),
        );
        Ok(())
    }

    /// End one backend session: fail every pending client request that needs
    /// it, kill and reap its process, and tell the client why.
    ///
    /// Shared by a backend that exited on its own and one the broker
    /// terminated for not reading its stdin, so both leave the same trace and
    /// release the same resources.
    fn stop_backend(&self, broker: &mut Broker, project: ProjectId, message: String) {
        for failed in broker.id_map.project_exited(project) {
            self.reply_error(
                &failed.client_id,
                &format!("{} failed: {}", failed.method, failed.message),
                ErrorCode::InternalError,
            );
        }
        if let Some(session) = broker.sessions.get_mut(&project)
            && let Some(process) = session.connection.process.take()
        {
            process.kill();
            process.join_reaper();
        }
        self.verbose_detail(&message);
        self.send_to_client(
            Message::Notification(Notification::new(
                "window/showMessage".to_owned(),
                json!({ "type": 1, "message": message }),
            )),
            Attribution::Project(project),
            None,
            None,
            #[cfg(debug_assertions)]
            None,
        );
    }

    fn partition_watched_files(
        &self,
        broker: &mut Broker,
        notification: &Notification,
        uri_pointers: &[&str],
    ) {
        let changes = notification
            .params
            .get("changes")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut owned_uris: HashMap<String, ProjectId> = HashMap::new();
        for change_uri in router::document_uris(&notification.params, uri_pointers) {
            if let Ok(path) = uri::uri_to_path(&change_uri)
                && let Some(project) = uri::owner_index(&broker.roots, &path).map(ProjectId)
            {
                owned_uris.insert(change_uri, project);
            }
        }
        let mut grouped: HashMap<ProjectId, Vec<Value>> = HashMap::new();
        for change in changes {
            let Some(change_uri) = change.get("uri").and_then(Value::as_str) else {
                continue;
            };
            if let Some(project) = owned_uris.get(change_uri) {
                grouped.entry(*project).or_default().push(change);
            }
        }
        for (project, changes) in grouped {
            let params = json!({ "changes": changes });
            self.send_to_backend(
                broker,
                project,
                Message::Notification(Notification::new(notification.method.clone(), params)),
            );
        }
    }

    fn owner_of(&self, broker: &Broker, params: &Value, uri_pointer: &str) -> Option<ProjectId> {
        let uri = router::document_uri(params, uri_pointer)?;
        let path = uri::uri_to_path(&uri).ok()?;
        uri::owner_index(&broker.roots, &path).map(ProjectId)
    }

    fn unowned_message(&self, broker: &Broker) -> String {
        let roots = broker
            .roots
            .iter()
            .map(|root| root.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        format!("URI does not belong to a known project root ({roots})")
    }

    /// Send `message` to the client, recording the send when tracing is on.
    ///
    /// `attribution`, the two request ids and the token are the routing facts
    /// the debug-build trace records. A release build has no recorder: it
    /// discards them rather than threading a second call path through every
    /// send site, and the recorder's own call sites do not exist there.
    fn send_to_client(
        &self,
        message: Message,
        attribution: Attribution,
        client_id: Option<&RequestId>,
        backend_id: Option<&RequestId>,
        #[cfg(debug_assertions)] token: Option<Value>,
    ) {
        #[cfg(debug_assertions)]
        let payload = record::wire(&message);
        let sent = self.client.sender.send(message).is_ok();
        #[cfg(not(debug_assertions))]
        let _ = (attribution, client_id, backend_id, sent);
        #[cfg(debug_assertions)]
        record_client_send(
            self.trace.as_ref(),
            attribution,
            &payload,
            client_id,
            backend_id,
            token,
            sent,
        );
    }

    /// Record a message the client sent, in the directory of the project that
    /// owns it (or the session-common one).
    #[cfg(debug_assertions)]
    fn trace_client_observed(&self, broker: &Broker, message: &Message) {
        let Some(trace) = self.trace.as_ref() else {
            return;
        };
        let (project, correlation) = self.attribution(broker, message);
        let mut fields = record::message(
            Direction::ClientToServer,
            Boundary::Client,
            &record::wire(message),
        );
        put_correlation(&mut fields, correlation);
        trace.sink(project).record(fields);
    }

    /// Record a message one backend sent.
    #[cfg(debug_assertions)]
    fn trace_backend_observed(&self, project: ProjectId, message: &Message) {
        let Some(trace) = self.trace.as_ref() else {
            return;
        };
        let mut fields = record::message(
            Direction::ServerToClient,
            Boundary::Backend,
            &record::wire(message),
        );
        let correlation = match message {
            Message::Request(request) => correlation(None, Some(&request.id), None),
            Message::Response(response) => correlation(None, Some(&response.id), None),
            Message::Notification(notification) => {
                correlation(None, None, notification.params.get("token").cloned())
            }
        };
        put_correlation(&mut fields, correlation);
        trace.sink(Some(project)).record(fields);
    }

    /// Which project owns a message the client sent, and the identifiers the
    /// broker rewrote for it.
    ///
    /// The policy is the broker's own routing policy, read from the same
    /// sources: the router decides whether a method belongs to one document,
    /// URI ownership decides which project that is, and the id map decides
    /// which project a response or a cancellation refers to. Anything that is
    /// broadcast, broker-handled, unsupported or unowned has no single owner
    /// and is recorded as common.
    #[cfg(debug_assertions)]
    fn attribution(&self, broker: &Broker, message: &Message) -> (Option<ProjectId>, Correlation) {
        match message {
            Message::Request(request) => {
                let owned = match router::route(&request.method) {
                    router::RoutePolicy::Document { uri_pointer } => {
                        self.owner_of(broker, &request.params, uri_pointer)
                    }
                    _ => None,
                };
                (owned, correlation(Some(&request.id), None, None))
            }
            Message::Response(response) => match broker.id_map.inbound_target(&response.id) {
                Some((project, backend_id)) => (
                    Some(project),
                    correlation(Some(&response.id), Some(&backend_id), None),
                ),
                None => (None, correlation(Some(&response.id), None, None)),
            },
            Message::Notification(notification) => {
                if notification.method == "$/cancelRequest"
                    && let Some(client_id) = request_id_from_value(notification.params.get("id"))
                {
                    if let Some((project, backend_id)) = broker.id_map.inbound_target(&client_id) {
                        return (
                            Some(project),
                            correlation(Some(&client_id), Some(&backend_id), None),
                        );
                    }
                    let targets = broker.id_map.cancel_targets(&client_id);
                    return match targets.as_slice() {
                        [(project, backend_id)] => (
                            Some(*project),
                            correlation(Some(&client_id), Some(backend_id), None),
                        ),
                        _ => (None, correlation(Some(&client_id), None, None)),
                    };
                }
                let owned = match router::route(&notification.method) {
                    router::RoutePolicy::Document { uri_pointer } => {
                        self.owner_of(broker, &notification.params, uri_pointer)
                    }
                    _ => None,
                };
                (owned, Correlation::default())
            }
        }
    }

    /// Write one message to a backend **without ever blocking the state
    /// thread**.
    ///
    /// The backend's stdin is a bounded mailbox. A child that stopped reading
    /// it is not waited for and its messages are not dropped silently: the
    /// session is terminated with an explicit error instead (see
    /// [`LspServer::terminate_unresponsive_backend`]).
    fn send_to_backend(&self, broker: &mut Broker, project: ProjectId, message: Message) {
        #[cfg(debug_assertions)]
        let payload = record::wire(&message);
        // A request the broker rewrote carries both of its ids on one line, so
        // a trace reader can join the client's call to the backend's call.
        #[cfg(debug_assertions)]
        let (client_id, backend_id) = {
            let backend_id = message_id(&message);
            let client_id = backend_id.and_then(|id| broker.id_map.client_id_for(project, id));
            (client_id, backend_id.cloned())
        };
        let sent = self.try_write_to_backend(broker, project, message);
        // A release build has no recorder to tell, so the outcome is dropped
        // here rather than threaded through a second call path.
        #[cfg(not(debug_assertions))]
        let _ = sent;
        #[cfg(debug_assertions)]
        record_backend_send(
            self.trace.as_ref(),
            project,
            &payload,
            client_id.as_ref(),
            backend_id.as_ref(),
            sent,
        );
    }

    /// Write one message to a backend without blocking the state thread, and
    /// apply the session's overload policy to the outcome.
    ///
    /// This is the **only** writer to a backend's stdin, so every path — a
    /// client request or notification, a cancellation, and the answer to a
    /// backend-originated request — shares one policy:
    ///
    /// - a session the broker already declared dead receives nothing (it has
    ///   been reported, and writing to it would be a silent no-op);
    /// - `Closed` means the writer is gone, which the reader/reaper will report;
    /// - `Overloaded` means the child stopped reading its stdin, and the message
    ///   is *not* dropped: the session is terminated and reported.
    ///
    /// Returns whether the message was admitted.
    fn try_write_to_backend(
        &self,
        broker: &mut Broker,
        project: ProjectId,
        message: Message,
    ) -> bool {
        let outcome = match broker.sessions.get(&project) {
            Some(session) if session.alive => session.connection.stdin.send(message),
            _ => return false,
        };
        match outcome {
            Ok(()) => true,
            Err(backend::BackendStdinError::Closed) => false,
            Err(backend::BackendStdinError::Overloaded) => {
                self.terminate_unresponsive_backend(broker, project);
                false
            }
        }
    }

    /// End the session of a backend that stopped reading its stdin.
    ///
    /// This is the overload policy for the per-backend boundary: the message
    /// that did not fit is *not* dropped on the floor, it declares the backend
    /// unresponsive. Its pending client requests fail with an explicit error,
    /// the child is killed and reaped, and everything already admitted to its
    /// mailbox is still written by the writer thread, in order.
    fn terminate_unresponsive_backend(&self, broker: &mut Broker, project: ProjectId) {
        let root = {
            let Some(session) = broker.sessions.get_mut(&project) else {
                return;
            };
            if !session.alive {
                return;
            }
            session.alive = false;
            session.project.root.display().to_string()
        };
        let budget = self.admission.budgets.backend_stdin;
        self.stop_backend(
            broker,
            project,
            format!(
                "backend for project {root} stopped reading its input and was terminated \
                 (its stdin queue reached {} messages / {} bytes)",
                budget.messages, budget.bytes,
            ),
        );
    }

    fn reply(&self, id: &RequestId, result: Value) {
        // A merged or aggregated answer belongs to no single project, so it is
        // recorded in the session-common directory rather than attributed to
        // one of the projects it mentions.
        self.send_to_client(
            Message::Response(Response::new_ok(id.clone(), result)),
            Attribution::Common,
            Some(id),
            None,
            #[cfg(debug_assertions)]
            None,
        );
    }

    fn reply_error(&self, id: &RequestId, message: &str, code: ErrorCode) {
        self.send_to_client(
            Message::Response(Response::new_err(
                id.clone(),
                code as i32,
                message.to_owned(),
            )),
            Attribution::Common,
            Some(id),
            None,
            #[cfg(debug_assertions)]
            None,
        );
    }

    fn verbose_plan(&self, plan: &backend::BackendPlan) {
        if self.verbose {
            let arguments = plan
                .extra_args
                .iter()
                .map(|argument| argument.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ");
            anstream::eprintln!(
                "{:>10} {} {} {}",
                "Running",
                plan.program.display(),
                plan.entry.display(),
                arguments
            );
            anstream::eprintln!(
                "{:>10} {} (toolchain {})",
                "Detail",
                format!("cwd {}", plan.root.display()),
                plan.toolchain_name
            );
        }
    }

    fn verbose_detail(&self, message: impl Display) {
        if self.verbose {
            anstream::eprintln!("{:>10} {message}", "Detail");
        }
    }
}

/// Everything the event loop mutates.
struct Broker {
    client_sender: crossbeam_channel::Sender<Message>,
    sessions: HashMap<ProjectId, Session>,
    /// Canonical, sorted project roots used for URI ownership.
    roots: Vec<PathBuf>,
    id_map: ids::IdMap,
    /// Command identifier to the backends that advertised it at initialize.
    command_owners: HashMap<String, Vec<ProjectId>>,
    /// The last valid `$/setTrace` the client sent, kept so the broker can
    /// replay it to a backend whose `initialized` handshake completes after the
    /// notification arrived. `None` is "the client has not set one".
    trace_level: Option<TraceLevel>,
    /// Whether the client has sent `initialized`. A `$/setTrace` received
    /// before it is stored and replayed after the backend handshake rather than
    /// sent into a session that has not finished initializing.
    client_initialized: bool,
    /// The debug-build protocol trace, when this session records one.
    #[cfg(debug_assertions)]
    trace: Option<Arc<crate::lsp::trace::BrokerTrace>>,
}

struct Session {
    project: crate::project::Project,
    connection: backend::BackendConnection,
    alive: bool,
}

impl Broker {
    /// Kill and reap every child (initialization failure path).
    fn kill_all(&mut self) {
        for session in self.sessions.values_mut() {
            session.alive = false;
            if let Some(process) = session.connection.process.take() {
                process.kill();
                process.join_reaper();
            }
        }
    }

    /// Graceful shutdown: answer a never-completed client `shutdown`, send
    /// `exit` to responsive backends, close their stdin, then kill stragglers.
    fn finalize(
        &mut self,
        pending_shutdown: Option<RequestId>,
        broker_rx: &admission::MailboxReceiver<BrokerEvent>,
    ) {
        if let Some(client_id) = pending_shutdown {
            let message = Message::Response(Response::new_ok(client_id.clone(), Value::Null));
            #[cfg(debug_assertions)]
            let payload = record::wire(&message);
            let sent = self.client_sender.send(message).is_ok();
            #[cfg(not(debug_assertions))]
            let _ = sent;
            #[cfg(debug_assertions)]
            record_client_send(
                self.trace.as_ref(),
                Attribution::Common,
                &payload,
                Some(&client_id),
                None,
                None,
                sent,
            );
        }
        for (project, session) in self.sessions.iter().filter(|(_, session)| session.alive) {
            let message = Message::Notification(Notification::new("exit".to_owned(), Value::Null));
            #[cfg(debug_assertions)]
            let payload = record::wire(&message);
            let sent = session.connection.stdin.send(message).is_ok();
            #[cfg(not(debug_assertions))]
            let _ = (project, sent);
            #[cfg(debug_assertions)]
            record_backend_send(self.trace.as_ref(), *project, &payload, None, None, sent);
        }

        // Collect the process handles, then drop the sessions. Dropping the
        // session map also drops every backend-stdin clone, which closes the
        // pipes after the queued `exit` notification has been written.
        let mut processes: Vec<(ProjectId, backend::BackendProcess)> = Vec::new();
        for (project, session) in self.sessions.iter_mut() {
            if let Some(process) = session.connection.process.take() {
                processes.push((*project, process));
            }
        }
        self.sessions.clear();

        // Wait briefly for responsive backends to leave on their own.
        let deadline = Instant::now() + EXIT_TIMEOUT;
        let mut exited: HashSet<ProjectId> = HashSet::new();
        while exited.len() < processes.len() {
            match broker_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(BrokerEvent::BackendExited { project, .. }) => {
                    exited.insert(project);
                }
                _ => break,
            }
        }

        // Kill stragglers and reap every child so no process is left behind.
        for (project, process) in processes {
            if !exited.contains(&project) {
                process.kill();
            }
            process.join_reaper();
        }
    }
}

/// Which sink a client-bound message belongs to in the debug-build trace.
///
/// Always compiled: it is also a routing fact the broker already holds, and a
/// release build hands it to a recorder that does not exist. The fallback for
/// "no single owner" is the session-common directory, never a guess at one of
/// the projects a message mentions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attribution {
    /// No single project owns the message.
    Common,
    /// Exactly one project owns the message.
    Project(ProjectId),
}

/// Record an outbound message on its way to the client (debug builds only).
#[cfg(debug_assertions)]
fn record_client_send(
    trace: Option<&Arc<crate::lsp::trace::BrokerTrace>>,
    attribution: Attribution,
    payload: &Value,
    client_id: Option<&RequestId>,
    backend_id: Option<&RequestId>,
    token: Option<Value>,
    sent: bool,
) {
    let Some(trace) = trace else {
        return;
    };
    let project = match attribution {
        Attribution::Common => None,
        Attribution::Project(project) => Some(project),
    };
    let mut fields = record::send(
        Direction::ServerToClient,
        Boundary::Client,
        payload,
        if sent { Outcome::Sent } else { Outcome::Failed },
    );
    put_correlation(&mut fields, correlation(client_id, backend_id, token));
    trace.sink(project).record(fields);
}

/// Record a message the broker wrote to a backend (debug builds only).
#[cfg(debug_assertions)]
fn record_backend_send(
    trace: Option<&Arc<crate::lsp::trace::BrokerTrace>>,
    project: ProjectId,
    payload: &Value,
    client_id: Option<&RequestId>,
    backend_id: Option<&RequestId>,
    sent: bool,
) {
    let Some(trace) = trace else {
        return;
    };
    let mut fields = record::send(
        Direction::ClientToServer,
        Boundary::Backend,
        payload,
        if sent { Outcome::Sent } else { Outcome::Failed },
    );
    put_correlation(&mut fields, correlation(client_id, backend_id, None));
    trace.sink(Some(project)).record(fields);
}

/// The identifier a message carries, if it is one that has an id.
#[cfg(debug_assertions)]
fn message_id(message: &Message) -> Option<&RequestId> {
    match message {
        Message::Request(request) => Some(&request.id),
        Message::Response(response) => Some(&response.id),
        Message::Notification(_) => None,
    }
}

#[cfg(debug_assertions)]
fn correlation(
    client_id: Option<&RequestId>,
    backend_id: Option<&RequestId>,
    token: Option<Value>,
) -> Correlation {
    Correlation {
        client_id: client_id.map(record::id_value),
        backend_id: backend_id.map(record::id_value),
        token,
    }
}

#[cfg(debug_assertions)]
fn put_correlation(fields: &mut serde_json::Map<String, Value>, correlation: Correlation) {
    if let Some(value) = correlation.to_value() {
        fields.insert("correlation".to_owned(), value);
    }
}

fn alive_projects(broker: &Broker) -> Vec<ProjectId> {
    let mut projects: Vec<ProjectId> = broker
        .sessions
        .iter()
        .filter(|(_, session)| session.alive)
        .map(|(project, _)| *project)
        .collect();
    projects.sort_unstable();
    projects
}

fn collect_command_owners(results: &[Value]) -> HashMap<String, Vec<ProjectId>> {
    let mut owners: HashMap<String, Vec<ProjectId>> = HashMap::new();
    for (index, result) in results.iter().enumerate() {
        let Some(commands) = result
            .pointer("/capabilities/executeCommandProvider/commands")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for command in commands.iter().filter_map(Value::as_str) {
            let projects = owners.entry(command.to_owned()).or_default();
            let project = ProjectId(index);
            if !projects.contains(&project) {
                projects.push(project);
            }
        }
    }
    owners
}

/// The project a reload command's `arguments[0].uri` names, if any.
///
/// The URI is decoded and resolved through the same longest-prefix ownership
/// as every other routed request; a non-`file:` or malformed URI names no
/// owner rather than the first project.
fn reload_command_owner(broker: &Broker, uri: &str) -> Option<ProjectId> {
    let path = uri::uri_to_path(uri).ok()?;
    uri::owner_index(&broker.roots, &path).map(ProjectId)
}

fn command_owner_from_arguments(
    broker: &Broker,
    params: &Value,
    owners: &[ProjectId],
) -> Option<ProjectId> {
    fn visit(broker: &Broker, value: &Value, owners: &[ProjectId]) -> Option<ProjectId> {
        match value {
            Value::String(candidate) => {
                let path = uri::uri_to_path(candidate).ok()?;
                let project = uri::owner_index(&broker.roots, &path).map(ProjectId)?;
                owners.contains(&project).then_some(project)
            }
            Value::Array(values) => values.iter().find_map(|value| visit(broker, value, owners)),
            Value::Object(values) => values
                .values()
                .find_map(|value| visit(broker, value, owners)),
            Value::Null | Value::Bool(_) | Value::Number(_) => None,
        }
    }

    params
        .get("arguments")
        .and_then(|arguments| visit(broker, arguments, owners))
}

fn empty_broadcast_result(aggregation: router::Aggregation) -> Value {
    match aggregation {
        router::Aggregation::Concat => Value::Array(Vec::new()),
        router::Aggregation::MergeWorkspaceDiagnostics => json!({ "items": [] }),
        router::Aggregation::MergeEdits => json!({ "changes": {} }),
        router::Aggregation::AwaitAll | router::Aggregation::First => Value::Null,
    }
}

fn recv_bounded(
    rx: &admission::MailboxReceiver<BrokerEvent>,
    deadline: Instant,
) -> Result<BrokerEvent> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    match rx.recv_timeout(remaining) {
        Ok(event) => Ok(event),
        Err(_) => anyhow::bail!("timed out waiting for a broker event"),
    }
}

fn request_id_from_value(value: Option<&Value>) -> Option<RequestId> {
    let value = value?;
    value
        .as_i64()
        .map(|id| RequestId::from(id as i32))
        .or_else(|| value.as_str().map(|id| RequestId::from(id.to_owned())))
}

fn rewrite_progress_token(
    broker: &mut Broker,
    project: ProjectId,
    mut notification: Notification,
) -> Notification {
    if let Some(token) = notification.params.get("token").cloned() {
        let mapped = broker.id_map.map_token(project, &token);
        notification.params["token"] = mapped.clone();
        // A work-done stream that reports `kind: "end"` is over: its mapping
        // has served its purpose and is released, so a long-lived backend
        // cannot accumulate one live token per historical work-done stream.
        // A partial-result token is owned by its request instead, and is
        // released when that request finishes.
        if progress_kind(&notification.params) == Some("end") {
            broker.id_map.unmap_token(&mapped);
        }
    }
    notification
}

/// Translate the official server's vendor-only notifications to standard LSP.
///
/// `standardIndex.js` reports project indexing and editor side channels as
/// `aceProject/*` notifications. A standard client must ignore unknown
/// notifications, but the broker promises a standard client edge: indexing
/// progress and readiness become `window/logMessage`, while notifications with
/// no standard equivalent (parameter-name hints and gutter icons, which the
/// server also answers only through its vendor channel) are dropped. Returns
/// `None` for a dropped notification.
fn standard_backend_notification(notification: Notification) -> Option<Notification> {
    let Some(kind) = notification.method.strip_prefix("aceProject/") else {
        return Some(notification);
    };
    let (severity, message) = match kind {
        "onIndexingProgressUpdate" => {
            let total = notification
                .params
                .get("total")
                .and_then(Value::as_u64)
                .unwrap_or_default();
            // The vendor reports zero-based progress; the standard log is for
            // humans, so show the one-based completion, capped at the total.
            let current = notification
                .params
                .get("current")
                .and_then(Value::as_u64)
                .unwrap_or_default()
                .saturating_add(1)
                .min(total);
            let module = notification
                .params
                .get("moduleName")
                .and_then(Value::as_str)
                .unwrap_or("project");
            let module: String = module.chars().take(128).collect();
            (3, format!("DevEco indexing {module}: {current}/{total}"))
        }
        "onModuleInitFinish" => {
            let success = notification
                .params
                .pointer("/result/isSuccess")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            (
                if success { 3 } else { 2 },
                format!(
                    "DevEco project indexing finished: {}",
                    if success { "success" } else { "failed" }
                ),
            )
        }
        _ => return None,
    };
    Some(Notification::new(
        "window/logMessage".to_owned(),
        json!({ "type": severity, "message": message }),
    ))
}

/// The `kind` of a `$/progress` payload, when it carries one.
fn progress_kind(params: &Value) -> Option<&str> {
    params.get("value")?.get("kind")?.as_str()
}

/// Hand the client's `partialResultToken` to the request that declared it.
///
/// The request owns every mapping that token produces, so finishing it
/// releases them instead of leaving them until the backend exits.
fn track_partial_result(broker: &mut Broker, client_id: &RequestId, params: &Value) {
    if let Some(token) = params.get("partialResultToken").cloned() {
        broker.id_map.track_partial_result(client_id, token);
    }
}

/// Production resolver: discover projects from the initialize payload, then
/// resolve a toolchain per project root and locate its ace-server entry.
struct ToolchainProjectResolver {
    store: ToolchainStore,
    requested_toolchain: Option<String>,
    explicit_projects: Vec<PathBuf>,
    cwd: PathBuf,
}

impl ToolchainProjectResolver {
    fn new(
        store: ToolchainStore,
        requested_toolchain: Option<String>,
        explicit_projects: Vec<PathBuf>,
        cwd: PathBuf,
    ) -> Self {
        Self {
            store,
            requested_toolchain,
            explicit_projects,
            cwd,
        }
    }
}

impl ProjectResolver for ToolchainProjectResolver {
    fn resolve(&self, raw_initialize: &Value, _cwd: &Path) -> Result<ProjectResolution> {
        let workspace_roots = initialize::workspace_roots(raw_initialize, &self.cwd);
        let discovery = discovery::discover_workspace_projects_report(
            &workspace_roots,
            &self.explicit_projects,
        )?;
        discovery.print_warnings();
        let coverage_notice = discovery.coverage_notice;
        let mut resolved = Vec::with_capacity(discovery.projects.len());
        for project in discovery.projects {
            let toolchain = self
                .store
                .resolve(self.requested_toolchain.as_deref(), &project.root)?;
            // The official server cannot synthesize its initialization options
            // without a real SDK, and it reports a missing path only in its own
            // log. Fail the session with the project and toolchain instead of
            // starting a backend that answers with incomplete capabilities.
            toolchain.sdk_root().with_context(|| {
                format!(
                    "project '{}' cannot be served by the DevEco language server: toolchain '{}' has no usable SDK",
                    project.root.display(),
                    toolchain.name
                )
            })?;
            let server_entry = backend::ace_server_entry(&toolchain.root)?;
            resolved.push(ResolvedProject {
                root: project.root.clone(),
                project,
                toolchain,
                server_entry,
            });
        }
        Ok(ProjectResolution {
            projects: resolved,
            coverage_notice,
        })
    }
}

/// Serve one `hapx serve lsp` client connection.
///
/// The default backend is the stable DevEco multi-project broker. With
/// `--experimental`, the invocation is handled by [`native`] instead, which
/// builds its plan (and rejects bad input) before any stdio transport exists.
pub(crate) fn run_stdio(args: &crate::commands::serve::LspArgs, context: &Context) -> Result<()> {
    // The memory-statistics options carry `requires =
    // "experimental"`, like every other native-only option: clap refuses them
    // before this function is reached, so the broker never silently ignores
    // them, never reports **its own** process's memory as the language server's,
    // and never switches backends on its own.
    //
    // The exploration flags are checked for every invocation, whichever backend
    // runs. The three flags configure the native server and the broker ignores
    // their values (`docs/arkts-lsp.md`), but an unusable value must
    // never be accepted in silence: `--discovery` is a typed clap value, and a
    // zero `--max-projects` would otherwise reach a session that ignores it
    arkts_lsp::DiscoveryPreferences::new(args.discovery, args.scan_depth, args.max_projects)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    // `--shared` is a transport adapter, not a third backend: it connects to
    // the user's running host and forwards standard LSP frames. It must be
    // selected before either standalone backend so neither can silently become
    // the default for a shared invocation.
    if args.shared {
        return crate::lsp::host::bridge::serve_shared(args, context);
    }
    match crate::lsp::select_backend(args.experimental) {
        crate::lsp::LspBackend::Broker => {
            if context.language_mode.is_some() {
                anyhow::bail!(
                    "--lang selects the native ArkTS grammar and the DevEco language-server broker cannot apply it; pass --experimental to use the native server (standalone or --shared)"
                );
            }
            run_broker_stdio(args, context)
        }
        crate::lsp::LspBackend::Native => native::serve(args, context),
    }
}

/// The broker's client-side stdio transport.
///
/// `Connection::stdio()` builds a reader around `lsp_server::Message::read`,
/// which resizes a buffer to the peer's `Content-Length` before reading the
/// body. The broker builds the same channel pair here so its reader
/// goes through the shared [`read_message`], the bound the native server and the
/// backend stdout reader also use.
struct ClientThreads {
    reader: JoinHandle<std::io::Result<()>>,
    writer: JoinHandle<std::io::Result<()>>,
}

impl ClientThreads {
    /// Join the reader, then the writer — the order `lsp_server::IoThreads::join`
    /// uses, so a clean shutdown still flushes every queued message.
    fn join(self) -> std::io::Result<()> {
        match self.reader.join() {
            Ok(result) => result?,
            Err(_) => return Err(std::io::Error::other("the client reader panicked")),
        }
        match self.writer.join() {
            Ok(result) => result,
            Err(_) => Err(std::io::Error::other("the client writer panicked")),
        }
    }
}

/// [`Connection::stdio`] over the shared bounded frame reader.
fn client_stdio() -> std::io::Result<(Connection, ClientThreads)> {
    let (to_server, from_reader) = bounded::<Message>(0);
    let (to_writer, from_server) = bounded::<Message>(0);

    // Both channels are rendezvous, as they are in `lsp_server`: a message is
    // handed over rather than queued, so a slow peer is backpressure on the
    // session instead of unbounded memory.
    // Named apart from the broker's client reader on purpose: this is the
    // `run` transport's forwarder, a different role, and a stack sample
    // (`sample`/`gdb`/`RUST_BACKTRACE`) must be able to tell the two apart.
    let reader = thread::Builder::new()
        .name("hapx-lsp-forwarder".to_owned())
        .spawn(move || {
            let stdin = std::io::stdin();
            let mut stdin = stdin.lock();
            while let Some(message) = read_message(&mut stdin)? {
                let is_exit = matches!(&message, Message::Notification(n) if n.method == "exit");
                // A failed send means the session is over: nobody is left to
                // take the message, and reading further would only hold the
                // pipe.
                if to_server.send(message).is_err() {
                    break;
                }
                if is_exit {
                    break;
                }
            }
            Ok(())
        })?;

    let writer = thread::Builder::new()
        .name("hapx-lsp-client-writer".to_owned())
        .spawn(move || {
            let stdout = std::io::stdout();
            let mut stdout = stdout.lock();
            while let Ok(message) = from_server.recv() {
                message.write(&mut stdout)?;
            }
            // `Message::write` flushes after every message; this is the
            // transport's own last flush, so "the writer is joined" and "the
            // output reached the peer" are the same statement.
            stdout.flush()
        })?;

    Ok((
        Connection {
            sender: to_writer,
            receiver: from_reader,
        },
        ClientThreads { reader, writer },
    ))
}

/// Start the stdio broker (`hapx serve lsp`) over the DevEco backends.
fn run_broker_stdio(args: &crate::commands::serve::LspArgs, context: &Context) -> Result<()> {
    let (connection, io_threads) = client_stdio()?;
    let store = ToolchainStore::open()?;
    let resolver = ToolchainProjectResolver::new(
        store,
        context.requested_toolchain.clone(),
        args.project_paths.clone(),
        context.cwd.clone(),
    );
    let server = LspServer::new(
        connection,
        resolver,
        backend::ProcessBackendSpawner,
        context.verbose,
    );
    // The trace root is hapx's own path policy, resolved before the session
    // starts. The recorder is shut down only after the transport is done, so
    // its drain is bounded and every file is complete when the process exits.
    #[cfg(debug_assertions)]
    let trace = crate::lsp::trace::trace_root(&crate::paths::AppPaths::discover()?, args)
        .map(crate::lsp::trace::BrokerTrace::start);
    #[cfg(debug_assertions)]
    let server = match &trace {
        Some(trace) => server.with_trace(Arc::clone(trace)),
        None => server,
    };
    let result = server.run();
    io_threads.join()?;
    #[cfg(debug_assertions)]
    if let Some(trace) = trace {
        trace.shutdown();
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexing_progress_becomes_a_standard_one_based_log() {
        let notification = Notification::new(
            "aceProject/onIndexingProgressUpdate".to_owned(),
            json!({ "total": 4, "current": 0, "moduleName": "entry" }),
        );
        let standard = standard_backend_notification(notification).expect("translated");
        assert_eq!(standard.method, "window/logMessage");
        assert_eq!(standard.params["type"], json!(3));
        assert_eq!(
            standard.params["message"],
            json!("DevEco indexing entry: 1/4")
        );
    }

    #[test]
    fn indexing_progress_truncates_the_module_name() {
        let module = "x".repeat(200);
        let notification = Notification::new(
            "aceProject/onIndexingProgressUpdate".to_owned(),
            json!({ "total": 1, "current": 0, "moduleName": module }),
        );
        let standard = standard_backend_notification(notification).expect("translated");
        let message = standard.params["message"].as_str().expect("message");
        let rest = message
            .strip_prefix("DevEco indexing ")
            .expect("message prefix");
        let module = rest.split(':').next().expect("module segment");
        assert_eq!(module.chars().count(), 128);
    }

    #[test]
    fn failed_module_initialization_is_a_warning() {
        for params in [
            json!({ "result": { "isSuccess": false } }),
            json!({ "result": {} }),
            json!({}),
        ] {
            let notification =
                Notification::new("aceProject/onModuleInitFinish".to_owned(), params);
            let standard = standard_backend_notification(notification).expect("translated");
            assert_eq!(standard.params["type"], json!(2));
            assert!(
                standard.params["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("failed"))
            );
        }
    }

    #[test]
    fn unknown_vendor_notifications_are_dropped() {
        for method in [
            "aceProject/parameterNameInlayHints",
            "aceProject/classInterfaceGutterIcons",
            "aceProject/onForceOpenFile",
        ] {
            assert!(
                standard_backend_notification(Notification::new(
                    method.to_owned(),
                    json!({ "uri": "file:///workspace/a.ets" })
                ))
                .is_none(),
                "{method} must not reach the client"
            );
        }
    }

    #[test]
    fn standard_notifications_pass_through_unchanged() {
        let notification = Notification::new(
            "textDocument/publishDiagnostics".to_owned(),
            json!({ "uri": "file:///workspace/a.ets", "diagnostics": [] }),
        );
        let standard = standard_backend_notification(notification.clone()).expect("kept");
        assert_eq!(standard.method, notification.method);
        assert_eq!(standard.params, notification.params);
    }
}
