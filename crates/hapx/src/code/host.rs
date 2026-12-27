// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Short-lived reuse of the user-global `lsp-host`.
//!
//! A [`Session`] is one standard LSP connection to the host `hapx serve
//! lsp-host` publishes. It connects to the same endpoint the host resolves
//! (the user configuration and the built-in default), reads the discovery
//! record to learn which endpoint is actually live, initializes its own
//! workspace, opens this query's text as a session overlay, submits one
//! request from the host's standard method set and closes with `shutdown` /
//! `exit`.
//!
//! Two boundaries keep the reuse honest:
//!
//! * A session is created only for the native backend and only for methods the
//!   host dispatches. The default DevEco backend never connects: a native host
//!   is not a DevEco answer, and the default semantics must not change.
//! * A failure after the query request was written is reported as that
//!   request's failure. There is no reconnect and no standalone replay: only a
//!   failure before submission (missing, stale, permission-denied, timed-out or
//!   incompatible endpoint, unattached project, or a host serving another
//!   canonical SDK/toolchain configuration) falls back to the standalone
//!   executor.

use std::{
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::Error;
use arkts_lsp::{cancel::CancelToken, project::scope::canonical_identity, text::path_to_uri};
use lsp_server::{ErrorCode, Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};

use crate::{
    context::Context,
    lsp::host::{
        Endpoint, HostOs, client::HostClient, parse_endpoint, read_discovery, resolve_user_endpoint,
    },
    output,
};

use super::{
    convert::{self, TextStore},
    coords::WireEncoding,
    deveco,
    plan::QueryPlan,
    result::{Backend, Mode, QueryAnswer, QueryResult, Status, Warning},
    result_meta,
    target::QueryKind,
};

/// The host's `serverInfo.name` and `experimental.hapx.host` identity.
const HOST_IDENTITY: &str = "hapx-lsp-host";
/// How often a wait wakes to observe cancellation.
const POLL: Duration = Duration::from_millis(25);
/// How long cleanup waits for the host's `shutdown` answer before closing.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);
/// How long cleanup waits for the reader thread to observe EOF.
const READER_GRACE: Duration = Duration::from_millis(500);

/// What a reuse attempt produced.
pub(super) enum HostOutcome {
    /// The host answered; render this result as the query's answer.
    Answered(Box<QueryResult>),
    /// No query was submitted. Run the standalone backend and publish these
    /// diagnoses alongside its result (empty when the host was simply absent).
    Fallback(Vec<Warning>),
}

/// Whether the shared host dispatches this query today.
///
/// Only the methods the host advertises are reused. `definition` is the one
/// query the current host serves; anything else stays on its documented
/// standalone path instead of inventing a second protocol adapter.
pub(super) fn serves(kind: QueryKind) -> bool {
    matches!(kind, QueryKind::Definition)
}

/// Try the running host once, without ever starting one.
pub(super) fn execute(plan: &QueryPlan, cancel: &CancelToken, context: &Context) -> HostOutcome {
    let mut diagnostics = Vec::new();
    let Some(candidates) = candidates(&mut diagnostics) else {
        return HostOutcome::Fallback(diagnostics);
    };
    for candidate in candidates {
        if context.verbose {
            output::detail(
                context,
                format!(
                    "shared host: endpoint {} ({})",
                    candidate.endpoint.display(),
                    candidate.source
                ),
            );
        }
        match Session::open(plan, &candidate.endpoint, cancel, context) {
            Ok((mut session, base)) => {
                let mut result = session.query(plan, &base, cancel);
                // A record warning explains why the configured endpoint was
                // used; it belongs on the host answer, not only on a fallback.
                result.warnings.append(&mut diagnostics);
                session.terminate();
                if context.verbose {
                    output::detail(
                        context,
                        format!(
                            "execution mode: sharedHost ({} answered through one short-lived \
                             standard LSP session)",
                            HOST_IDENTITY
                        ),
                    );
                }
                return HostOutcome::Answered(Box::new(result));
            }
            Err(OpenFailure::Absent) => {
                if context.verbose {
                    output::detail(
                        context,
                        format!(
                            "shared host: nothing is listening on {}; running standalone",
                            candidate.endpoint.display()
                        ),
                    );
                }
            }
            Err(OpenFailure::Rejected(warning)) => {
                diagnostics.push(warning);
                return HostOutcome::Fallback(diagnostics);
            }
        }
    }
    HostOutcome::Fallback(diagnostics)
}

/// One endpoint the host may be listening on, and where the fact came from.
struct Candidate {
    endpoint: Endpoint,
    source: &'static str,
}

/// The discovery record is the authoritative live endpoint; the shared
/// resolver is the fallback when no record exists or it cannot be read.
///
/// This is the single discovery entry the earlier per-project registration
/// idea converged on: there is no project-local socket and no session registry.
fn candidates(diagnostics: &mut Vec<Warning>) -> Option<Vec<Candidate>> {
    let user = match resolve_user_endpoint(None, None) {
        Ok(user) => user,
        Err(error) => {
            diagnostics.push(Warning::new(
                "host-endpoint-invalid",
                format!(
                    "the user-global lsp-host endpoint could not be resolved: {error:#}; ran \
                     standalone"
                ),
            ));
            return None;
        }
    };
    let mut candidates = Vec::new();
    match read_discovery(&user.paths.runtime) {
        Ok(Some(record)) => match parse_endpoint(record.endpoint())
            .and_then(|endpoint| endpoint.validate(HostOs::current()).map(|()| endpoint))
        {
            Ok(endpoint) => candidates.push(Candidate {
                endpoint,
                source: "discovery record",
            }),
            Err(error) => diagnostics.push(Warning::new(
                "host-discovery-invalid",
                format!(
                    "the lsp-host discovery record names an invalid endpoint: {error:#}; using \
                     the configured endpoint instead"
                ),
            )),
        },
        Ok(None) => {}
        Err(error) => diagnostics.push(Warning::new(
            "host-discovery-unreadable",
            format!(
                "cannot read the lsp-host discovery record: {error:#}; using the configured \
                 endpoint instead"
            ),
        )),
    }
    if candidates
        .iter()
        .all(|candidate| candidate.endpoint != user.resolved.endpoint)
    {
        candidates.push(Candidate {
            endpoint: user.resolved.endpoint.clone(),
            source: "endpoint resolver",
        });
    }
    Some(candidates)
}

/// Why a connection attempt did not produce a session.
enum OpenFailure {
    /// Nothing is listening there (missing socket, refused connection).
    Absent,
    /// The endpoint exists but must be reported, not silently treated as absent.
    Rejected(Warning),
}

/// One connected, initialized host session.
struct Session {
    writer: crate::lsp::host::client::HostWriter,
    incoming: Receiver<Incoming>,
    reader: Option<JoinHandle<()>>,
    next_id: i32,
    ended: bool,
}

enum Incoming {
    Message(Message),
    Closed(String),
}

/// The facts of the base that serves the target project.
struct BaseFacts {
    /// The canonical SDK root the host loaded the base against.
    sdk_root: Option<PathBuf>,
    /// The DevEco root the host's scoped configuration selected, when one did.
    toolchain_root: Option<PathBuf>,
    inputs_complete: bool,
    sdk_available: bool,
    load_truncated: bool,
    input_failures: usize,
}

impl BaseFacts {
    fn warnings(&self) -> Vec<Warning> {
        let mut warnings = Vec::new();
        if self.load_truncated {
            convert::push_warning(
                &mut warnings,
                "project-truncated",
                "the host's project load budget cut the input closure; cross-file answers are \
                 bounded by the files that loaded",
            );
        }
        if self.input_failures > 0 {
            convert::push_warning(
                &mut warnings,
                "project-input-failures",
                format!(
                    "{} project input(s) could not be read or listed by the host; cross-file \
                     answers may miss declarations",
                    self.input_failures
                ),
            );
        }
        if !self.inputs_complete {
            convert::push_warning(
                &mut warnings,
                "snapshot-incomplete",
                "the host holds an incomplete project input table; a whole-project answer is not \
                 proven",
            );
        }
        if !self.sdk_available {
            convert::push_warning(
                &mut warnings,
                "sdk-incomplete",
                "the host loaded no SDK declarations; answers that cross into an SDK declaration \
                 are incomplete",
            );
        }
        warnings
    }

    fn complete(&self) -> bool {
        self.inputs_complete && self.sdk_available
    }
}

impl Session {
    /// Connect, initialize and check that the host serves this plan.
    fn open(
        plan: &QueryPlan,
        endpoint: &Endpoint,
        cancel: &CancelToken,
        context: &Context,
    ) -> Result<(Self, BaseFacts), OpenFailure> {
        let client = HostClient::connect(endpoint).map_err(|error| classify_connect(&error))?;
        let (reader, writer) = client.into_split();
        let (sender, incoming) = mpsc::channel();
        let reader = thread::Builder::new()
            .name("hapx-code-host-reader".to_owned())
            .spawn(move || {
                let mut reader = reader;
                loop {
                    match reader.recv() {
                        Ok(Some(message)) => {
                            if sender.send(Incoming::Message(message)).is_err() {
                                return;
                            }
                        }
                        Ok(None) => {
                            let _ = sender.send(Incoming::Closed(
                                "the lsp-host closed the connection".to_owned(),
                            ));
                            return;
                        }
                        Err(error) => {
                            let _ = sender.send(Incoming::Closed(format!(
                                "the lsp-host connection failed: {error}"
                            )));
                            return;
                        }
                    }
                }
            })
            .map_err(|error| {
                OpenFailure::Rejected(Warning::new(
                    "host-thread",
                    format!("cannot start the lsp-host reader: {error}; ran standalone"),
                ))
            })?;
        let mut session = Self {
            writer,
            incoming,
            reader: Some(reader),
            next_id: 1,
            ended: false,
        };
        match session.initialize(plan, cancel, context) {
            Ok(base) => Ok((session, base)),
            Err(warning) => {
                session.terminate();
                Err(OpenFailure::Rejected(warning))
            }
        }
    }

    fn initialize(
        &mut self,
        plan: &QueryPlan,
        cancel: &CancelToken,
        context: &Context,
    ) -> Result<BaseFacts, Warning> {
        let root_uri = path_to_uri(&plan.project_root);
        let root_name = plan
            .project_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "project".to_owned());
        let mut params = json!({
            "processId": std::process::id(),
            "clientInfo": { "name": "hapx", "version": env!("CARGO_PKG_VERSION") },
            "rootUri": root_uri,
            "workspaceFolders": [{ "uri": root_uri, "name": root_name }],
            "capabilities": { "general": { "positionEncodings": ["utf-16"] } },
            "trace": "off",
        });
        if let Some(language_mode) = plan.language_mode {
            params["initializationOptions"] =
                json!({ "hapx": { "languageMode": language_mode.name() } });
        }
        let id = self.take_id();
        let response =
            match self.exchange(id, "initialize", params, plan.initialize_timeout, cancel) {
                Wait::Response(response) => response,
                Wait::Timeout => {
                    return Err(Warning::new(
                        "host-initialize-timeout",
                        format!(
                            "the lsp-host did not answer initialize within {} ms; ran standalone",
                            plan.initialize_timeout.as_millis()
                        ),
                    ));
                }
                Wait::Cancelled => {
                    return Err(Warning::new(
                        "host-cancelled",
                        "the host attempt was cancelled before the query was submitted",
                    ));
                }
                Wait::Closed(reason) => {
                    return Err(Warning::new(
                        "host-initialize-closed",
                        format!("{reason} before answering initialize; ran standalone"),
                    ));
                }
            };
        let capabilities = match &response.response_result {
            Ok(result) => result.get("capabilities").cloned().unwrap_or(Value::Null),
            Err(error) => {
                return Err(Warning::new(
                    "host-initialize-refused",
                    format!(
                        "the lsp-host refused the session: {} (code {}); ran standalone",
                        error.message, error.code
                    ),
                ));
            }
        };
        let server = response
            .response_result
            .as_ref()
            .ok()
            .and_then(|result| result.pointer("/serverInfo/name"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        let native = capabilities
            .pointer("/experimental/hapx/native")
            .and_then(Value::as_bool)
            == Some(true);
        let host = capabilities
            .pointer("/experimental/hapx/host")
            .and_then(Value::as_str);
        if server != HOST_IDENTITY || host != Some(HOST_IDENTITY) || !native {
            return Err(Warning::new(
                "host-incompatible",
                format!(
                    "the lsp-host endpoint is not the native {HOST_IDENTITY} (serverInfo.name \
                     {server:?}, experimental.hapx.native {native}); ran standalone"
                ),
            ));
        }
        let encoding = capabilities
            .get("positionEncoding")
            .and_then(Value::as_str)
            .unwrap_or("utf-16");
        if encoding != "utf-16" {
            return Err(Warning::new(
                "host-incompatible",
                format!(
                    "the lsp-host negotiated position encoding {encoding:?}, but this query uses \
                     utf-16; ran standalone"
                ),
            ));
        }
        if !serves_method(&capabilities, plan.kind) {
            return Err(Warning::new(
                "host-incompatible",
                format!(
                    "the lsp-host does not advertise `{}`; ran standalone",
                    method_for(plan.kind)
                ),
            ));
        }
        let base = match attached_base(&capabilities, &plan.project_root) {
            Ok(base) => base,
            Err(reason) => {
                return Err(Warning::new(
                    "host-project-unattached",
                    format!(
                        "the lsp-host did not attach project {}: {reason}; ran standalone",
                        plan.project_root.display()
                    ),
                ));
            }
        };
        if let Err(reason) = analysis_config_compatible(plan, &base) {
            return Err(Warning::new(
                "host-config-incompatible",
                format!("{reason}; ran standalone"),
            ));
        }
        self.send(&Message::Notification(Notification::new(
            "initialized".to_owned(),
            json!({}),
        )))
        .map_err(|error| Warning::new("host-initialize", format!("{error}; ran standalone")))?;
        if context.verbose {
            output::detail(
                context,
                format!(
                    "shared host: session attached {} (inputs complete: {}, sdk available: {})",
                    plan.project_root.display(),
                    base.inputs_complete,
                    base.sdk_available
                ),
            );
        }
        Ok(base)
    }

    /// Submit the one query and translate the host's standard LSP answer.
    fn query(&mut self, plan: &QueryPlan, base: &BaseFacts, cancel: &CancelToken) -> QueryResult {
        let meta = result_meta(plan, Backend::Native, WireEncoding::Utf16, Mode::SharedHost);
        let uri = plan.uri.clone();
        let Some(position) = plan.position else {
            return failed(
                meta,
                vec![Warning::new("position-missing", "definition needs --at")],
            );
        };
        let position = plan
            .coordinates
            .wire_position(position, WireEncoding::Utf16);
        let did_open = json!({
            "textDocument": {
                "uri": plan.uri,
                "languageId": deveco::language_id(&plan.file),
                "version": 1,
                "text": plan.content.text.as_ref(),
            }
        });
        if let Err(error) = self.send(&Message::Notification(Notification::new(
            "textDocument/didOpen".to_owned(),
            did_open,
        ))) {
            return failed(meta, vec![connection_lost(&error)]);
        }
        let params = json!({
            "textDocument": { "uri": uri },
            "position": { "line": position.line, "character": position.character },
        });
        let id = self.take_id();
        let response = match self.exchange(id, method_for(plan.kind), params, plan.timeout, cancel)
        {
            Wait::Response(response) => response,
            Wait::Timeout => {
                // The request was submitted: never replay it by running the
                // standalone backend after this point.
                self.cancel(id);
                return QueryResult::new(
                    meta,
                    Status::Timeout,
                    vec![Warning::new(
                        "host-timeout",
                        format!(
                            "the lsp-host did not answer `{}` within {} ms; the request was not \
                             retried",
                            method_for(plan.kind),
                            plan.timeout.as_millis()
                        ),
                    )],
                    None,
                );
            }
            Wait::Cancelled => {
                self.cancel(id);
                return QueryResult::new(
                    meta,
                    Status::Cancelled,
                    vec![Warning::new(
                        "host-cancelled",
                        "the query was cancelled after it was submitted to the lsp-host; it was \
                         not retried",
                    )],
                    None,
                );
            }
            Wait::Closed(reason) => {
                return failed(meta, vec![connection_lost(&reason)]);
            }
        };
        let Response {
            id: response_id,
            response_result,
        } = response;
        let value = match response_result {
            Ok(value) => value,
            Err(error) => return query_error(&response_id, error, meta),
        };
        let mut warnings = base.warnings();
        let mut store = TextStore::new(plan.file.clone(), Arc::clone(&plan.content.text));
        let answer =
            match deveco::parse_locations(&value, WireEncoding::Utf16, &mut store, &mut warnings) {
                Ok(answer) => answer,
                Err(message) => return failed(meta, vec![Warning::new("host-answer", message)]),
            };
        let empty = matches!(&answer, QueryAnswer::Locations { locations } if locations.is_empty());
        let answer = Some(answer);
        let status = if !base.complete() {
            Status::Incomplete
        } else if empty {
            Status::Empty
        } else {
            Status::Ok
        };
        QueryResult::new(meta, status, warnings, answer)
    }

    /// One request/response exchange, answering interleaved server requests.
    fn exchange(
        &mut self,
        id: i32,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Wait {
        if let Err(error) = self.send(&Message::Request(Request::new(
            RequestId::from(id),
            method.to_owned(),
            params,
        ))) {
            return Wait::Closed(error);
        }
        self.wait_response(id, timeout, cancel)
    }

    fn wait_response(&mut self, id: i32, timeout: Duration, cancel: &CancelToken) -> Wait {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_cancelled() {
                return Wait::Cancelled;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Wait::Timeout;
            }
            match self.incoming.recv_timeout(remaining.min(POLL)) {
                Ok(Incoming::Message(Message::Response(response))) => {
                    if response.id == RequestId::from(id) {
                        return Wait::Response(response);
                    }
                }
                Ok(Incoming::Message(Message::Request(request))) => {
                    // This client advertises no optional capabilities, so a
                    // server request is unexpected; answering `null` keeps the
                    // session from waiting on us forever.
                    let _ = self.send(&Message::Response(Response::new_ok(
                        request.id,
                        Value::Null,
                    )));
                }
                Ok(Incoming::Message(Message::Notification(_))) => {}
                Ok(Incoming::Closed(reason)) => return Wait::Closed(reason),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Wait::Closed("the lsp-host reader stopped".to_owned());
                }
            }
        }
    }

    fn cancel(&mut self, id: i32) {
        let _ = self.send(&Message::Notification(Notification::new(
            "$/cancelRequest".to_owned(),
            json!({ "id": id }),
        )));
    }

    fn send(&mut self, message: &Message) -> std::result::Result<(), String> {
        self.writer
            .send(message)
            .map_err(|error| format!("cannot write to the lsp-host: {error}"))
    }

    fn take_id(&mut self) -> i32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// End this connection with the standard `shutdown`/`exit`, never the host.
    fn terminate(&mut self) {
        if self.ended {
            return;
        }
        self.ended = true;
        let id = self.take_id();
        let shutdown = Message::Request(Request::new(
            RequestId::from(id),
            "shutdown".to_owned(),
            Value::Null,
        ));
        if self.writer.send(&shutdown).is_ok() {
            let _ = self.wait_response(id, SHUTDOWN_GRACE, &CancelToken::new());
        }
        let exit = Message::Notification(Notification::new("exit".to_owned(), Value::Null));
        let _ = self.writer.send(&exit);
        let _ = self.writer.shutdown();
        if let Some(reader) = self.reader.take() {
            let deadline = Instant::now() + READER_GRACE;
            while !reader.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(1));
            }
            if reader.is_finished() {
                let _ = reader.join();
            }
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.terminate();
    }
}

