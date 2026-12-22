// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Hermetic multi-connection dispatch tests for the user-global `lsp-host`
//!
//! Each case starts the real host on a temporary Unix socket, connects several
//! real clients and speaks standard LSP framing. Temporary projects are the
//! only fixtures; nothing reads the developer's home, a toolchain or the
//! network. The tests assert observable protocol behaviour: response ids,
//! per-connection overlays, server-request targeting and connection-local
//! cleanup. They do not inspect host internals.
#![cfg(unix)]

use std::{
    fs,
    io::BufReader,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use hapx::lsp::host::{
    Endpoint, HostOptions, HostReport, HostServer, IPC_SOCKET_FILE, ShutdownReason,
};
use lsp_server::{Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(10);

fn options() -> HostOptions {
    HostOptions {
        shutdown_timeout: Duration::from_secs(2),
        idle_timeout: None,
        verbose: false,
        watch_interrupt: false,
        budget: hapx::lsp::host::HostBudget::default(),
    }
}

/// `/tmp` keeps the AF_UNIX endpoint under SUN_LEN on macOS; the default
/// per-user temp directory plus `runtime/lsp-host.sock` is too long.
fn short_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("hx")
        .tempdir_in("/tmp")
        .unwrap()
}

struct Running {
    endpoint: Endpoint,
    stop: Arc<AtomicBool>,
    result: mpsc::Receiver<anyhow::Result<HostReport>>,
    handle: JoinHandle<()>,
}

impl Running {
    fn start(runtime: &Path) -> Self {
        Running::start_with(runtime, options())
    }

    fn start_with(runtime: &Path, options: HostOptions) -> Self {
        let server = HostServer::start(
            Endpoint::Unix(runtime.join(IPC_SOCKET_FILE)),
            runtime,
            options,
        )
        .expect("host starts");
        let endpoint = server.endpoint().clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let (sender, result) = mpsc::channel();
        let handle = thread::spawn(move || {
            let _ = sender.send(server.run(&stop_for_thread));
        });
        Self {
            endpoint,
            stop,
            result,
            handle,
        }
    }

    fn finish(self) -> HostReport {
        self.stop.store(true, Ordering::SeqCst);
        let report = self
            .result
            .recv_timeout(WAIT)
            .expect("the host stopped within the test budget")
            .expect("the host run succeeded");
        self.handle.join().expect("the host thread joined");
        report
    }
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Client {
    fn connect(endpoint: &Endpoint) -> Self {
        let Endpoint::Unix(path) = endpoint else {
            panic!("dispatch tests use IPC, got {endpoint:?}");
        };
        let stream = UnixStream::connect(path).expect("connect to the IPC endpoint");
        stream
            .set_read_timeout(Some(WAIT))
            .expect("read timeout applies");
        let writer = stream.try_clone().expect("clone the client stream");
        Self {
            reader: BufReader::new(stream),
            writer,
        }
    }

    fn send(&mut self, message: &Message) {
        message.write(&mut self.writer).expect("client write");
    }

    fn recv(&mut self) -> Message {
        arkts_lsp::server::read_message(&mut self.reader)
            .expect("client read")
            .expect("a server message")
    }

    fn initialize(&mut self, root: &Path, capabilities: Value) -> Response {
        let uri = arkts_lsp::text::path_to_uri(root);
        self.send(&Message::Request(Request::new(
            RequestId::from(1),
            "initialize".to_owned(),
            json!({
                "capabilities": capabilities,
                "workspaceFolders": [{ "uri": uri, "name": "fixture" }],
            }),
        )));
        loop {
            match self.recv() {
                Message::Response(response) if response.id == RequestId::from(1) => {
                    assert!(response.response_result.is_ok(), "initialize failed");
                    let result = response.response_result.as_ref().unwrap();
                    assert_eq!(result["serverInfo"]["name"], "hapx-lsp-host");
                    assert_eq!(
                        result["capabilities"]["experimental"]["hapx"]["maturity"],
                        "technical-preview"
                    );
                    // The initialize answer states the bases this connection
                    // attached; a reusing client reads completeness from here
                    let workspace = &result["capabilities"]["experimental"]["hapx"]["workspace"];
                    assert_eq!(
                        workspace["roots"][0],
                        root.canonicalize().unwrap().display().to_string()
                    );
                    let attached = workspace["attached"].as_array().expect("attached bases");
                    assert!(!attached.is_empty());
                    // The reusing client compares the base's analysis
                    // configuration with its own.
                    assert!(
                        attached[0]["sdkRoot"].is_string(),
                        "each attached base names its canonical SDK root: {}",
                        attached[0]
                    );
                    assert!(
                        attached[0]["toolchainRoot"].is_null()
                            || attached[0]["toolchainRoot"].is_string(),
                        "the optional DevEco root is a string or null: {}",
                        attached[0]
                    );
                    return response;
                }
                Message::Notification(notification)
                    if notification.method == "window/logMessage" => {}
                other => panic!("unexpected message before initialize response: {other:?}"),
            }
        }
    }

    fn initialize_without_workspace(&mut self) -> Response {
        self.send(&Message::Request(Request::new(
            RequestId::from(1),
            "initialize".to_owned(),
            json!({ "capabilities": {} }),
        )));
        loop {
            match self.recv() {
                Message::Response(response) if response.id == RequestId::from(1) => {
                    assert!(response.response_result.is_ok());
                    return response;
                }
                Message::Notification(notification)
                    if notification.method == "window/logMessage" => {}
                other => panic!("unexpected message before initialize response: {other:?}"),
            }
        }
    }

    fn send_initialized(&mut self) {
        self.send(&Message::Notification(Notification::new(
            "initialized".to_owned(),
            json!({}),
        )));
    }

    fn open(&mut self, path: &Path, version: i32, text: &str) {
        self.send(&Message::Notification(Notification::new(
            "textDocument/didOpen".to_owned(),
            json!({
                "textDocument": {
                    "uri": arkts_lsp::text::path_to_uri(path),
                    "languageId": "typescript",
                    "version": version,
                    "text": text,
                }
            }),
        )));
    }

    fn change_full(&mut self, path: &Path, version: i32, text: &str) {
        self.send(&Message::Notification(Notification::new(
            "textDocument/didChange".to_owned(),
            json!({
                "textDocument": {
                    "uri": arkts_lsp::text::path_to_uri(path),
                    "version": version,
                },
                "contentChanges": [{ "text": text }],
            }),
        )));
    }

    fn request(&mut self, id: i32, method: &str, params: Value) {
        self.send(&Message::Request(Request::new(
            RequestId::from(id),
            method.to_owned(),
            params,
        )));
    }

    /// The `hapx/hostStatus` answer for this connection.
    fn host_status(&mut self, id: i32) -> Value {
        self.request(id, "hapx/hostStatus", Value::Null);
        let (response, _) = self.response(id);
        response.response_result.expect("the host status answer")
    }

    fn cancel(&mut self, id: i32) {
        self.send(&Message::Notification(Notification::new(
            "$/cancelRequest".to_owned(),
            json!({ "id": id }),
        )));
    }

    /// Read frames until the response with `id` arrives; return the response
    /// and every `$/progress` notification observed on the way.
    fn response(&mut self, id: i32) -> (Response, Vec<Notification>) {
        let mut progress = Vec::new();
        loop {
            match self.recv() {
                Message::Response(response) if response.id == RequestId::from(id) => {
                    return (response, progress);
                }
                Message::Notification(notification)
                    if notification.method == "window/logMessage"
                        || notification.method == "$/progress" =>
                {
                    if notification.method == "$/progress" {
                        progress.push(notification);
                    }
                }
                Message::Request(request) => {
                    panic!("unexpected server request while waiting for response: {request:?}");
                }
                other => panic!("unexpected message while waiting for response {id}: {other:?}"),
            }
        }
    }

    /// Read exactly `count` server requests, ignoring notifications.
    fn server_requests(&mut self, count: usize) -> Vec<Request> {
        let mut requests = Vec::new();
        while requests.len() < count {
            match self.recv() {
                Message::Request(request) => requests.push(request),
                Message::Notification(_) => {}
                other => panic!("unexpected message while collecting server requests: {other:?}"),
            }
        }
        requests
    }

    fn respond(&mut self, request: &Request, result: Value) {
        self.send(&Message::Response(Response::new_ok(
            request.id.clone(),
            result,
        )));
    }

    fn shutdown(&mut self, id: i32) {
        self.send(&Message::Request(Request::new(
            RequestId::from(id),
            "shutdown".to_owned(),
            Value::Null,
        )));
        let (response, _) = self.response(id);
        assert_eq!(response.response_result.ok(), Some(Value::Null));
        self.send(&Message::Notification(Notification::new(
            "exit".to_owned(),
            Value::Null,
        )));
    }

    fn finish(mut self, id: i32) {
        self.shutdown(id);
        loop {
            match arkts_lsp::server::read_message(&mut self.reader) {
                Ok(None) => return,
                Ok(Some(_)) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) =>
                {
                    panic!("the server kept the connection open: {error}");
                }
                Err(_) => return,
            }
        }
    }
}

struct Project {
    _temp: tempfile::TempDir,
    root: PathBuf,
    index: PathBuf,
}

impl Project {
    fn new(symbol: &str) -> Self {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("project");
        fs::create_dir_all(&root).expect("project root");
        let root = root.canonicalize().expect("canonical project root");
        let project = Self {
            _temp: temp,
            index: root.join("entry/src/main/ets/pages/Index.ets"),
            root,
        };
        project.write(
            "build-profile.json5",
            "{\n  \"app\": { \"signingConfigs\": [] },\n  \"modules\": [\n    {\n      \
             \"name\": \"entry\",\n      \"srcPath\": \"./entry\",\n      \"targets\": [\n        \
             { \"name\": \"default\" }\n      ]\n    }\n  ]\n}\n",
        );
        project.write(
            "entry/src/main/module.json5",
            "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \
             \"srcEntry\": \"./ets/pages/Index\",\n  \"deviceTypes\": [\"phone\"]\n}\n",
        );
        project.write(
            "entry/src/main/ets/pages/Index.ets",
            &format!("export function {symbol}(): number {{\n  return 1;\n}}\n"),
        );
        project
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn index(&self) -> &Path {
        &self.index
    }

    fn write(&self, relative: &str, text: &str) {
        let path = self.root.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("fixture parent directory");
        }
        fs::write(path, text).expect("fixture file");
    }
}

fn names_from_symbols(value: &Value) -> Vec<String> {
    let mut names = Vec::new();
    let items = value.as_array().cloned().unwrap_or_else(|| {
        value
            .get("items")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    });
    for item in items {
        if let Some(name) = item.get("name").and_then(Value::as_str) {
            names.push(name.to_owned());
        }
    }
    names
}

fn progress_token(notification: &Notification) -> Option<Value> {
    notification.params.get("token").cloned()
}

#[test]
fn two_connections_keep_overlays_and_same_request_ids_isolated() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let project = Project::new("alpha");
    let mut first = Client::connect(&host.endpoint);
    let mut second = Client::connect(&host.endpoint);
    first.initialize(project.root(), json!({}));
    second.initialize(project.root(), json!({}));

    // Same URI and same client version, different unsaved text. The same
    // request id on both connections must stay connection-local.
    // CRLF and a non-ASCII comment: the overlay path must not depend on the
    // client's line endings or on ASCII-only text.
    let broken = "// 中文 emoji 😀\r\nexport function broken( {\r\n";
    let clean = "// 中文 emoji 😀\r\nexport function clean(): number {\r\n  return 1;\r\n}\r\n";
    first.open(project.index(), 1, broken);
    second.open(project.index(), 1, clean);
    first.request(
        7,
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": arkts_lsp::text::path_to_uri(project.index()) } }),
    );
    second.request(
        7,
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": arkts_lsp::text::path_to_uri(project.index()) } }),
    );
    let (first_report, _) = first.response(7);
    let (second_report, _) = second.response(7);
    let first_result = first_report.response_result.expect("first report");
    let second_result = second_report.response_result.expect("second report");
    assert!(
        !first_result["items"]
            .as_array()
            .unwrap_or(&Vec::new())
            .is_empty(),
        "the broken overlay has diagnostics: {first_result}"
    );
    assert_eq!(
        second_result["items"].as_array().map(Vec::len),
        Some(0),
        "the other connection's clean overlay has none: {second_result}"
    );
    let first_id = first_result["resultId"].as_str().expect("first result id");
    let second_id = second_result["resultId"]
        .as_str()
        .expect("second result id");
    assert_ne!(
        first_id, second_id,
        "two connection-local reports must not share a result id"
    );

    // One connection's edit moves only its own view. The old result id no
    // longer names the new report, so the same connection gets a full report.
    first.change_full(project.index(), 2, clean);
    first.request(
        8,
        "textDocument/diagnostic",
        json!({
            "textDocument": { "uri": arkts_lsp::text::path_to_uri(project.index()) },
            "previousResultId": first_id,
        }),
    );
    let (changed, _) = first.response(8);
    let changed = changed.response_result.expect("changed report");
    assert_eq!(changed["items"].as_array().map(Vec::len), Some(0));
    assert_ne!(changed["resultId"].as_str(), Some(first_id));

    // Finishing the first session must not disturb the second one.
    first.finish(9);
    second.request(10, "workspace/symbol", json!({ "query": "clean" }));
    let (symbols, _) = second.response(10);
    let names = names_from_symbols(&symbols.response_result.expect("symbols"));
    assert!(
        names.iter().any(|name| name == "clean"),
        "the surviving connection still answers: {names:?}"
    );
    second.finish(11);

    let report = host.finish();
    assert_eq!(report.connections, 2);
    assert_eq!(report.reason, ShutdownReason::Stopped);
}

