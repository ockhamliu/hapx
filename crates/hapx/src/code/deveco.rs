// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The default backend: one bounded DevEco `standardIndex.js` LSP session.
//!
//! The session is temporary by construction. It starts the selected
//! toolchain's Node binary with the ace-server entry, performs
//! `initialize`/`initialized`, waits a bounded time for the vendor's
//! `aceProject/onModuleInitFinish` readiness notification, sends one
//! `textDocument/didOpen` with the exact text discovery read (the stdin
//! overlay included), asks one query, and then sends a bounded
//! `shutdown`/`exit` and kills the child if it does not stop. Every exit path
//! drops the [`Session`], whose `Drop` kills and reaps the child and joins the
//! reader thread; a failure cannot leave a process behind.
//!
//! The client answers server-to-client requests while it waits
//! (`workspace/configuration`, registration, progress creation, workspace
//! folders, `workspace/applyEdit` refusal) so a server that asks a question
//! cannot deadlock the one query. It offers UTF-16, UTF-8 and UTF-32 positions
//! and converts through the server's negotiated `positionEncoding`; an encoding
//! this client did not offer is refused rather than guessed.

use std::{
    io::BufReader,
    process::{Child, ChildStdin, Command, Stdio},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use arkts_lsp::{check::CancelToken, server::read_message, text::path_to_uri};
use lsp_server::{ErrorCode, Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};

use super::{
    completion,
    convert::{self, TextStore},
    coords::{WireEncoding, WireRange},
    edit_plan::{self, PlanEnvironment, PlanMode},
    plan::{BackendPlan, QueryPlan},
    result::{
        Backend, HoverContents, Mode, QueryAnswer, QueryResult, Status, SymbolReport, Warning,
    },
    result_meta,
};

/// How long a cancelled request is given before the query reports cancellation.
const CANCEL_GRACE: Duration = Duration::from_millis(750);
/// How many completion items one query may resolve. A larger list keeps every
/// item's edits and details as returned and is reported incomplete.
const MAX_RESOLVE_ITEMS: usize = 64;
/// How long a graceful `exit` may take before cleanup kills the child.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);
/// The reader polls at most this often so a cancellation is observed promptly.
const POLL: Duration = Duration::from_millis(50);

/// Run one query against a temporary DevEco session.
pub(crate) fn execute(plan: &QueryPlan, cancel: CancelToken) -> QueryResult {
    let mut warnings = Vec::new();
    let mut session = match Session::start(plan, cancel.clone()) {
        Ok(session) => session,
        Err(failure) => {
            return failed(
                plan,
                WireEncoding::Utf16,
                failure.status,
                failure.message,
                warnings,
            );
        }
    };
    let encoding = session.encoding;
    let meta = result_meta(plan, Backend::Deveco, encoding, Mode::Standalone);
    let mut incomplete = false;
    match session.wait_ready(plan.ready_timeout, &cancel) {
        Ok(true) => {}
        Ok(false) => {
            incomplete = true;
            convert::push_warning(
                &mut warnings,
                "readiness-timeout",
                format!(
                    "the DevEco session did not send aceProject/onModuleInitFinish within {} ms; \
                     the answer may be computed before the project finished loading",
                    plan.ready_timeout.as_millis()
                ),
            );
        }
        Err(failure) => {
            session.stop(plan.timeout);
            return failed(plan, encoding, failure.status, failure.message, warnings);
        }
    }
    if let Err(message) = session.did_open(plan) {
        session.stop(plan.timeout);
        return failed(plan, encoding, Status::Failed, message, warnings);
    }
    if cancel.is_cancelled() {
        session.stop(plan.timeout);
        return result(meta, Status::Cancelled, warnings, None);
    }
    let session_complete = !incomplete;
    let query = session.query(plan, &cancel, &mut warnings, session_complete);
    let stop_warning = session.stop(plan.timeout);
    let answer = match query {
        Ok(answer) => answer,
        Err(failure) => {
            return result(
                meta,
                failure.status,
                with_failure_warning(warnings, &failure),
                None,
            );
        }
    };
    if let Some(warning) = stop_warning {
        warnings.push(warning);
    }
    if cancel.is_cancelled() {
        return result(meta, Status::Cancelled, warnings, None);
    }
    let empty = answer.as_ref().is_none_or(|answer| match answer {
        QueryAnswer::Hover { contents, .. } => contents.value.is_empty(),
        QueryAnswer::Locations { locations } => locations.is_empty(),
        QueryAnswer::Symbols { symbols } => symbols.is_empty(),
        QueryAnswer::Matches { matches, .. } => matches.is_empty(),
        QueryAnswer::Candidates { candidates, .. } => candidates.is_empty(),
        QueryAnswer::Completion { items, .. } => items.is_empty(),
        QueryAnswer::Rename { .. } => false,
    });
    let completion_incomplete = matches!(
        &answer,
        Some(QueryAnswer::Completion {
            is_incomplete: true,
            ..
        })
    );
    let status = if incomplete || completion_incomplete {
        Status::Incomplete
    } else if empty {
        Status::Empty
    } else {
        Status::Ok
    };
    result(meta, status, warnings, answer)
}

fn result(
    meta: super::result::ResultMeta,
    status: Status,
    warnings: Vec<Warning>,
    answer: Option<QueryAnswer>,
) -> QueryResult {
    QueryResult::new(meta, status, warnings, answer)
}

fn failed(
    plan: &QueryPlan,
    encoding: WireEncoding,
    status: Status,
    message: String,
    mut warnings: Vec<Warning>,
) -> QueryResult {
    convert::push_warning(
        &mut warnings,
        match status {
            Status::Unsupported => "backend-unsupported",
            Status::Timeout => "backend-timeout",
            Status::Cancelled => "cancelled",
            _ => "backend-failed",
        },
        message,
    );
    result(
        result_meta(plan, Backend::Deveco, encoding, Mode::Standalone),
        status,
        warnings,
        None,
    )
}

fn with_failure_warning(mut warnings: Vec<Warning>, failure: &Failure) -> Vec<Warning> {
    let code = failure.code.as_deref().unwrap_or(match failure.status {
        Status::Unsupported => "backend-unsupported",
        Status::Timeout => "backend-timeout",
        Status::Cancelled => "cancelled",
        _ => "query-failed",
    });
    convert::push_warning(&mut warnings, code, failure.message.clone());
    warnings
}

/// Why a request did not produce a value.
#[derive(Debug)]
struct Failure {
    status: Status,
    message: String,
    /// The contract code the answer's warning should carry, when the failure
    /// came from a plan refusal rather than the transport.
    code: Option<String>,
}

impl Failure {
    fn failed(message: impl Into<String>) -> Self {
        Self {
            status: Status::Failed,
            message: message.into(),
            code: None,
        }
    }

    fn unsupported(message: impl Into<String>) -> Self {
        Self {
            status: Status::Unsupported,
            message: message.into(),
            code: None,
        }
    }

    fn timeout(message: impl Into<String>) -> Self {
        Self {
            status: Status::Timeout,
            message: message.into(),
            code: None,
        }
    }

    fn cancelled(message: impl Into<String>) -> Self {
        Self {
            status: Status::Cancelled,
            message: message.into(),
            code: None,
        }
    }

    fn plan(error: &edit_plan::PlanError) -> Self {
        Self {
            status: error.status(),
            message: error.message(),
            code: Some(error.code().to_owned()),
        }
    }
}

enum Incoming {
    Message(Message),
    Closed(String),
}

struct Session {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    incoming: Receiver<Incoming>,
    reader: Option<JoinHandle<()>>,
    next_id: i32,
    encoding: WireEncoding,
    capabilities: Value,
    ready: bool,
    root_uri: String,
    root_name: String,
}

impl Session {
    fn start(plan: &QueryPlan, cancel: CancelToken) -> std::result::Result<Self, Failure> {
        let BackendPlan::Deveco {
            node,
            entry,
            project_modules,
            bundle_name,
            toolchain_name,
            toolchain_sdk,
            sdk_root,
            ..
        } = &plan.backend
        else {
            return Err(Failure::failed(
                "the plan selected a native backend for the DevEco executor",
            ));
        };
        let mut command = Command::new(node);
        // `standardIndex.js` is started the way the debug probe starts the
        // official server: the SDK platform's parent is the `--sdkPath` the
        // server expects, and the project root is explicit. The multi-project
        // broker uses the same argv contract and additionally carries the
        // project/toolchain facts in `initializationOptions.hapx`; this
        // standalone client sends both because it has no editor initialize to
        // rewrite.
        let sdk_path = sdk_root.parent().unwrap_or(sdk_root);
        command
            .arg(entry)
            .arg("--stdio")
            .arg(format!("--projectPath={}", plan.project_root.display()))
            .arg(format!("--sdkPath={}", sdk_path.display()))
            .current_dir(&plan.project_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = command.spawn().map_err(|error| {
            Failure::failed(format!(
                "failed to start the DevEco language server {} {}: {error}",
                node.display(),
                entry.display()
            ))
        })?;
        let Some(stdin) = child.stdin.take() else {
            kill_child(&mut child);
            return Err(Failure::failed("the DevEco server stdin was not piped"));
        };
        let Some(stdout) = child.stdout.take() else {
            kill_child(&mut child);
            return Err(Failure::failed("the DevEco server stdout was not piped"));
        };
        let (sender, incoming) = mpsc::channel();
        let reader = thread::Builder::new()
            .name("hapx-code-lsp-reader".to_owned())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    match read_message(&mut reader) {
                        Ok(Some(message)) => {
                            if sender.send(Incoming::Message(message)).is_err() {
                                return;
                            }
                        }
                        Ok(None) => {
                            let _ = sender.send(Incoming::Closed(
                                "the DevEco server closed its stdout".to_owned(),
                            ));
                            return;
                        }
                        Err(error) => {
                            let _ = sender.send(Incoming::Closed(format!(
                                "the DevEco server sent an invalid LSP frame: {error}"
                            )));
                            return;
                        }
                    }
                }
            })
            .map_err(|error| {
                kill_child(&mut child);
                Failure::failed(format!("failed to start the LSP reader: {error}"))
            })?;
        let root_uri = path_to_uri(&plan.project_root);
        let root_name = plan
            .project_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "project".to_owned());
        let mut session = Self {
            child: Some(child),
            stdin: Some(stdin),
            incoming,
            reader: Some(reader),
            next_id: 1,
            encoding: WireEncoding::Utf16,
            capabilities: Value::Null,
            ready: false,
            root_uri,
            root_name,
        };
        let result = session.initialize(
            plan,
            project_modules,
            bundle_name,
            toolchain_name,
            toolchain_sdk,
            cancel,
        )?;
        let capabilities = result.get("capabilities").cloned().unwrap_or(Value::Null);
        let encoding =
            WireEncoding::negotiated(capabilities.get("positionEncoding").and_then(Value::as_str))
                .map_err(Failure::unsupported)?;
        session.encoding = encoding;
        session.capabilities = capabilities;
        session
            .send(Message::Notification(Notification::new(
                "initialized".to_owned(),
                json!({}),
            )))
            .map_err(Failure::failed)?;
        Ok(session)
    }

    fn initialize(
        &mut self,
        plan: &QueryPlan,
        modules: &[String],
        bundle_name: &Option<String>,
        toolchain_name: &str,
        toolchain_sdk: &str,
        cancel: CancelToken,
    ) -> std::result::Result<Value, Failure> {
        let params = json!({
            "processId": std::process::id(),
            "clientInfo": { "name": "hapx", "version": env!("CARGO_PKG_VERSION") },
            "rootPath": plan.project_root.display().to_string(),
            "rootUri": self.root_uri,
            "workspaceFolders": [{ "uri": self.root_uri, "name": self.root_name }],
            "capabilities": client_capabilities(),
            "initializationOptions": {
                "hapx": {
                    "project": {
                        "root": plan.project_root.display().to_string(),
                        "bundleName": bundle_name,
                        "modules": modules,
                    },
                    "toolchain": {
                        "name": toolchain_name,
                        "sdk": toolchain_sdk,
                    },
                }
            },
            "trace": "off",
        });
        self.request("initialize", params, plan.initialize_timeout, &cancel)
            .map_err(|failure| Failure {
                status: failure.status,
                message: format!("DevEco initialize failed: {}", failure.message),
                code: failure.code,
            })
    }

    fn did_open(&mut self, plan: &QueryPlan) -> std::result::Result<(), String> {
        self.send(Message::Notification(Notification::new(
            "textDocument/didOpen".to_owned(),
            json!({
                "textDocument": {
                    "uri": plan.uri,
                    "languageId": language_id(&plan.file),
                    "version": 1,
                    "text": plan.content.text.as_ref(),
                }
            }),
        )))
    }

    fn wait_ready(
        &mut self,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> std::result::Result<bool, Failure> {
        if self.ready {
            return Ok(true);
        }
        if timeout.is_zero() {
            return Ok(false);
        }
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_cancelled() {
                return Err(Failure::cancelled(
                    "the query was cancelled before readiness",
                ));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(false);
            }
            match self.incoming.recv_timeout(remaining.min(POLL)) {
                Ok(Incoming::Message(Message::Notification(notification))) => {
                    if notification.method == "aceProject/onModuleInitFinish" {
                        self.ready = true;
                        return Ok(true);
                    }
                }
                Ok(Incoming::Message(Message::Request(request))) => {
                    self.answer_server_request(request)?;
                }
                Ok(Incoming::Message(Message::Response(_))) => {}
                Ok(Incoming::Closed(reason)) => return Err(Failure::failed(reason)),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Failure::failed("the DevEco reader stopped"));
                }
            }
        }
    }

    fn query(
        &mut self,
        plan: &QueryPlan,
        cancel: &CancelToken,
        warnings: &mut Vec<Warning>,
        session_complete: bool,
    ) -> std::result::Result<Option<QueryAnswer>, Failure> {
        let capability = match plan.kind {
            super::target::QueryKind::Hover => "hoverProvider",
            super::target::QueryKind::Definition => "definitionProvider",
            super::target::QueryKind::References => "referencesProvider",
            super::target::QueryKind::Symbols => "documentSymbolProvider",
            super::target::QueryKind::Completion => "completionProvider",
            super::target::QueryKind::Rename => "renameProvider",
            super::target::QueryKind::Symbol => {
                return Err(Failure::unsupported(
                    "the declaration name search is served by the in-process analysis index, not \
                     the DevEco workspace/symbol query",
                ));
            }
        };
        if !capability_enabled(&self.capabilities, capability) {
            return Err(Failure::unsupported(format!(
                "the DevEco session does not advertise {capability}"
            )));
        }
        if plan.kind == super::target::QueryKind::Completion {
            return self
                .completion(plan, cancel, warnings, session_complete)
                .map(Some);
        }
        if plan.kind == super::target::QueryKind::Rename {
            return self.rename(plan, cancel, warnings, session_complete);
        }
        let params = match plan.kind {
            super::target::QueryKind::Hover
            | super::target::QueryKind::Definition
            | super::target::QueryKind::References => {
                let Some(offset) = plan.position else {
                    return Err(Failure::failed("the query needs a validated --at position"));
                };
                let position = plan.coordinates.wire_position(offset, self.encoding);
                let mut params = json!({
                    "textDocument": { "uri": plan.uri },
                    "position": { "line": position.line, "character": position.character },
                });
                if plan.kind == super::target::QueryKind::References {
                    params["context"] = json!({
                        "includeDeclaration": plan.include_declaration,
                    });
                }
                params
            }
            super::target::QueryKind::Symbols => {
                json!({ "textDocument": { "uri": plan.uri } })
            }
            super::target::QueryKind::Symbol => {
                return Err(Failure::unsupported(
                    "the declaration name search is not a document-symbol query",
                ));
            }
            super::target::QueryKind::Completion | super::target::QueryKind::Rename => {
                unreachable!("completion and rename dispatch before the position params")
            }
        };
        let value = self.request(plan.kind.method(), params, plan.timeout, cancel)?;
        let mut store =
            TextStore::new(plan.file.clone(), std::sync::Arc::clone(&plan.content.text));
        match plan.kind {
            super::target::QueryKind::Hover => {
                parse_hover(&value, self.encoding, &plan.uri, &mut store, warnings)
                    .map_err(Failure::failed)
            }
            super::target::QueryKind::Definition | super::target::QueryKind::References => {
                parse_locations(&value, self.encoding, &mut store, warnings)
                    .map(Some)
                    .map_err(Failure::failed)
            }
            super::target::QueryKind::Symbols => {
                parse_symbols(&value, &plan.uri, self.encoding, &mut store, warnings)
                    .map(Some)
                    .map_err(Failure::failed)
            }
            super::target::QueryKind::Symbol => Err(Failure::unsupported(
                "the declaration name search is not a document-symbol query",
            )),
            super::target::QueryKind::Completion | super::target::QueryKind::Rename => {
                unreachable!("completion and rename are answered by their own methods")
            }
        }
    }

    /// `textDocument/completion` plus bounded `completionItem/resolve`.
    ///
    /// Resolve only fills details. The item's own edits are captured before the
    /// resolve request and restored when the resolved item omits them, so a
    /// server that answers a partial item cannot silently drop an edit.
    fn completion(
        &mut self,
        plan: &QueryPlan,
        cancel: &CancelToken,
        warnings: &mut Vec<Warning>,
        session_complete: bool,
    ) -> std::result::Result<QueryAnswer, Failure> {
        let Some(offset) = plan.position else {
            return Err(Failure::failed(
                "completion needs a validated --at position",
            ));
        };
        let position = plan.coordinates.wire_position(offset, self.encoding);
        let params = json!({
            "textDocument": { "uri": plan.uri },
            "position": { "line": position.line, "character": position.character },
            "context": { "triggerKind": 1 },
        });
        let value = self.request(
            super::target::QueryKind::Completion.method(),
            params,
            plan.timeout,
            cancel,
        )?;
        let (mut items, list_incomplete) = parse_completion_list(&value)?;
        let mut incomplete = list_incomplete || !session_complete;
        if provider_flag(&self.capabilities, "completionProvider", "resolveProvider") {
            let deadline = Instant::now().checked_add(plan.timeout);
            for (index, item) in items.iter_mut().enumerate() {
                if index >= MAX_RESOLVE_ITEMS {
                    incomplete = true;
                    convert::push_warning(
                        warnings,
                        "completion-resolve-budget",
                        format!(
                            "only the first {MAX_RESOLVE_ITEMS} completion items were resolved; later                              items keep their original edits and details"
                        ),
                    );
                    break;
                }
                if cancel.is_cancelled() {
                    return Err(Failure::cancelled("completionItem/resolve was cancelled"));
                }
                let remaining = deadline
                    .and_then(|deadline| deadline.checked_duration_since(Instant::now()))
                    .unwrap_or_default();
                if remaining.is_zero() {
                    incomplete = true;
                    convert::push_warning(
                        warnings,
                        "completion-resolve-timeout",
                        "the completion bound elapsed before every item was resolved; unresolved                          items keep their original edits and details",
                    );
                    break;
                }
                let original = item.clone();
                let Ok(params) = serde_json::to_value(&original) else {
                    continue;
                };
                match self.request("completionItem/resolve", params, remaining, cancel) {
                    Ok(value) if !value.is_null() => {
                        match serde_json::from_value::<lsp_types::CompletionItem>(value) {
                            Ok(mut resolved) => {
                                merge_completion_edits(&original, &mut resolved);
                                *item = resolved;
                            }
                            Err(error) => {
                                incomplete = true;
                                convert::push_warning(
                                    warnings,
                                    "completion-resolve-invalid",
                                    format!(
                                        "completionItem/resolve answered an invalid item: {error}"
                                    ),
                                );
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(failure) => {
                        incomplete = true;
                        if failure.status == Status::Cancelled {
                            return Err(failure);
                        }
                        convert::push_warning(
                            warnings,
                            "completion-resolve-failed",
                            format!(
                                "completionItem/resolve failed for {}: {}",
                                original.label, failure.message
                            ),
                        );
                    }
                }
            }
        }
        Ok(completion::answer(
            completion::CompletionAnswerInput {
                plan,
                uri: &plan.uri,
                encoding: self.encoding,
                items,
                is_incomplete: incomplete,
                server_view: true,
                session_complete,
                project_complete: session_complete,
                sdk_available: true,
            },
            warnings,
        ))
    }

    /// `textDocument/prepareRename` (when the server supports it) and
    /// `textDocument/rename`, projected into one read-only plan.
    fn rename(
        &mut self,
        plan: &QueryPlan,
        cancel: &CancelToken,
        warnings: &mut Vec<Warning>,
        session_complete: bool,
    ) -> std::result::Result<Option<QueryAnswer>, Failure> {
        let Some(new_name) = plan.new_name.as_deref() else {
            return Err(Failure::failed("rename needs --new-name NAME"));
        };
        let Some(offset) = plan.position else {
            return Err(Failure::failed("rename needs a validated --at position"));
        };
        let position = plan.coordinates.wire_position(offset, self.encoding);
        let params = json!({
            "textDocument": { "uri": plan.uri },
            "position": { "line": position.line, "character": position.character },
        });
        if provider_flag(&self.capabilities, "renameProvider", "prepareProvider") {
            let value = self.request(
                "textDocument/prepareRename",
                params.clone(),
                plan.timeout,
                cancel,
            )?;
            if value.is_null() {
                convert::push_warning(
                    warnings,
                    "rename-empty",
                    "the position does not resolve to a declaration the DevEco session can rename",
                );
                return Ok(None);
            }
        }
        let mut rename_params = params;
        rename_params["newName"] = json!(new_name);
        let value = self.request(
            super::target::QueryKind::Rename.method(),
            rename_params,
            plan.timeout,
            cancel,
        )?;
        if value.is_null() {
            convert::push_warning(
                warnings,
                "rename-empty",
                "the DevEco session answered no rename edit for the position",
            );
            return Ok(None);
        }
        let edit: lsp_types::WorkspaceEdit = serde_json::from_value(value).map_err(|error| {
            Failure::failed(format!(
                "textDocument/rename answered an invalid WorkspaceEdit: {error}"
            ))
        })?;
        let environment = PlanEnvironment {
            project_root: &plan.project_root,
            sdk_root: plan.sdk_root(),
            target_file: &plan.file,
            target_text: plan.content.text.as_ref(),
            target_source: plan.content.source,
            encoding: self.encoding,
            server_view: true,
            session_complete,
            project_complete: session_complete,
            sdk_available: true,
        };
        match edit_plan::build_workspace_edit(&edit, &environment, PlanMode::Strict) {
            Ok(planned) if !planned.changed => {
                convert::push_warning(
                    warnings,
                    "rename-noop",
                    format!("renaming to {new_name:?} would not change any file"),
                );
                Ok(None)
            }
            Ok(planned) => Ok(Some(QueryAnswer::Rename {
                new_name: new_name.to_owned(),
                plan: planned,
            })),
            Err(error) => Err(Failure::plan(&error)),
        }
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> std::result::Result<Value, Failure> {
        let id = RequestId::from(self.next_id);
        self.next_id += 1;
        self.send(Message::Request(Request::new(
            id.clone(),
            method.to_owned(),
            params,
        )))
        .map_err(Failure::failed)?;
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_cancelled() {
                self.cancel_request(&id);
                return Err(Failure::cancelled(format!("{method} was cancelled")));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.cancel_request(&id);
                // Give a cooperative server its short grace window; a server
                // that ignores the cancel is killed by `stop`.
                self.drain_grace(&id);
                return Err(Failure::timeout(format!(
                    "{method} did not answer within {} ms",
                    timeout.as_millis()
                )));
            }
            match self.incoming.recv_timeout(remaining.min(POLL)) {
                Ok(Incoming::Message(Message::Response(response))) => {
                    if response.id != id {
                        continue;
                    }
                    return match response.response_result {
                        Ok(value) => Ok(value),
                        Err(error) => Err(classify_error(Some(error.code), &error.message)),
                    };
                }
                Ok(Incoming::Message(Message::Notification(notification))) => {
                    if notification.method == "aceProject/onModuleInitFinish" {
                        self.ready = true;
                    }
                }
                Ok(Incoming::Message(Message::Request(request))) => {
                    self.answer_server_request(request)?;
                }
                Ok(Incoming::Closed(reason)) => {
                    return Err(Failure::failed(reason));
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(Failure::failed("the DevEco reader stopped"));
                }
            }
        }
    }

    fn drain_grace(&mut self, id: &RequestId) {
        let deadline = Instant::now() + CANCEL_GRACE;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            match self.incoming.recv_timeout(remaining) {
                Ok(Incoming::Message(Message::Response(response))) if response.id == *id => return,
                Ok(Incoming::Message(Message::Request(request))) => {
                    let _ = self.answer_server_request(request);
                }
                Ok(Incoming::Message(_)) => {}
                Ok(Incoming::Closed(_)) | Err(_) => return,
            }
        }
    }

    fn cancel_request(&mut self, id: &RequestId) {
        let _ = self.send(Message::Notification(Notification::new(
            "$/cancelRequest".to_owned(),
            json!({ "id": id }),
        )));
    }

    fn answer_server_request(&mut self, request: Request) -> std::result::Result<(), Failure> {
        let reply = match request.method.as_str() {
            "workspace/configuration" => {
                let count = request
                    .params
                    .get("items")
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                Value::Array(vec![Value::Null; count])
            }
            "workspace/workspaceFolders" => json!([{
                "uri": self.root_uri,
                "name": self.root_name,
            }]),
            "workspace/applyEdit" => json!({
                "applied": false,
                "failureReason": "hapx code is a read-only query; it never edits a project",
            }),
            "client/registerCapability"
            | "client/unregisterCapability"
            | "window/workDoneProgress/create"
            | "window/showMessageRequest" => Value::Null,
            "window/showDocument" => json!({ "success": false }),
            other => {
                return self
                    .send(Message::Response(Response::new_err(
                        request.id,
                        ErrorCode::MethodNotFound as i32,
                        format!("hapx code does not implement {other}"),
                    )))
                    .map_err(Failure::failed);
            }
        };
        self.send(Message::Response(Response::new_ok(request.id, reply)))
            .map_err(Failure::failed)
    }

    fn send(&mut self, message: Message) -> std::result::Result<(), String> {
        let stdin = self
            .stdin
            .as_mut()
            .ok_or_else(|| "the DevEco server stdin is closed".to_owned())?;
        message
            .write(stdin)
            .map_err(|error| format!("failed to write to the DevEco server: {error}"))
    }

    /// Bounded graceful stop, then kill. Returns a warning when the server did
    /// not stop within the bound.
    fn stop(&mut self, timeout: Duration) -> Option<Warning> {
        let mut warning = None;
        if self.stdin.is_some() {
            let shutdown = self.request(
                "shutdown",
                Value::Null,
                timeout.min(SHUTDOWN_WAIT),
                &CancelToken::new(),
            );
            if shutdown.is_err() {
                warning = Some(Warning::new(
                    "shutdown-timeout",
                    "the DevEco session did not answer shutdown within its bound; the process was \
                     killed",
                ));
            }
            let _ = self.send(Message::Notification(Notification::new(
                "exit".to_owned(),
                Value::Null,
            )));
            if let Some(child) = self.child.as_mut() {
                let deadline = Instant::now() + timeout.min(SHUTDOWN_WAIT);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) => {}
                    }
                    if Instant::now() >= deadline {
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
        self.kill();
        warning
    }

    fn kill(&mut self) {
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.kill();
    }
}

fn kill_child(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn classify_error(code: Option<i32>, message: &str) -> Failure {
    match code {
        Some(-32800 | -32801) => Failure::cancelled(message.to_owned()),
        Some(code) if code == ErrorCode::MethodNotFound as i32 => {
            Failure::unsupported(message.to_owned())
        }
        _ => Failure::failed(message.to_owned()),
    }
}

fn capability_enabled(capabilities: &Value, name: &str) -> bool {
    match capabilities.get(name) {
        Some(Value::Bool(enabled)) => *enabled,
        Some(Value::Object(_)) => true,
        _ => false,
    }
}

/// A boolean flag nested in one provider capability (`resolveProvider`,
/// `prepareProvider`). An absent flag is false.
fn provider_flag(capabilities: &Value, provider: &str, flag: &str) -> bool {
    capabilities
        .get(provider)
        .and_then(Value::as_object)
        .and_then(|provider| provider.get(flag))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Parse the two protocol completion shapes: a bare array (always complete) and
/// a `CompletionList` object with its own `isIncomplete`.
fn parse_completion_list(
    value: &Value,
) -> std::result::Result<(Vec<lsp_types::CompletionItem>, bool), Failure> {
    if value.is_null() {
        return Ok((Vec::new(), false));
    }
    let (items, incomplete) = if let Some(items) = value.as_array() {
        (items.clone(), false)
    } else if let Some(object) = value.as_object() {
        let items = object
            .get("items")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                Failure::failed("textDocument/completion answered an object without `items`")
            })?
            .clone();
        let incomplete = object
            .get("isIncomplete")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        (items, incomplete)
    } else {
        return Err(Failure::failed(
            "textDocument/completion answered a non-list value",
        ));
    };
    let items = items
        .into_iter()
        .map(|item| {
            serde_json::from_value::<lsp_types::CompletionItem>(item).map_err(|error| {
                Failure::failed(format!(
                    "textDocument/completion answered an invalid item: {error}"
                ))
            })
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok((items, incomplete))
}

/// Keep the edits a resolve answer omits: resolve is a detail query, never a
/// second edit source.
fn merge_completion_edits(
    original: &lsp_types::CompletionItem,
    resolved: &mut lsp_types::CompletionItem,
) {
    if resolved.text_edit.is_none() {
        resolved.text_edit = original.text_edit.clone();
    }
    if resolved.additional_text_edits.is_none() {
        resolved.additional_text_edits = original.additional_text_edits.clone();
    }
    if resolved.insert_text.is_none() {
        resolved.insert_text = original.insert_text.clone();
    }
    if resolved.insert_text_format.is_none() {
        resolved.insert_text_format = original.insert_text_format;
    }
    if resolved.data.is_none() {
        resolved.data = original.data.clone();
    }
}

fn client_capabilities() -> Value {
    json!({
        "general": { "positionEncodings": WireEncoding::offered() },
        "workspace": {
            "workspaceFolders": true,
            "configuration": true,
            "applyEdit": false,
        },
        "textDocument": {
            "synchronization": { "dynamicRegistration": false },
            "hover": { "contentFormat": ["markdown", "plaintext"] },
            "definition": { "linkSupport": false },
            "references": {},
            "documentSymbol": {
                "hierarchicalDocumentSymbolSupport": true,
                "symbolKind": { "valueSet": (1..=26).collect::<Vec<_>>() },
            },
            "completion": {
                "contextSupport": true,
                "completionItem": {
                    "snippetSupport": false,
                    "documentationFormat": ["markdown", "plaintext"],
                },
            },
            "rename": { "prepareSupport": true, "honorsChangeAnnotations": false },
        },
    })
}

pub(super) fn language_id(path: &std::path::Path) -> &'static str {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("ts") => "typescript",
        Some("js") => "javascript",
        Some("json5") => "json5",
        Some("json") => "json",
        _ => "ets",
    }
}

fn parse_hover(
    value: &Value,
    encoding: WireEncoding,
    uri: &str,
    store: &mut TextStore,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<Option<QueryAnswer>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let object = value
        .as_object()
        .ok_or_else(|| "textDocument/hover answered a non-object".to_owned())?;
    let contents = object
        .get("contents")
        .ok_or_else(|| "textDocument/hover answered without contents".to_owned())?;
    let contents = parse_hover_contents(contents)?;
    let protocol_range = object
        .get("range")
        .filter(|range| !range.is_null())
        .map(parse_wire_range)
        .transpose()?;
    let range = protocol_range.and_then(|range| store.range(uri, range, encoding, warnings));
    Ok(Some(QueryAnswer::Hover {
        contents,
        range,
        protocol_range,
    }))
}

fn parse_hover_contents(value: &Value) -> std::result::Result<HoverContents, String> {
    if let Some(value) = value.as_str() {
        return Ok(HoverContents {
            kind: "plaintext".to_owned(),
            value: value.to_owned(),
        });
    }
    if let Some(object) = value.as_object() {
        let kind = object
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("plaintext");
        let text = object
            .get("value")
            .and_then(Value::as_str)
            .ok_or_else(|| "hover contents object has no string value".to_owned())?;
        return Ok(HoverContents {
            kind: kind.to_owned(),
            value: text.to_owned(),
        });
    }
    if let Some(items) = value.as_array() {
        let mut kind = "plaintext";
        let mut parts = Vec::with_capacity(items.len());
        for item in items {
            if let Some(text) = item.as_str() {
                parts.push(text.to_owned());
                continue;
            }
            if let Some(object) = item.as_object() {
                kind = "markdown";
                let language = object
                    .get("language")
                    .and_then(Value::as_str)
                    .unwrap_or("text");
                let text = object
                    .get("value")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "hover language string has no value".to_owned())?;
                parts.push(format!("```{language}\n{text}\n```"));
                continue;
            }
            return Err("hover contents array holds an unsupported item".to_owned());
        }
        return Ok(HoverContents {
            kind: kind.to_owned(),
            value: parts.join("\n\n"),
        });
    }
    Err("hover contents has an unsupported shape".to_owned())
}

pub(super) fn parse_locations(
    value: &Value,
    encoding: WireEncoding,
    store: &mut TextStore,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<QueryAnswer, String> {
    if value.is_null() {
        return Ok(QueryAnswer::Locations {
            locations: Vec::new(),
        });
    }
    let values = match value {
        Value::Array(values) => values.clone(),
        Value::Object(_) => vec![value.clone()],
        _ => return Err("definition/references answered a non-location value".to_owned()),
    };
    let mut locations = Vec::with_capacity(values.len());
    for value in &values {
        let (uri, range) = parse_location(value)?;
        locations.push(convert::location_report(
            &uri, range, encoding, store, warnings,
        ));
    }
    Ok(QueryAnswer::Locations { locations })
}

fn parse_location(value: &Value) -> std::result::Result<(String, WireRange), String> {
    let object = value
        .as_object()
        .ok_or_else(|| "a location is not an object".to_owned())?;
    if let Some(uri) = object.get("targetUri").and_then(Value::as_str) {
        let range = object
            .get("targetSelectionRange")
            .or_else(|| object.get("targetRange"))
            .ok_or_else(|| "a LocationLink has no target range".to_owned())?;
        return Ok((uri.to_owned(), parse_wire_range(range)?));
    }
    let uri = object
        .get("uri")
        .and_then(Value::as_str)
        .ok_or_else(|| "a location has no uri".to_owned())?;
    let range = object
        .get("range")
        .ok_or_else(|| "a location has no range".to_owned())?;
    Ok((uri.to_owned(), parse_wire_range(range)?))
}

fn parse_wire_range(value: &Value) -> std::result::Result<WireRange, String> {
    let start = parse_wire_position(
        value
            .get("start")
            .ok_or_else(|| "a range has no start".to_owned())?,
    )?;
    let end = parse_wire_position(
        value
            .get("end")
            .ok_or_else(|| "a range has no end".to_owned())?,
    )?;
    Ok(WireRange { start, end })
}

fn parse_wire_position(value: &Value) -> std::result::Result<super::coords::WirePosition, String> {
    let line = value
        .get("line")
        .and_then(Value::as_u64)
        .and_then(|line| u32::try_from(line).ok())
        .ok_or_else(|| "a position has no valid line".to_owned())?;
    let character = value
        .get("character")
        .and_then(Value::as_u64)
        .and_then(|character| u32::try_from(character).ok())
        .ok_or_else(|| "a position has no valid character".to_owned())?;
    Ok(super::coords::WirePosition { line, character })
}

fn parse_symbols(
    value: &Value,
    uri: &str,
    encoding: WireEncoding,
    store: &mut TextStore,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<QueryAnswer, String> {
    if value.is_null() {
        return Ok(QueryAnswer::Symbols {
            symbols: Vec::new(),
        });
    }
    let values = value
        .as_array()
        .ok_or_else(|| "textDocument/documentSymbol answered a non-array".to_owned())?;
    let mut symbols = Vec::with_capacity(values.len());
    for value in values {
        symbols.push(parse_symbol(value, uri, encoding, store, warnings)?);
    }
    Ok(QueryAnswer::Symbols { symbols })
}

fn parse_symbol(
    value: &Value,
    uri: &str,
    encoding: WireEncoding,
    store: &mut TextStore,
    warnings: &mut Vec<Warning>,
) -> std::result::Result<SymbolReport, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "a document symbol is not an object".to_owned())?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "a document symbol has no name".to_owned())?
        .to_owned();
    let kind = object
        .get("kind")
        .and_then(Value::as_i64)
        .map(convert::symbol_kind_name_of)
        .unwrap_or_else(|| "unknown(0)".to_owned());
    // SymbolInformation carries `location`; DocumentSymbol carries ranges.
    if let Some(location) = object.get("location") {
        let (location_uri, protocol_range) = parse_location(location)?;
        return Ok(SymbolReport {
            name,
            detail: object
                .get("containerName")
                .and_then(Value::as_str)
                .map(str::to_owned),
            kind,
            range: store.range(&location_uri, protocol_range, encoding, warnings),
            selection_range: store.range(&location_uri, protocol_range, encoding, warnings),
            protocol_range,
            protocol_selection_range: protocol_range,
            children: Vec::new(),
        });
    }
    let protocol_range = parse_wire_range(
        object
            .get("range")
            .ok_or_else(|| "a document symbol has no range".to_owned())?,
    )?;
    let protocol_selection_range = object
        .get("selectionRange")
        .map(parse_wire_range)
        .transpose()?
        .unwrap_or(protocol_range);
    let children = object
        .get("children")
        .and_then(Value::as_array)
        .map(|children| {
            children
                .iter()
                .map(|child| parse_symbol(child, uri, encoding, store, warnings))
                .collect::<std::result::Result<Vec<_>, _>>()
        })
        .transpose()?
        .unwrap_or_default();
    Ok(SymbolReport {
        name,
        detail: object
            .get("detail")
            .and_then(Value::as_str)
            .map(str::to_owned),
        kind,
        range: store.range(uri, protocol_range, encoding, warnings),
        selection_range: store.range(uri, protocol_selection_range, encoding, warnings),
        protocol_range,
        protocol_selection_range,
        children,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capabilities_distinguish_false_absent_and_object() {
        let caps = json!({
            "hoverProvider": true,
            "definitionProvider": { "workDoneProgress": true },
            "referencesProvider": false,
        });
        assert!(capability_enabled(&caps, "hoverProvider"));
        assert!(capability_enabled(&caps, "definitionProvider"));
        assert!(!capability_enabled(&caps, "referencesProvider"));
        assert!(!capability_enabled(&caps, "documentSymbolProvider"));
    }

    #[test]
    fn hover_shapes_are_parsed() {
        assert_eq!(
            parse_hover_contents(&json!("hello")).unwrap().value,
            "hello"
        );
        assert_eq!(
            parse_hover_contents(&json!({ "kind": "markdown", "value": "**x**" }))
                .unwrap()
                .kind,
            "markdown"
        );
        assert!(
            parse_hover_contents(&json!([{ "language": "ets", "value": "const x = 1;" }])).is_ok()
        );
    }

    #[test]
    fn location_links_prefer_the_selection_range() {
        let (uri, range) = parse_location(&json!({
            "targetUri": "file:///a.ets",
            "targetRange": { "start": { "line": 0, "character": 0 }, "end": { "line": 2, "character": 0 } },
            "targetSelectionRange": { "start": { "line": 1, "character": 2 }, "end": { "line": 1, "character": 5 } },
        }))
        .unwrap();
        assert_eq!(uri, "file:///a.ets");
        assert_eq!(range.start.line, 1);
        assert_eq!(range.start.character, 2);
    }

    #[test]
    fn malformed_ranges_are_refused() {
        assert!(parse_wire_range(&json!({ "start": { "line": 0 } })).is_err());
        assert!(parse_wire_range(&json!({ "start": { "line": 0, "character": 0 } })).is_err());
    }
}