enum Wait {
    Response(Response),
    Timeout,
    Cancelled,
    Closed(String),
}

fn classify_connect(error: &Error) -> OpenFailure {
    match io_kind(error) {
        Some(io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => OpenFailure::Absent,
        Some(io::ErrorKind::PermissionDenied) => OpenFailure::Rejected(Warning::new(
            "host-permission",
            format!(
                "cannot connect to the user-global lsp-host: permission denied ({error:#}); ran \
                 standalone"
            ),
        )),
        Some(io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => {
            OpenFailure::Rejected(Warning::new(
                "host-connect-timeout",
                format!(
                    "connecting to the user-global lsp-host timed out ({error:#}); ran standalone"
                ),
            ))
        }
        _ => OpenFailure::Rejected(Warning::new(
            "host-connect",
            format!("cannot connect to the user-global lsp-host: {error:#}; ran standalone"),
        )),
    }
}

/// The first `io::Error` in an `anyhow` chain, so a connect failure is
/// classified by the OS fact rather than by the message text.
fn io_kind(error: &Error) -> Option<io::ErrorKind> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<io::Error>().map(io::Error::kind))
}

fn method_for(kind: QueryKind) -> &'static str {
    match kind {
        QueryKind::Definition => "textDocument/definition",
        // `serves` gates every other kind before a session is opened.
        _ => "textDocument/definition",
    }
}