#[test]
fn host_status_is_a_read_only_view_of_the_one_shared_host() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let project = Project::new("statusSymbol");
    let mut first = Client::connect(&host.endpoint);
    let mut second = Client::connect(&host.endpoint);
    let initialized = first.initialize(project.root(), json!({}));
    second.initialize(project.root(), json!({}));
    let capabilities = &initialized.response_result.expect("initialize result")["capabilities"];
    assert!(
        capabilities.get("hostStatus").is_none(),
        "hapx/hostStatus must not be advertised as a capability: {capabilities}"
    );
    assert!(
        !capabilities.to_string().contains("hapx/hostStatus"),
        "the capability answer never names the custom diagnostic method: {capabilities}"
    );

    let status = first.host_status(80);
    assert_eq!(status["pid"], std::process::id());
    assert_eq!(status["transport"], "ipc");
    assert_eq!(
        status["endpoint"],
        format!("unix:{}", runtime.join(IPC_SOCKET_FILE).display())
    );
    assert_eq!(status["sessions"], 2, "{status}");
    assert_eq!(status["contexts"], 1, "{status}");
    assert_eq!(
        status["sessionDetails"].as_array().map(Vec::len),
        Some(2),
        "each connection has its own session record: {status}"
    );
    let context = &status["contextDetails"][0];
    assert_eq!(
        context["root"],
        project.root().display().to_string(),
        "{status}"
    );
    assert_eq!(
        context["compilerSettings"]["strictNullChecks"], true,
        "the default ArkTS setting is reported on the base: {context}"
    );
    assert_eq!(context["compilerSettings"]["source"], "arkts-default");
    assert!(
        context["inputBytes"].as_u64().unwrap_or(0) > 0,
        "the shared base published its input table: {status}"
    );
    assert!(
        status["sharedInputs"]["uniqueTextBytes"]
            .as_u64()
            .unwrap_or(0)
            > 0,
        "the shared content cache accounts its physical payload: {status}"
    );
    assert!(
        status["sharedSdk"]["loads"].as_u64().unwrap_or(0) >= 1,
        "the SDK model was loaded for the shared base: {status}"
    );
    assert!(
        status["uptimeMs"].as_u64().is_some(),
        "the host process reports its uptime: {status}"
    );
    assert_eq!(status["inflightSnapshots"], 0, "{status}");

    // The request is a view: a second call on either connection must not move
    // the metering or the host/session structure (only uptime advances).
    let second_view = second.host_status(81);
    let comparable = |value: &Value| {
        let mut value = value.clone();
        value.as_object_mut().unwrap().remove("uptimeMs");
        value
    };
    assert_eq!(comparable(&status), comparable(&second_view));
    let after = first.host_status(82);
    assert_eq!(comparable(&status), comparable(&after));

    // Two connections may read the host status concurrently; the host state
    // lock serializes them and neither the shape nor the counters drift.
    first.request(87, "hapx/hostStatus", Value::Null);
    second.request(87, "hapx/hostStatus", Value::Null);
    let (first_concurrent, _) = first.response(87);
    let first_concurrent = first_concurrent
        .response_result
        .expect("the first concurrent status");
    let (second_concurrent, _) = second.response(87);
    let second_concurrent = second_concurrent
        .response_result
        .expect("the second concurrent status");
    assert_eq!(
        comparable(&first_concurrent),
        comparable(&second_concurrent)
    );

    // Closing one session leaves the shared context and the peer alive.
    first.finish(83);
    let surviving = second.host_status(84);
    assert_eq!(surviving["sessions"], 1, "{surviving}");
    assert_eq!(surviving["contexts"], 1, "{surviving}");
    second.request(85, "workspace/symbol", json!({ "query": "status" }));
    let (symbols, _) = second.response(85);
    assert!(
        names_from_symbols(&symbols.response_result.expect("symbols"))
            .iter()
            .any(|name| name == "statusSymbol")
    );
    second.finish(86);
    let report = host.finish();
    assert_eq!(report.connections, 2);
    assert_eq!(report.contexts_released, 1);
}

#[test]
fn server_requests_and_progress_go_only_to_their_connection() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let first_project = Project::new("firstSymbol");
    let second_project = Project::new("secondSymbol");
    let mut first = Client::connect(&host.endpoint);
    let mut second = Client::connect(&host.endpoint);
    let capabilities = json!({
        "workspace": {
            "configuration": true,
            "didChangeWatchedFiles": { "dynamicRegistration": true },
        },
        "window": { "workDoneProgress": true },
    });
    first.initialize(first_project.root(), capabilities.clone());
    second.initialize(second_project.root(), capabilities);
    first.send_initialized();
    second.send_initialized();

    let first_requests = first.server_requests(3);
    let second_requests = second.server_requests(3);
    let first_prefix = first_requests[0].id.clone();
    let second_prefix = second_requests[0].id.clone();
    assert_ne!(
        first_prefix, second_prefix,
        "two connections must not share a server request id"
    );
    for request in &first_requests {
        let id = format!("{:?}", request.id);
        assert!(
            id.contains("hapx-host-0-"),
            "first connection's server id is namespaced: {id}"
        );
    }
    for request in &second_requests {
        let id = format!("{:?}", request.id);
        assert!(
            id.contains("hapx-host-1-"),
            "second connection's server id is namespaced: {id}"
        );
    }
    let methods: Vec<&str> = first_requests
        .iter()
        .map(|request| request.method.as_str())
        .collect();
    assert!(methods.contains(&"workspace/configuration"), "{methods:?}");
    assert!(
        methods.contains(&"client/registerCapability"),
        "{methods:?}"
    );
    assert!(
        methods.contains(&"window/workDoneProgress/create"),
        "{methods:?}"
    );

    // A response from the wrong connection to the first connection's
    // configuration id must be ignored; the real connection's response is the
    // one that completes the handshake.
    let configuration = first_requests
        .iter()
        .find(|request| request.method == "workspace/configuration")
        .expect("configuration request");
    second.send(&Message::Response(Response::new_ok(
        configuration.id.clone(),
        json!([{ "from": "wrong connection" }]),
    )));

    let mut progress = Vec::new();
    for request in &first_requests {
        let result = if request.method == "workspace/configuration" {
            json!([{}])
        } else {
            Value::Null
        };
        first.respond(request, result);
        if request.method == "window/workDoneProgress/create" {
            // The create answer releases the two progress frames.
            for _ in 0..2 {
                match first.recv() {
                    Message::Notification(notification) if notification.method == "$/progress" => {
                        progress.push(notification)
                    }
                    other => panic!("expected the create progress, got {other:?}"),
                }
            }
        }
    }
    for request in &second_requests {
        let result = if request.method == "workspace/configuration" {
            json!([{}])
        } else {
            Value::Null
        };
        second.respond(request, result);
        if request.method == "window/workDoneProgress/create" {
            for _ in 0..2 {
                match second.recv() {
                    Message::Notification(notification) if notification.method == "$/progress" => {
                        // The progress token is namespaced per connection.
                        assert_eq!(
                            progress_token(&notification),
                            Some(json!("hapx-host-1-ready"))
                        );
                    }
                    other => panic!("expected the second connection's progress, got {other:?}"),
                }
            }
        }
    }
    for notification in &progress {
        assert_eq!(
            progress_token(notification),
            Some(json!("hapx-host-0-ready"))
        );
    }

    // Same numeric progress tokens on both connections must not mix their
    // partial results: each chunk names a symbol from its own workspace.
    first.request(
        21,
        "workspace/symbol",
        json!({
            "query": "Symbol",
            "workDoneToken": 1,
            "partialResultToken": 1,
        }),
    );
    second.request(
        21,
        "workspace/symbol",
        json!({
            "query": "Symbol",
            "workDoneToken": 1,
            "partialResultToken": 1,
        }),
    );
    let (first_response, first_progress) = first.response(21);
    let (second_response, second_progress) = second.response(21);
    assert_eq!(first_response.id, RequestId::from(21));
    assert_eq!(second_response.id, RequestId::from(21));
    let first_names: Vec<String> = first_progress
        .iter()
        .flat_map(|notification| names_from_symbols(&notification.params["value"]))
        .collect();
    let second_names: Vec<String> = second_progress
        .iter()
        .flat_map(|notification| names_from_symbols(&notification.params["value"]))
        .collect();
    assert!(
        first_names.iter().any(|name| name == "firstSymbol"),
        "{first_names:?}"
    );
    assert!(
        !first_names.iter().any(|name| name == "secondSymbol"),
        "the first connection must not see the second workspace: {first_names:?}"
    );
    assert!(
        second_names.iter().any(|name| name == "secondSymbol"),
        "{second_names:?}"
    );
    assert!(
        !second_names.iter().any(|name| name == "firstSymbol"),
        "the second connection must not see the first workspace: {second_names:?}"
    );
    for notification in first_progress.iter().chain(second_progress.iter()) {
        assert_eq!(progress_token(notification), Some(json!(1)));
    }

    first.finish(22);
    second.finish(23);
    assert_eq!(host.finish().connections, 2);
}