fn serves_method(capabilities: &Value, kind: QueryKind) -> bool {
    match kind {
        QueryKind::Definition => enabled(capabilities.get("definitionProvider")),
        _ => false,
    }
}

fn enabled(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::Bool(true)) | Some(Value::Object(_)))
}

/// The host's statement about the base that serves `root`.
///
/// The workspace facts live in the initialize capability answer because
/// standard LSP has no per-response completeness field (see
/// `docs/arkts-lsp.md`). A host that omits them is not a compatible
/// reuse target.
fn attached_base(capabilities: &Value, root: &Path) -> std::result::Result<BaseFacts, String> {
    let workspace = capabilities
        .pointer("/experimental/hapx/workspace")
        .ok_or_else(|| "the host reported no workspace facts".to_owned())?;
    let attached = workspace
        .get("attached")
        .and_then(Value::as_array)
        .ok_or_else(|| "the host reported no attached project bases".to_owned())?;
    let root = canonical_identity(root);
    let base = attached
        .iter()
        .find(|base| {
            base.get("root")
                .and_then(Value::as_str)
                .map(|base_root| canonical_identity(Path::new(base_root)) == root)
                .unwrap_or(false)
        })
        .ok_or_else(|| {
            workspace
                .get("degraded")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| "no attached base serves this root".to_owned())
        })?;
    Ok(BaseFacts {
        sdk_root: base
            .get("sdkRoot")
            .and_then(Value::as_str)
            .map(PathBuf::from),
        toolchain_root: base
            .get("toolchainRoot")
            .and_then(Value::as_str)
            .map(PathBuf::from),
        inputs_complete: base
            .get("inputsComplete")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        sdk_available: base
            .get("sdkAvailable")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        load_truncated: base
            .get("loadTruncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        input_failures: base
            .get("inputFailures")
            .and_then(Value::as_u64)
            .and_then(|value| usize::try_from(value).ok())
            .unwrap_or(0),
    })
}