#[test]
fn workspace_folders_are_per_connection_and_cancellation_stays_local() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let first_project = Project::new("alphaSymbol");
    let second_project = Project::new("betaSymbol");
    let mut first = Client::connect(&host.endpoint);
    let mut second = Client::connect(&host.endpoint);
    first.initialize(first_project.root(), json!({}));
    second.initialize(second_project.root(), json!({}));

    first.request(31, "workspace/symbol", json!({ "query": "Symbol" }));
    second.request(31, "workspace/symbol", json!({ "query": "Symbol" }));
    let (first_answer, _) = first.response(31);
    let (second_answer, _) = second.response(31);
    let first_names = names_from_symbols(&first_answer.response_result.expect("first symbols"));
    let second_names = names_from_symbols(&second_answer.response_result.expect("second symbols"));
    assert!(first_names.iter().any(|name| name == "alphaSymbol"));
    assert!(!first_names.iter().any(|name| name == "betaSymbol"));
    assert!(second_names.iter().any(|name| name == "betaSymbol"));
    assert!(!second_names.iter().any(|name| name == "alphaSymbol"));

    // The first connection adds the second project to its own workspace. The
    // shared base is reused, but only the first connection's view grows.
    first.send(&Message::Notification(Notification::new(
        "workspace/didChangeWorkspaceFolders".to_owned(),
        json!({
            "event": {
                "added": [{
                    "uri": arkts_lsp::text::path_to_uri(second_project.root()),
                    "name": "second",
                }],
                "removed": [],
            }
        }),
    )));
    first.request(32, "workspace/symbol", json!({ "query": "Symbol" }));
    second.request(32, "workspace/symbol", json!({ "query": "Symbol" }));
    let (first_answer, _) = first.response(32);
    let (second_answer, _) = second.response(32);
    let first_names = names_from_symbols(&first_answer.response_result.expect("merged symbols"));
    let second_names = names_from_symbols(&second_answer.response_result.expect("second symbols"));
    assert!(first_names.iter().any(|name| name == "alphaSymbol"));
    assert!(first_names.iter().any(|name| name == "betaSymbol"));
    assert_eq!(second_names, vec!["betaSymbol"]);

    // Cancellation is a connection-local domain: cancelling the first
    // connection's id 41 leaves the second connection's request with the same
    // id intact.
    first.request(
        41,
        "workspace/symbol",
        json!({ "query": "Symbol", "workDoneToken": 9 }),
    );
    first.cancel(41);
    second.request(
        41,
        "workspace/symbol",
        json!({ "query": "Symbol", "workDoneToken": 9 }),
    );
    let (second_answer, second_progress) = second.response(41);
    let second_names = names_from_symbols(
        &second_answer
            .response_result
            .expect("second symbols after cancel"),
    );
    assert_eq!(second_names, vec!["betaSymbol"]);
    for notification in &second_progress {
        assert_eq!(progress_token(notification), Some(json!(9)));
    }
    // The first connection's request either observed the cancellation or
    // completed before it; both are protocol-legal. What matters is that its
    // cancellation did not reach the other connection.
    let (first_answer, _) = first.response(41);
    assert_eq!(first_answer.id, RequestId::from(41));

    first.finish(42);
    second.finish(43);
    assert_eq!(host.finish().connections, 2);
}

#[test]
fn closing_one_connection_keeps_the_shared_base_and_other_session_alive() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let project = Project::new("sharedSymbol");
    let mut first = Client::connect(&host.endpoint);
    let mut second = Client::connect(&host.endpoint);
    first.initialize(project.root(), json!({}));
    second.initialize(project.root(), json!({}));
    first.open(project.index(), 1, "export function sharedSymbol( {\n");
    first.request(
        51,
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": arkts_lsp::text::path_to_uri(project.index()) } }),
    );
    let (first_report, _) = first.response(51);
    assert!(
        !first_report.response_result.expect("first report")["items"]
            .as_array()
            .unwrap_or(&Vec::new())
            .is_empty()
    );
    first.finish(52);

    // The second connection still answers from the shared project after the
    // first connection's overlay and session are gone.
    second.request(53, "workspace/symbol", json!({ "query": "shared" }));
    let (symbols, _) = second.response(53);
    let names = names_from_symbols(&symbols.response_result.expect("symbols"));
    assert!(names.iter().any(|name| name == "sharedSymbol"), "{names:?}");
    second.finish(54);

    let report = host.finish();
    assert_eq!(report.connections, 2);
}

#[test]
fn invalid_initialize_closes_only_its_connection() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let project = Project::new("survivor");
    let mut bad = Client::connect(&host.endpoint);
    bad.send(&Message::Request(Request::new(
        RequestId::from(1),
        "initialize".to_owned(),
        json!({ "capabilities": {}, "workspaceFolders": "not-an-array" }),
    )));
    let Message::Response(response) = bad.recv() else {
        panic!("expected an initialize error response");
    };
    let error = response
        .response_result
        .expect_err("invalid params are refused");
    assert_eq!(error.code, lsp_server::ErrorCode::InvalidParams as i32);
    loop {
        match arkts_lsp::server::read_message(&mut bad.reader) {
            Ok(None) => break,
            Ok(Some(_)) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                panic!("the refused connection stayed open: {error}");
            }
            Err(_) => break,
        }
    }

    let mut good = Client::connect(&host.endpoint);
    good.initialize(project.root(), json!({}));
    good.request(2, "workspace/symbol", json!({ "query": "survivor" }));
    let (symbols, _) = good.response(2);
    let names = names_from_symbols(&symbols.response_result.expect("symbols"));
    assert!(names.iter().any(|name| name == "survivor"), "{names:?}");
    good.finish(3);
    let report = host.finish();
    assert_eq!(report.connections, 2);
}