/// Whether the host's effective analysis environment is the one this plan
/// selected.
///
/// A host answers from its own scoped toolchain/SDK configuration and never
/// adopts the caller's, so reuse is only honest when both sides name the same
/// canonical SDK root. When the host also names a DevEco schema root, it must be
/// the toolchain root this plan selected; a host that names none has no schema
/// configuration to disagree about, and the SDK root remains the analysis input
/// this query depends on. `--sdk-root` never reaches this check: it is an
/// explicit standalone-only selection.
fn analysis_config_compatible(plan: &QueryPlan, base: &BaseFacts) -> Result<(), String> {
    let Some((sdk_root, toolchain_root)) = plan.native_environment() else {
        return Err(
            "the shared lsp-host is a native backend, but this plan selected DevEco".to_owned(),
        );
    };
    analysis_environment_compatible(
        sdk_root,
        toolchain_root,
        base.sdk_root.as_deref(),
        base.toolchain_root.as_deref(),
    )
}

fn analysis_environment_compatible(
    sdk_root: Option<&Path>,
    toolchain_root: Option<&Path>,
    host_sdk: Option<&Path>,
    host_toolchain: Option<&Path>,
) -> Result<(), String> {
    let (Some(expected_sdk), Some(host_sdk)) = (sdk_root, host_sdk) else {
        return Err(format!(
            "the lsp-host answers with SDK {} but this invocation selected {}",
            host_sdk
                .map(|root| root.display().to_string())
                .unwrap_or_else(|| "no SDK".to_owned()),
            sdk_root
                .map(|root| root.display().to_string())
                .unwrap_or_else(|| "no SDK".to_owned())
        ));
    };
    if canonical_identity(expected_sdk) != canonical_identity(host_sdk) {
        return Err(format!(
            "the lsp-host answers with SDK {} but this invocation selected {}",
            host_sdk.display(),
            expected_sdk.display()
        ));
    }
    if let Some(host_root) = host_toolchain {
        let Some(expected_root) = toolchain_root else {
            return Err(format!(
                "the lsp-host answers with DevEco toolchain {} but this invocation selected no \
                 toolchain",
                host_root.display()
            ));
        };
        if canonical_identity(expected_root) != canonical_identity(host_root) {
            return Err(format!(
                "the lsp-host answers with DevEco toolchain {} but this invocation selected {}",
                host_root.display(),
                expected_root.display()
            ));
        }
    }
    Ok(())
}