#[test]
fn a_rootless_connection_is_detached_and_borrows_no_other_project() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let project = Project::new("ownedSymbol");
    let mut attached = Client::connect(&host.endpoint);
    let mut detached = Client::connect(&host.endpoint);
    attached.initialize(project.root(), json!({}));
    detached.initialize_without_workspace();

    detached.request(61, "workspace/symbol", json!({ "query": "ownedSymbol" }));
    let (detached_symbols, _) = detached.response(61);
    assert_eq!(
        names_from_symbols(&detached_symbols.response_result.expect("detached symbols")),
        Vec::<String>::new(),
        "a rootless connection does not borrow another connection's project"
    );
    detached.request(
        62,
        "textDocument/diagnostic",
        json!({ "textDocument": { "uri": arkts_lsp::text::path_to_uri(project.index()) } }),
    );
    let (detached_report, _) = detached.response(62);
    let report = detached_report.response_result.expect("detached report");
    assert_eq!(report["items"].as_array().map(Vec::len), Some(0));

    attached.request(63, "workspace/symbol", json!({ "query": "ownedSymbol" }));
    let (attached_symbols, _) = attached.response(63);
    let names = names_from_symbols(&attached_symbols.response_result.expect("attached symbols"));
    assert!(names.iter().any(|name| name == "ownedSymbol"), "{names:?}");

    attached.finish(64);
    detached.finish(65);
    assert_eq!(host.finish().connections, 2);
}

#[test]
fn position_encoding_is_negotiated_per_connection() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let project = Project::new("encodedSymbol");
    let root_uri = arkts_lsp::text::path_to_uri(project.root());

    let mut unsupported = Client::connect(&host.endpoint);
    unsupported.send(&Message::Request(Request::new(
        RequestId::from(1),
        "initialize".to_owned(),
        json!({
            "capabilities": { "general": { "positionEncodings": ["utf-8"] } },
            "workspaceFolders": [{ "uri": root_uri, "name": "fixture" }],
        }),
    )));
    let Message::Response(response) = unsupported.recv() else {
        panic!("expected an initialize error response");
    };
    let error = response
        .response_result
        .expect_err("a client that only offers utf-8 is refused");
    assert_eq!(error.code, lsp_server::ErrorCode::InvalidParams as i32);
    assert!(error.message.contains("utf-8"), "{}", error.message);
    assert!(error.message.contains("utf-16"), "{}", error.message);
    loop {
        match arkts_lsp::server::read_message(&mut unsupported.reader) {
            Ok(None) => break,
            Ok(Some(_)) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                panic!("the refused encoding connection stayed open: {error}");
            }
            Err(_) => break,
        }
    }

    let mut good = Client::connect(&host.endpoint);
    let response = good.initialize(
        project.root(),
        json!({ "general": { "positionEncodings": ["utf-8", "utf-16"] } }),
    );
    let result = response.response_result.expect("initialize result");
    assert_eq!(result["capabilities"]["positionEncoding"], "utf-16");
    good.request(2, "workspace/symbol", json!({ "query": "encoded" }));
    let (symbols, _) = good.response(2);
    let names = names_from_symbols(&symbols.response_result.expect("symbols"));
    assert!(
        names.iter().any(|name| name == "encodedSymbol"),
        "{names:?}"
    );
    good.finish(3);
    assert_eq!(host.finish().connections, 2);
}

#[test]
fn workspace_answers_stay_inside_a_subdirectory_root() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let project = Project::new("insideSymbol");
    project.write(
        "entry/src/main/ets/common/Other.ets",
        "export function outsideSymbol( {\n",
    );
    let pages = project.root().join("entry/src/main/ets/pages");
    let outside_uri =
        arkts_lsp::text::path_to_uri(&project.root().join("entry/src/main/ets/common/Other.ets"));
    let mut client = Client::connect(&host.endpoint);
    client.initialize(&pages, json!({}));

    client.request(71, "workspace/symbol", json!({ "query": "Symbol" }));
    let (symbols, _) = client.response(71);
    let names = names_from_symbols(&symbols.response_result.expect("symbols"));
    assert!(names.iter().any(|name| name == "insideSymbol"), "{names:?}");
    assert!(
        !names.iter().any(|name| name == "outsideSymbol"),
        "a symbol in the parent project but outside the advertised root is not this workspace: {names:?}"
    );

    // Give the in-root document a diagnostic too, so the report cannot pass
    // merely because it was empty.
    client.open(project.index(), 1, "export function insideSymbol( {\n");
    client.request(
        72,
        "workspace/diagnostic",
        json!({ "previousResultIds": [] }),
    );
    let (report, _) = client.response(72);
    let report = report.response_result.expect("workspace diagnostic report");
    let items = report["items"].as_array().expect("items array");
    assert!(
        !items.is_empty(),
        "the in-root diagnostic is reported: {report}"
    );
    assert!(
        items.iter().any(|item| item["uri"].as_str()
            == Some(arkts_lsp::text::path_to_uri(project.index()).as_str())),
        "the in-root document is present: {report}"
    );
    for item in items {
        assert_ne!(
            item["uri"].as_str(),
            Some(outside_uri.as_str()),
            "a report outside the advertised root must be filtered: {item}"
        );
    }
    client.finish(73);
    assert_eq!(host.finish().connections, 1);
}

#[test]
fn foreign_watched_files_and_saves_do_not_reload_another_connection() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let first_project = Project::new("alphaSymbol");
    let second_project = Project::new("betaSymbol");
    let mut first = Client::connect(&host.endpoint);
    let mut second = Client::connect(&host.endpoint);
    let mut detached = Client::connect(&host.endpoint);
    first.initialize(first_project.root(), json!({}));
    second.initialize(second_project.root(), json!({}));
    detached.initialize_without_workspace();

    // A watched-file event from the first connection that names the second
    // connection's file must not reload the second base.
    second_project.write(
        "entry/src/main/ets/pages/Index.ets",
        "export function crossSymbol(): number {\n  return 2;\n}\n",
    );
    first.send(&Message::Notification(Notification::new(
        "workspace/didChangeWatchedFiles".to_owned(),
        json!({
            "changes": [{
                "uri": arkts_lsp::text::path_to_uri(second_project.index()),
                "type": 2,
            }]
        }),
    )));
    second.request(81, "workspace/symbol", json!({ "query": "Symbol" }));
    let (second_symbols, _) = second.response(81);
    let second_names = names_from_symbols(&second_symbols.response_result.expect("second symbols"));
    assert_eq!(second_names, vec!["betaSymbol"]);

    // A detached/foreign didSave is a version record for its own connection,
    // not a shared disk observation for the path's real owner.
    first_project.write(
        "entry/src/main/ets/pages/Index.ets",
        "export function savedCrossSymbol(): number {\n  return 3;\n}\n",
    );
    second.open(
        first_project.index(),
        1,
        "export function overlay(): void {}\n",
    );
    second.send(&Message::Notification(Notification::new(
        "textDocument/didSave".to_owned(),
        json!({ "textDocument": { "uri": arkts_lsp::text::path_to_uri(first_project.index()) } }),
    )));
    first.request(82, "workspace/symbol", json!({ "query": "Symbol" }));
    let (first_symbols, _) = first.response(82);
    let first_names = names_from_symbols(&first_symbols.response_result.expect("first symbols"));
    assert_eq!(first_names, vec!["alphaSymbol"]);

    first.finish(83);
    second.finish(84);
    detached.finish(85);
    assert_eq!(host.finish().connections, 3);
}

#[test]
fn an_explicit_unload_only_affects_its_connection_and_reload_resumes_it() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let project = Project::new("leasedSymbol");
    let mut leaving = Client::connect(&host.endpoint);
    let mut staying = Client::connect(&host.endpoint);
    leaving.initialize(project.root(), json!({}));
    staying.initialize(project.root(), json!({}));

    let root_uri = arkts_lsp::text::path_to_uri(project.root());
    leaving.request(
        61,
        "workspace/executeCommand",
        json!({ "command": "arkts.unloadProject", "arguments": [{ "uri": root_uri }] }),
    );
    let (response, _) = leaving.response(61);
    let result = response.response_result.expect("unload report");
    assert_eq!(result["alreadyUnloaded"], false, "{result}");
    assert_eq!(result["releasedContexts"], 1, "{result}");
    assert_eq!(result["rootStillLeased"], true, "{result}");

    // The unloading connection no longer serves the project...
    leaving.request(62, "workspace/symbol", json!({ "query": "leased" }));
    let (symbols, _) = leaving.response(62);
    assert!(
        names_from_symbols(&symbols.response_result.expect("symbols")).is_empty(),
        "an unloaded project must not answer from the shared context"
    );
    // ...while the peer still does.
    staying.request(63, "workspace/symbol", json!({ "query": "leased" }));
    let (symbols, _) = staying.response(63);
    assert!(
        names_from_symbols(&symbols.response_result.expect("symbols"))
            .iter()
            .any(|name| name == "leasedSymbol")
    );

    // The command is idempotent and `arkts.reloadProject` is the resume entry.
    leaving.request(
        64,
        "workspace/executeCommand",
        json!({ "command": "arkts.unloadProject", "arguments": [{ "uri": root_uri }] }),
    );
    let (response, _) = leaving.response(64);
    assert_eq!(
        response.response_result.expect("repeat report")["alreadyUnloaded"],
        true
    );
    leaving.request(
        65,
        "workspace/executeCommand",
        json!({ "command": "arkts.reloadProject", "arguments": [{ "uri": root_uri }] }),
    );
    let (response, _) = leaving.response(65);
    let result = response.response_result.expect("reload report");
    assert_eq!(result["resumed"], true, "{result}");
    leaving.request(66, "workspace/symbol", json!({ "query": "leased" }));
    let (symbols, _) = leaving.response(66);
    assert!(
        names_from_symbols(&symbols.response_result.expect("symbols"))
            .iter()
            .any(|name| name == "leasedSymbol"),
        "the resumed connection serves the project again"
    );

    leaving.finish(67);
    staying.finish(68);
    assert_eq!(host.finish().connections, 2);
}

#[test]
fn an_unknown_unload_hint_is_refused_with_an_actionable_reason() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let project = Project::new("hintSymbol");
    let mut client = Client::connect(&host.endpoint);
    client.initialize(project.root(), json!({}));
    let unknown = arkts_lsp::text::path_to_uri(
        &project
            .root()
            .parent()
            .expect("the fixture has a parent")
            .join("not-a-project"),
    );
    client.request(
        71,
        "workspace/executeCommand",
        json!({ "command": "arkts.unloadProject", "arguments": [{ "uri": unknown }] }),
    );
    let (response, _) = client.response(71);
    let error = response
        .response_result
        .expect_err("the unknown root is refused");
    assert!(error.message.contains("does not lease"), "{error:?}");
    client.request(
        72,
        "workspace/executeCommand",
        json!({ "command": "arkts.unknownCommand", "arguments": [] }),
    );
    let (response, _) = client.response(72);
    let error = response
        .response_result
        .expect_err("an unknown command is refused");
    assert!(error.message.contains("arkts.unknownCommand"), "{error:?}");
    client.finish(73);
    let _ = host.finish();
}