fn query_error(
    id: &RequestId,
    error: lsp_server::ResponseError,
    meta: super::result::ResultMeta,
) -> QueryResult {
    let status = match error.code {
        code if code == ErrorCode::MethodNotFound as i32 => Status::Unsupported,
        code if code == ErrorCode::RequestCanceled as i32
            || code == ErrorCode::ServerCancelled as i32 =>
        {
            Status::Cancelled
        }
        _ => Status::Failed,
    };
    let code = match status {
        Status::Unsupported => "host-method-not-found",
        Status::Cancelled => "host-query-cancelled",
        _ => "host-query-error",
    };
    let message = match status {
        Status::Unsupported => "the lsp-host does not serve this query".to_owned(),
        Status::Cancelled => "the lsp-host cancelled the query".to_owned(),
        _ => format!(
            "the lsp-host rejected `{}`: {} (code {}); the request was not retried",
            id, error.message, error.code
        ),
    };
    QueryResult::new(meta, status, vec![Warning::new(code, message)], None)
}

fn connection_lost(reason: &str) -> Warning {
    Warning::new(
        "host-connection-lost",
        format!(
            "the lsp-host connection ended before the query was answered ({reason}); the \
             request was not retried"
        ),
    )
}

fn failed(meta: super::result::ResultMeta, warnings: Vec<Warning>) -> QueryResult {
    QueryResult::new(meta, Status::Failed, warnings, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn direct_endpoint_shapes_without_a_discovery_record_are_absent_or_rejected() {
        // The classifier reads the io kind, not the message text.
        let refused = Error::new(io::Error::from(io::ErrorKind::ConnectionRefused));
        assert!(matches!(classify_connect(&refused), OpenFailure::Absent));
        let denied = Error::new(io::Error::from(io::ErrorKind::PermissionDenied));
        match classify_connect(&denied) {
            OpenFailure::Rejected(warning) => assert_eq!(warning.code, "host-permission"),
            OpenFailure::Absent => panic!("permission must not be read as no host"),
        }
    }

    #[test]
    fn capability_flags_distinguish_false_absent_and_object() {
        assert!(enabled(Some(&json!(true))));
        assert!(enabled(Some(&json!({ "workDoneProgress": true }))));
        assert!(!enabled(Some(&json!(false))));
        assert!(!enabled(None));
    }

    #[test]
    fn attached_base_requires_the_exact_canonical_root() {
        let capabilities = json!({
            "experimental": { "hapx": { "workspace": { "attached": [
                {
                    "root": "/work/app",
                    "sdkRoot": "/opt/sdk",
                    "toolchainRoot": "/opt/deveco",
                    "inputsComplete": true,
                    "sdkAvailable": true
                }
            ] } } }
        });
        let base =
            attached_base(&capabilities, Path::new("/work/app")).expect("the root is attached");
        assert!(base.complete());
        assert_eq!(base.sdk_root.as_deref(), Some(Path::new("/opt/sdk")));
        assert_eq!(
            base.toolchain_root.as_deref(),
            Some(Path::new("/opt/deveco"))
        );
        assert!(
            attached_base(&capabilities, Path::new("/work/other")).is_err(),
            "another project's base is not this query's context"
        );
    }

    #[test]
    fn analysis_environment_rejects_a_different_sdk_or_toolchain() {
        let temp = tempfile::tempdir().expect("tempdir");
        let sdk = temp.path().join("sdk");
        let other = temp.path().join("other");
        std::fs::create_dir_all(&sdk).expect("sdk");
        std::fs::create_dir_all(&other).expect("other");

        assert!(
            analysis_environment_compatible(Some(&sdk), Some(&other), Some(&sdk), None).is_ok(),
            "the SDK matches; a host without a schema root has nothing to disagree about"
        );
        assert!(
            analysis_environment_compatible(Some(&sdk), Some(&other), Some(&sdk), Some(&other))
                .is_ok()
        );
        assert!(
            analysis_environment_compatible(Some(&sdk), None, Some(&other), None).is_err(),
            "another SDK is another analysis configuration"
        );
        assert!(
            analysis_environment_compatible(None, None, Some(&sdk), None).is_err(),
            "a host SDK cannot be adopted when the invocation selected none"
        );
        assert!(
            analysis_environment_compatible(Some(&sdk), None, None, None).is_err(),
            "a host that names no SDK is not the selected SDK"
        );
        assert!(
            analysis_environment_compatible(Some(&sdk), Some(&other), Some(&sdk), Some(&sdk))
                .is_err(),
            "a different DevEco root is a different toolchain"
        );
    }
}