#[test]
fn the_connection_budget_refuses_only_the_initialize_that_exceeds_it() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start_with(
        &runtime,
        HostOptions {
            budget: hapx::lsp::host::HostBudget {
                max_connections: 1,
                ..Default::default()
            },
            ..options()
        },
    );
    let project = Project::new("budgetSymbol");
    let mut first = Client::connect(&host.endpoint);
    first.initialize(project.root(), json!({}));

    let mut second = Client::connect(&host.endpoint);
    second.send(&Message::Request(Request::new(
        RequestId::from(1),
        "initialize".to_owned(),
        json!({
            "capabilities": {},
            "workspaceFolders": [
                { "uri": arkts_lsp::text::path_to_uri(project.root()), "name": "fixture" }
            ],
        }),
    )));
    let message = second.recv();
    let Message::Response(response) = message else {
        panic!("expected an initialize error, got {message:?}");
    };
    let error = response.response_result.expect_err("the budget refusal");
    assert!(error.message.contains("connection-count"), "{error:?}");
    assert!(error.message.contains("max_connections"), "{error:?}");

    // The admitted connection is untouched.
    first.request(2, "workspace/symbol", json!({ "query": "budget" }));
    let (symbols, _) = first.response(2);
    assert!(
        names_from_symbols(&symbols.response_result.expect("symbols"))
            .iter()
            .any(|name| name == "budgetSymbol")
    );
    first.finish(3);
    let report = host.finish();
    assert_eq!(report.connections, 2);
}

#[test]
fn stopping_the_host_cancels_a_pending_request_and_releases_its_context() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let project = Project::new("drainedSymbol");
    let mut client = Client::connect(&host.endpoint);
    client.initialize(project.root(), json!({}));
    client.open(
        project.index(),
        1,
        "export function drainedSymbol(): number {\n  return 1;\n}\n",
    );
    // Queue a project-wide request and stop without waiting for its answer.
    // The shutdown must cancel or drain it; an abandoned worker's snapshot is
    // reported instead of being silently treated as released.
    client.request(81, "workspace/symbol", json!({ "query": "drained" }));
    let report = host.finish();
    assert_eq!(report.reason, ShutdownReason::Stopped);
    assert!(
        report.shutdown_complete,
        "the connection thread ended in budget"
    );
    assert_eq!(report.sessions_released, report.connections as usize);
    assert_eq!(report.contexts_released, 1);
    assert_eq!(report.watchers_stopped, 1);
    assert_eq!(
        report.inflight_snapshots, 0,
        "a drained request releases its snapshot lease"
    );
    assert_eq!(report.inflight_snapshot_bytes, 0);
}

#[test]
fn closing_a_connection_cancels_its_pending_request_and_releases_its_snapshot_lease() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let project = Project::new("cancelOnClose");
    let mut closing = Client::connect(&host.endpoint);
    let mut staying = Client::connect(&host.endpoint);
    closing.initialize(project.root(), json!({}));
    staying.initialize(project.root(), json!({}));
    closing.open(
        project.index(),
        1,
        "export function cancelOnClose(): number {\n  return 1;\n}\n",
    );
    // The request is queued and then the connection shuts down without
    // reading it: the session must cancel the job, drop the overlay and
    // release the in-flight snapshot lease.
    closing.request(91, "workspace/symbol", json!({ "query": "cancelOnClose" }));
    closing.finish(92);

    staying.request(93, "workspace/symbol", json!({ "query": "cancelOnClose" }));
    let (symbols, _) = staying.response(93);
    assert!(
        names_from_symbols(&symbols.response_result.expect("symbols"))
            .iter()
            .any(|name| name == "cancelOnClose"),
        "the peer still serves the shared context"
    );
    staying.finish(94);
    let report = host.finish();
    assert_eq!(report.connections, 2);
    assert_eq!(report.inflight_snapshots, 0);
    assert_eq!(report.inflight_snapshot_bytes, 0);
}

#[test]
fn unload_and_reload_accept_a_document_uri_as_the_owner_hint() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(&runtime);
    let project = Project::new("hintedSymbol");
    let mut client = Client::connect(&host.endpoint);
    client.initialize(project.root(), json!({}));
    let document_uri = arkts_lsp::text::path_to_uri(project.index());

    client.request(
        101,
        "workspace/executeCommand",
        json!({ "command": "arkts.unloadProject", "arguments": [{ "uri": document_uri }] }),
    );
    let (response, _) = client.response(101);
    let result = response.response_result.expect("unload report");
    assert_eq!(result["alreadyUnloaded"], false, "{result}");
    assert_eq!(result["releasedContexts"], 1, "{result}");
    assert_eq!(
        result["root"],
        project.root().display().to_string(),
        "the document hint resolves to its project root"
    );

    client.request(
        102,
        "workspace/executeCommand",
        json!({ "command": "arkts.reloadProject", "arguments": [{ "uri": document_uri }] }),
    );
    let (response, _) = client.response(102);
    let result = response.response_result.expect("reload report");
    assert_eq!(result["resumed"], true, "{result}");
    assert_eq!(result["root"], project.root().display().to_string());

    client.request(103, "workspace/symbol", json!({ "query": "hinted" }));
    let (symbols, _) = client.response(103);
    assert!(
        names_from_symbols(&symbols.response_result.expect("symbols"))
            .iter()
            .any(|name| name == "hintedSymbol")
    );
    client.finish(104);
    let _ = host.finish();
}
