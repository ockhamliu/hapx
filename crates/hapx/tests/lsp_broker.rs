// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for the in-memory multi-project LSP broker.
//!
//! [`LspServer`] is driven against one side of a [`lsp_server::Connection`]
//! memory pair while the test thread acts as the client; project discovery is
//! a hand-written [`FixtureResolver`] and backends are scripted
//! [`MockBackendSpawner`] sessions, so the suite is hermetic: no filesystem,
//! no child processes, no sleeps. Every client receive is bounded by
//! [`CLIENT_TIMEOUT`], so a missed script step or a routing leak surfaces as a
//! timeout panic instead of a hang.
//!
//! Mock scripts must match the broker's deterministic per-project message
//! order (`initialize` request → `initialized` notification → scenario steps →
//! `shutdown` → `exit`). A script mismatch panics inside the mock driver
//! thread, which does not fail the test by itself; the failure shows up as the
//! client-side receive timing out.

use std::collections::HashSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

use anyhow::Result;
use arkts_lsp::server::commands as lsp_commands;
use hapx::lsp::admission::{AdmissionReport, BrokerAdmission, BrokerBudgets, QueueBudget};
use hapx::lsp::backend::mock::{Gate, MockBackendSpawner, MockStep, RecordedPlan};
use hapx::lsp::server::LspServer;
use hapx::lsp::{
    Project, ProjectId, ProjectResolution, ProjectResolver, ResolvedProject, Toolchain,
};
use lsp_server::{Connection, Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};

/// How long the client waits for any broker message before failing the test.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(30);
/// Request id used by [`Harness::finish`] for the `shutdown` request.
const SHUTDOWN_ID: i32 = 99;

/// Synthetic project roots (the mock broker never touches the filesystem).
#[cfg(not(windows))]
const ROOT_A: &str = "/workspace/project-a";
#[cfg(not(windows))]
const ROOT_B: &str = "/workspace/project-b";
#[cfg(windows)]
const ROOT_A: &str = r"C:\workspace\project-a";
#[cfg(windows)]
const ROOT_B: &str = r"C:\workspace\project-b";
/// `url::Url::from_file_path` output for the fixture documents, byte-identical
/// to what the broker computes (see [`uri_for`]).
#[cfg(not(windows))]
const URI_ENTRY_A: &str = "file:///workspace/project-a/entry/main.ets";
#[cfg(not(windows))]
const URI_ENTRY_B: &str = "file:///workspace/project-b/entry/main.ets";
#[cfg(not(windows))]
const URI_FILE_A: &str = "file:///workspace/project-a/f.ets";
#[cfg(not(windows))]
const URI_FILE_B: &str = "file:///workspace/project-b/f.ets";
#[cfg(windows)]
const URI_ENTRY_A: &str = "file:///C:/workspace/project-a/entry/main.ets";
#[cfg(windows)]
const URI_ENTRY_B: &str = "file:///C:/workspace/project-b/entry/main.ets";
#[cfg(windows)]
const URI_FILE_A: &str = "file:///C:/workspace/project-a/f.ets";
#[cfg(windows)]
const URI_FILE_B: &str = "file:///C:/workspace/project-b/f.ets";
/// A document several module directories below project B's root.
#[cfg(not(windows))]
const URI_NESTED_B: &str = "file:///workspace/project-b/entry/src/main/ets/pages/Index.ets";
#[cfg(windows)]
const URI_NESTED_B: &str = "file:///C:/workspace/project-b/entry/src/main/ets/pages/Index.ets";

/// Resolver returning one `ResolvedProject` per configured root.
struct FixtureResolver(Vec<PathBuf>);

impl ProjectResolver for FixtureResolver {
    fn resolve(&self, _raw_initialize: &Value, _cwd: &Path) -> Result<ProjectResolution> {
        Ok(self
            .0
            .iter()
            .enumerate()
            .map(|(index, root)| fixture_project(root, index))
            .collect::<Vec<_>>()
            .into())
    }
}

/// Resolver that fails discovery, exercising the broker error reply path.
struct FailingResolver;

impl ProjectResolver for FailingResolver {
    fn resolve(&self, _raw_initialize: &Value, _cwd: &Path) -> Result<ProjectResolution> {
        anyhow::bail!("fixture resolver failure")
    }
}

fn fixture_project(root: &Path, index: usize) -> ResolvedProject {
    ResolvedProject {
        project: Project {
            root: root.to_path_buf(),
            modules: vec![],
            bundle_name: None,
        },
        root: root.to_path_buf(),
        toolchain: Toolchain {
            kind: "ide".to_owned(),
            main: "1.0".to_owned(),
            name: format!("mock-{index}"),
            root: root.to_path_buf(),
            sdk: "6.0".to_owned(),
            status: "ok".to_owned(),
        },
        server_entry: root.join("index.js"),
    }
}

/// The client half of the broker session plus the server thread handle.
struct Harness {
    client: Connection,
    thread: Option<JoinHandle<Result<()>>>,
    /// Plans the spawner received, in spawn order.
    plans: Arc<Mutex<Vec<RecordedPlan>>>,
    /// The debug-build trace of this session, kept alive for as long as the
    /// session runs so the writer thread is not shut down under it.
    #[cfg(debug_assertions)]
    trace: Option<Arc<hapx::lsp::trace::BrokerTrace>>,
}

impl Harness {
    fn new(resolver: impl ProjectResolver + 'static, scripts: Vec<Vec<MockStep>>) -> Self {
        Self::build(
            resolver,
            scripts,
            #[cfg(debug_assertions)]
            None,
        )
    }

    /// [`Harness::new`] with the debug-build protocol trace below `root`.
    #[cfg(debug_assertions)]
    fn traced(
        resolver: impl ProjectResolver + 'static,
        scripts: Vec<Vec<MockStep>>,
        root: &Path,
    ) -> Self {
        Self::build(
            resolver,
            scripts,
            Some(hapx::lsp::trace::BrokerTrace::start(root.to_path_buf())),
        )
    }

    fn build(
        resolver: impl ProjectResolver + 'static,
        scripts: Vec<Vec<MockStep>>,
        #[cfg(debug_assertions)] trace: Option<Arc<hapx::lsp::trace::BrokerTrace>>,
    ) -> Self {
        let (client, server_side) = Connection::memory();
        Self::assemble(
            client,
            server_side,
            resolver,
            scripts,
            #[cfg(debug_assertions)]
            trace,
            hapx::lsp::admission::BrokerAdmission::default(),
        )
    }

    /// Assemble a session around explicit connection halves and an explicit
    /// admission policy: what the bounding tests below need (a client channel
    /// that stalls, and budgets small enough to reach in milliseconds).
    fn assemble(
        client: Connection,
        server_side: Connection,
        resolver: impl ProjectResolver + 'static,
        scripts: Vec<Vec<MockStep>>,
        #[cfg(debug_assertions)] trace: Option<Arc<hapx::lsp::trace::BrokerTrace>>,
        admission: hapx::lsp::admission::BrokerAdmission,
    ) -> Self {
        let plans = Arc::new(Mutex::new(Vec::new()));
        let spawner = MockBackendSpawner {
            scripts,
            plans: Arc::clone(&plans),
        };
        let server =
            LspServer::new(server_side, resolver, spawner, false).with_admission(admission);
        #[cfg(debug_assertions)]
        let server = match &trace {
            Some(trace) => server.with_trace(Arc::clone(trace)),
            None => server,
        };
        let thread = std::thread::Builder::new()
            .name("lsp-broker-test-server".to_owned())
            .spawn(move || server.run())
            .expect("failed to spawn the broker thread");
        Self {
            client,
            thread: Some(thread),
            plans,
            #[cfg(debug_assertions)]
            trace,
        }
    }

    /// The plans the spawner received, in spawn order.
    fn plans(&self) -> Vec<RecordedPlan> {
        self.plans
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn two_projects(scripts: Vec<Vec<MockStep>>) -> Self {
        Self::new(
            FixtureResolver(vec![PathBuf::from(ROOT_A), PathBuf::from(ROOT_B)]),
            scripts,
        )
    }

    fn one_project(script: Vec<MockStep>) -> Self {
        Self::new(FixtureResolver(vec![PathBuf::from(ROOT_A)]), vec![script])
    }

    fn send(&self, message: Message) {
        self.client
            .sender
            .send(message)
            .expect("sending to the broker must succeed");
    }

    fn recv(&self) -> Message {
        self.client
            .receiver
            .recv_timeout(CLIENT_TIMEOUT)
            .unwrap_or_else(|_| {
                panic!(
                    "client timed out after {CLIENT_TIMEOUT:?}; \
                     a script step or routing expectation was likely missed"
                )
            })
    }

    /// Send `initialize`, wait for the merged response, then send `initialized`.
    fn start(&self) -> Response {
        let response = self.initialize(1);
        self.send(notification("initialized", json!({})));
        response
    }

    fn initialize(&self, id: i32) -> Response {
        self.send(initialize_request(id));
        match self.recv() {
            Message::Response(response) => {
                assert_eq!(
                    response.id,
                    RequestId::from(id),
                    "the initialize response must echo the client id"
                );
                response
            }
            other => panic!("expected the initialize response, got {other:?}"),
        }
    }

    /// `shutdown` → `null` response → `exit` notification → joined thread.
    fn finish(&mut self) {
        self.send(request(SHUTDOWN_ID, "shutdown", json!({})));
        let shutdown = expect_response(self, SHUTDOWN_ID);
        assert!(
            shutdown.response_result.is_ok(),
            "shutdown must succeed: {:?}",
            shutdown.response_result
        );
        self.send(notification("exit", json!({})));
        self.join().expect("the broker must exit cleanly");
    }

    fn join(&mut self) -> Result<()> {
        self.thread
            .take()
            .expect("the broker thread was already joined")
            .join()
            .expect("the broker thread must not panic")
    }
}

/// A client whose broker-to-client channel holds only one message.
///
/// The in-memory equivalent of a client that stopped reading its stdout pipe:
/// `lsp_server`'s real stdio transport is a rendezvous channel, so the broker
/// blocks in `send_to_client` until the client reads. Only the bounding test
/// below needs that; every other test keeps the unbounded memory pair.
fn slow_client_pair() -> (Connection, Connection) {
    let (broker_to_client, client_receiver) = crossbeam_channel::bounded(1);
    let (client_sender, client_to_broker) = crossbeam_channel::unbounded();
    (
        Connection {
            sender: client_sender,
            receiver: client_receiver,
        },
        Connection {
            sender: broker_to_client,
            receiver: client_to_broker,
        },
    )
}

/// Convert an absolute filesystem path into its `file:` URI.
fn uri_for(path: impl AsRef<Path>) -> String {
    url::Url::from_file_path(path.as_ref())
        .expect("fixture paths are absolute")
        .to_string()
}

#[cfg(unix)]
fn outside_main() -> PathBuf {
    PathBuf::from("/elsewhere/main.ets")
}

#[cfg(windows)]
fn outside_main() -> PathBuf {
    PathBuf::from(r"C:\elsewhere\main.ets")
}

fn request(id: i32, method: &str, params: Value) -> Message {
    Message::Request(Request::new(RequestId::from(id), method.to_owned(), params))
}

fn notification(method: &str, params: Value) -> Message {
    Message::Notification(Notification::new(method.to_owned(), params))
}

fn initialize_request(id: i32) -> Message {
    request(
        id,
        "initialize",
        json!({
            "processId": null,
            "rootUri": null,
            "capabilities": {},
        }),
    )
}

fn document_request(id: i32, method: &str, uri: &str) -> Message {
    request(id, method, json!({ "textDocument": { "uri": uri } }))
}

fn recv_response(h: &Harness) -> Response {
    match h.recv() {
        Message::Response(response) => response,
        other => panic!("expected a response, got {other:?}"),
    }
}

fn collect_responses(h: &Harness, count: usize) -> Vec<Response> {
    (0..count).map(|_| recv_response(h)).collect()
}

fn expect_response(h: &Harness, id: i32) -> Response {
    let response = recv_response(h);
    assert_eq!(
        response.id,
        RequestId::from(id),
        "the response must carry the client id {id}"
    );
    response
}

fn expect_error(h: &Harness, id: i32, code: i32, needle: &str) -> lsp_server::ResponseError {
    let response = expect_response(h, id);
    let error = response
        .response_result
        .expect_err("expected an error response");
    assert_eq!(
        error.code, code,
        "expected error code {code} for `{needle}`"
    );
    assert!(
        error.message.contains(needle),
        "expected `{needle}` in `{}`",
        error.message
    );
    error
}

fn ok_value(response: Response) -> Value {
    response
        .response_result
        .expect("expected a successful response")
}

/// The rewritten backend `initialize` must carry exactly one workspace folder
/// whose URI decodes back to the single project root it was given.
fn assert_single_workspace_folder(params: &Value) {
    let folders = params["workspaceFolders"]
        .as_array()
        .expect("workspaceFolders must be an array");
    assert_eq!(
        folders.len(),
        1,
        "each backend initialize must carry exactly one workspace folder"
    );
    let uri = folders[0]["uri"].as_str().expect("workspace folder uri");
    let root = params["initializationOptions"]["hapx"]["project"]["root"]
        .as_str()
        .expect("project root in initializationOptions");
    assert_eq!(uri, uri_for(Path::new(root)));
    assert_eq!(params["rootUri"].as_str(), Some(uri));
    assert_eq!(params["rootPath"].as_str(), Some(root));
    let name = Path::new(root)
        .file_name()
        .and_then(|name| name.to_str())
        .expect("project root file name");
    assert_eq!(folders[0]["name"].as_str(), Some(name));
}

fn assert_document_uri_a(params: &Value) {
    assert_eq!(params["textDocument"]["uri"].as_str(), Some(URI_ENTRY_A));
}

fn assert_document_uri_b(params: &Value) {
    assert_eq!(params["textDocument"]["uri"].as_str(), Some(URI_ENTRY_B));
}

/// A minimal `TypeHierarchyItem` the broker can route back to its backend.
fn type_hierarchy_item(name: &str, uri: &str) -> Value {
    json!({
        "name": name,
        "kind": 5,
        "uri": uri,
        "range": {
            "start": { "line": 0, "character": 0 },
            "end": { "line": 1, "character": 0 },
        },
        "selectionRange": {
            "start": { "line": 0, "character": 6 },
            "end": { "line": 0, "character": 10 },
        },
    })
}

fn assert_type_hierarchy_item_uri_b(params: &Value) {
    assert_eq!(params["item"]["uri"].as_str(), Some(URI_ENTRY_B));
}

/// `inlayHint/resolve` carries its document in the hint's versioned `data`.
fn assert_inlay_hint_data_uri_b(params: &Value) {
    assert_eq!(params["data"]["uri"].as_str(), Some(URI_ENTRY_B));
}

/// A `$/cancelRequest` forwarded to a backend must carry the remapped id.
fn assert_cancel_id_remapped(params: &Value) {
    let id = params["id"]
        .as_str()
        .expect("the cancel id must be a string");
    assert!(
        id.starts_with("hapx/req/"),
        "the broker must remap cancel ids, got `{id}`"
    );
}

/// Per-backend `initialize` result payload.
fn backend_capabilities(hover: bool, definition: bool) -> Value {
    json!({
        "capabilities": {
            "hoverProvider": hover,
            "definitionProvider": definition,
        }
    })
}

fn backend_commands(commands: &[&str]) -> Value {
    json!({
        "capabilities": {
            "executeCommandProvider": { "commands": commands }
        }
    })
}

fn assert_shared_command_for_b(params: &Value) {
    assert_eq!(params["command"], json!("shared.command"));
    assert_eq!(params["arguments"][0], json!(URI_FILE_B));
}

/// Full script for a backend serving `scenario` between `initialized` and the
/// graceful `shutdown`/`exit` sequence.
fn session_script(scenario: Vec<MockStep>, capabilities: Value) -> Vec<MockStep> {
    let mut steps = vec![
        MockStep::ExpectRequest {
            method: "initialize",
            assert_params: Some(assert_single_workspace_folder),
            respond: Some(capabilities),
        },
        MockStep::ExpectNotification {
            method: "initialized",
            assert_params: None,
        },
    ];
    steps.extend(scenario);
    steps.extend([
        MockStep::ExpectRequest {
            method: "shutdown",
            assert_params: None,
            respond: Some(Value::Null),
        },
        MockStep::ExpectNotification {
            method: "exit",
            assert_params: None,
        },
        MockStep::Exit(0),
    ]);
    steps
}

/// Script for a backend that crashes right after `initialized`.
fn crash_script(code: i32) -> Vec<MockStep> {
    vec![
        MockStep::ExpectRequest {
            method: "initialize",
            assert_params: Some(assert_single_workspace_folder),
            respond: Some(backend_capabilities(false, false)),
        },
        MockStep::ExpectNotification {
            method: "initialized",
            assert_params: None,
        },
        MockStep::Exit(code),
    ]
}

/// A backend-originated request followed by an immediate exit.
fn backend_request_script() -> Vec<MockStep> {
    vec![
        MockStep::ExpectRequest {
            method: "initialize",
            assert_params: Some(assert_single_workspace_folder),
            respond: Some(backend_capabilities(false, false)),
        },
        MockStep::ExpectNotification {
            method: "initialized",
            assert_params: None,
        },
        MockStep::SendRequest(Request::new(
            RequestId::from(1),
            "workspace/configuration".to_owned(),
            json!({ "items": [] }),
        )),
        // The backend exits instead of waiting for `shutdown`: the client's
        // reply to the request would otherwise be read by the next mock step.
        MockStep::Exit(0),
    ]
}

fn hover_result(text: &str) -> Value {
    json!({
        "contents": [{ "kind": "plaintext", "value": text }],
        "range": {
            "start": { "line": 0, "character": 0 },
            "end": { "line": 0, "character": 1 },
        },
    })
}

fn symbol(name: &str, uri: &str, line: u64) -> Value {
    json!({
        "name": name,
        "kind": 12,
        "location": {
            "uri": uri,
            "range": {
                "start": { "line": line, "character": 0 },
                "end": { "line": line + 1, "character": 0 },
            },
        },
    })
}

fn edit(start_line: u64, end_line: u64, new_text: &str) -> Value {
    json!({
        "range": {
            "start": { "line": start_line, "character": 0 },
            "end": { "line": end_line, "character": 0 },
        },
        "newText": new_text,
    })
}

fn apply_edit_response(uri: &str, edits: Value) -> Value {
    json!({
        "applied": true,
        "edit": { "changes": { (uri): edits } },
    })
}

#[test]
fn initialize_and_initialized_round_trip() {
    let mut h = Harness::two_projects(vec![
        session_script(vec![], backend_capabilities(true, false)),
        session_script(vec![], backend_capabilities(true, true)),
    ]);
    let result = ok_value(h.start());

    // Capabilities merge conservatively and the broker advertises itself.
    assert_eq!(result["serverInfo"]["name"], json!("hapx"));
    assert_eq!(result["capabilities"]["hoverProvider"], json!(true));
    assert_eq!(result["capabilities"]["definitionProvider"], json!(false));
    assert_eq!(
        result["capabilities"]["workspace"]["workspaceFolders"]["supported"],
        json!(true)
    );

    // The production spawner must receive the official server's argv, not just
    // the helper's unit-tested output.
    let plans = h.plans();
    assert_eq!(plans.len(), 2, "one backend per project");
    for (plan, root) in plans.iter().zip([ROOT_A, ROOT_B]) {
        assert_eq!(plan.root, PathBuf::from(root));
        assert_eq!(
            plan.args,
            vec![
                OsString::from("--stdio"),
                OsString::from(format!("--projectPath={root}")),
                OsString::from(format!(
                    "--sdkPath={}",
                    Path::new(root).join("sdk").display()
                )),
            ]
        );
    }
    h.finish();
}

#[test]
fn dynamic_workspace_folder_change_asks_for_restart_and_keeps_the_set() {
    let expected = symbol("still-a", URI_ENTRY_A, 1);
    let mut h = Harness::one_project(session_script(
        vec![MockStep::ExpectRequest {
            method: "workspace/symbol",
            assert_params: None,
            respond: Some(json!([expected.clone()])),
        }],
        backend_capabilities(true, false),
    ));
    h.start();

    h.send(notification(
        "workspace/didChangeWorkspaceFolders",
        json!({
            "event": {
                "added": [{ "uri": uri_for(ROOT_B), "name": "project-b" }],
                "removed": [],
            }
        }),
    ));
    match h.recv() {
        Message::Notification(notification) => {
            assert_eq!(notification.method, "window/logMessage");
            assert_eq!(notification.params["type"], json!(2));
            let message = notification.params["message"]
                .as_str()
                .expect("log message text");
            assert!(message.contains("restart `hapx serve lsp`"), "{message}");
        }
        other => panic!("expected a restart log message, got {other:?}"),
    }
    // The advertisement said `changeNotifications: false`; a client that sends
    // the notification anyway must not silently gain a second backend.
    assert_eq!(
        h.plans().len(),
        1,
        "no backend is started for the added root"
    );
    h.send(request(15, "workspace/symbol", json!({})));
    assert_eq!(
        ok_value(expect_response(&h, 15)),
        json!([expected]),
        "the original project still owns workspace queries"
    );
    assert_eq!(h.plans().len(), 1, "the added root never gains a backend");
    h.finish();
}

#[test]
fn execute_command_uses_uri_to_disambiguate_registered_owners() {
    let mut h = Harness::two_projects(vec![
        session_script(vec![], backend_commands(&["shared.command"])),
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/executeCommand",
                assert_params: Some(assert_shared_command_for_b),
                respond: Some(json!({ "project": "b" })),
            }],
            backend_commands(&["shared.command"]),
        ),
    ]);
    h.start();

    h.send(request(
        2,
        "workspace/executeCommand",
        json!({ "command": "shared.command", "arguments": [URI_FILE_B] }),
    ));
    assert_eq!(ok_value(expect_response(&h, 2)), json!({ "project": "b" }));

    h.finish();
}

#[test]
fn execute_command_rejects_ambiguous_owners_without_a_uri() {
    let mut h = Harness::two_projects(vec![
        session_script(vec![], backend_commands(&["shared.command"])),
        session_script(vec![], backend_commands(&["shared.command"])),
    ]);
    h.start();

    h.send(request(
        2,
        "workspace/executeCommand",
        json!({ "command": "shared.command", "arguments": [] }),
    ));
    expect_error(
        &h,
        2,
        lsp_server::ErrorCode::InvalidParams as i32,
        "registered by multiple projects",
    );

    h.finish();
}

/// The broker routes the reload command through the owning `arguments[0].uri`;
/// the backend receives the command unchanged and answers once.
#[test]
fn execute_command_reload_routes_to_the_owner_named_by_uri() {
    fn assert_reload_command_for_b(params: &Value) {
        assert_eq!(params["command"], json!(lsp_commands::RELOAD_PROJECT));
        assert_eq!(params["arguments"][0]["uri"], json!(URI_FILE_B));
    }

    let mut h = Harness::two_projects(vec![
        session_script(vec![], backend_commands(&[lsp_commands::RELOAD_PROJECT])),
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/executeCommand",
                assert_params: Some(assert_reload_command_for_b),
                respond: Some(json!({ "project": "b" })),
            }],
            backend_commands(&[lsp_commands::RELOAD_PROJECT]),
        ),
    ]);
    h.start();

    h.send(request(
        2,
        "workspace/executeCommand",
        json!({
            "command": lsp_commands::RELOAD_PROJECT,
            "arguments": [{ "uri": URI_FILE_B }],
        }),
    ));
    assert_eq!(ok_value(expect_response(&h, 2)), json!({ "project": "b" }));

    h.finish();
}

/// Two projects register the reload command and the call carries no URI: the
/// reload branch must refuse rather than fall through to the generic owner
/// heuristic or broadcast. Neither backend's script contains
/// `workspace/executeCommand`, so any forward would break its shutdown step and
/// fail the clean finish below.
#[test]
fn execute_command_reload_rejects_multiple_owners_without_a_uri() {
    let mut h = Harness::two_projects(vec![
        session_script(vec![], backend_commands(&[lsp_commands::RELOAD_PROJECT])),
        session_script(vec![], backend_commands(&[lsp_commands::RELOAD_PROJECT])),
    ]);
    h.start();

    h.send(request(
        2,
        "workspace/executeCommand",
        json!({ "command": lsp_commands::RELOAD_PROJECT, "arguments": [] }),
    ));
    expect_error(
        &h,
        2,
        lsp_server::ErrorCode::InvalidParams as i32,
        "requires `arguments[0].uri`",
    );

    h.finish();
}

/// A URI in a nested module still resolves to its project root by the longest
/// prefix, and only that backend receives the command.
#[test]
fn execute_command_reload_routes_a_uri_in_a_nested_module() {
    fn assert_nested_uri(params: &Value) {
        assert_eq!(params["command"], json!(lsp_commands::RELOAD_PROJECT));
        assert_eq!(params["arguments"][0]["uri"], json!(URI_NESTED_B));
    }

    let mut h = Harness::two_projects(vec![
        session_script(vec![], backend_commands(&[lsp_commands::RELOAD_PROJECT])),
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/executeCommand",
                assert_params: Some(assert_nested_uri),
                respond: Some(json!({ "project": "b-nested" })),
            }],
            backend_commands(&[lsp_commands::RELOAD_PROJECT]),
        ),
    ]);
    h.start();

    h.send(request(
        2,
        "workspace/executeCommand",
        json!({
            "command": lsp_commands::RELOAD_PROJECT,
            "arguments": [{ "uri": URI_NESTED_B }],
        }),
    ));
    assert_eq!(
        ok_value(expect_response(&h, 2)),
        json!({ "project": "b-nested" })
    );

    h.finish();
}

/// A sole owner needs no URI hint: the minimal argument list routes to it.
#[test]
fn execute_command_reload_routes_the_sole_owner_without_arguments() {
    fn assert_reload_command(params: &Value) {
        assert_eq!(params["command"], json!(lsp_commands::RELOAD_PROJECT));
        assert_eq!(params["arguments"], json!([]));
    }

    let mut h = Harness::one_project(session_script(
        vec![MockStep::ExpectRequest {
            method: "workspace/executeCommand",
            assert_params: Some(assert_reload_command),
            respond: Some(json!({ "project": "a" })),
        }],
        backend_commands(&[lsp_commands::RELOAD_PROJECT]),
    ));
    h.start();

    h.send(request(
        2,
        "workspace/executeCommand",
        json!({ "command": lsp_commands::RELOAD_PROJECT, "arguments": [] }),
    ));
    assert_eq!(ok_value(expect_response(&h, 2)), json!({ "project": "a" }));

    h.finish();
}

#[test]
fn execute_command_reload_rejects_a_uri_outside_every_project() {
    let mut h = Harness::two_projects(vec![
        session_script(vec![], backend_commands(&[lsp_commands::RELOAD_PROJECT])),
        session_script(vec![], backend_commands(&[lsp_commands::RELOAD_PROJECT])),
    ]);
    h.start();

    h.send(request(
        2,
        "workspace/executeCommand",
        json!({
            "command": lsp_commands::RELOAD_PROJECT,
            "arguments": [{ "uri": "file:///workspace/elsewhere/main.ets" }],
        }),
    ));
    expect_error(
        &h,
        2,
        lsp_server::ErrorCode::InvalidParams as i32,
        "does not belong to any project",
    );

    h.finish();
}

#[test]
fn execute_command_reload_rejects_malformed_arguments() {
    let mut h = Harness::two_projects(vec![
        session_script(vec![], backend_commands(&[lsp_commands::RELOAD_PROJECT])),
        session_script(vec![], backend_commands(&[lsp_commands::RELOAD_PROJECT])),
    ]);
    h.start();

    for (id, arguments, message) in [
        (2, json!([{ "uri": 7 }]), "arkts.reloadProject"),
        (3, json!("not-an-array"), "invalid"),
        (4, json!([{ "uri": "" }]), "arkts.reloadProject"),
    ] {
        h.send(request(
            id,
            "workspace/executeCommand",
            json!({ "command": lsp_commands::RELOAD_PROJECT, "arguments": arguments }),
        ));
        expect_error(&h, id, lsp_server::ErrorCode::InvalidParams as i32, message);
    }

    h.finish();
}

#[test]
fn execute_command_rejects_an_unknown_command() {
    let mut h = Harness::one_project(session_script(vec![], backend_commands(&["known.command"])));
    h.start();

    h.send(request(
        2,
        "workspace/executeCommand",
        json!({ "command": "unknown.command", "arguments": [] }),
    ));
    expect_error(
        &h,
        2,
        lsp_server::ErrorCode::InvalidParams as i32,
        "no running backend registered command",
    );

    h.finish();
}

fn assert_trace_messages(params: &Value) {
    assert_eq!(params["value"], "messages");
}

fn assert_trace_verbose(params: &Value) {
    assert_eq!(params["value"], "verbose");
}

/// `$/setTrace` is one client-level notification for the whole broker session,
/// but each backend is its own LSP session and must receive its own copy. Two
/// projects script both values in order, so a broker that merged or skipped one
/// backend's update fails the mock script instead of passing silently.
#[test]
fn set_trace_reaches_every_backend_session_in_order() {
    let script = |assert_params: fn(&Value)| -> MockStep {
        MockStep::ExpectNotification {
            method: "$/setTrace",
            assert_params: Some(assert_params),
        }
    };
    let messages = session_script(
        vec![script(assert_trace_messages), script(assert_trace_verbose)],
        backend_capabilities(false, false),
    );
    let mut h = Harness::two_projects(vec![messages.clone(), messages]);
    h.start();

    h.send(notification("$/setTrace", json!({ "value": "messages" })));
    h.send(notification("$/setTrace", json!({ "value": "verbose" })));

    h.finish();
}

/// A level received after the `initialize` response but before `initialized`
/// is stored, not sent into an unfinished backend session, and is replayed to
/// every backend once its handshake completes.
#[test]
fn set_trace_before_initialized_is_replayed_after_the_backend_handshake() {
    let script = session_script(
        vec![MockStep::ExpectNotification {
            method: "$/setTrace",
            assert_params: Some(assert_trace_verbose),
        }],
        backend_capabilities(false, false),
    );
    let mut h = Harness::two_projects(vec![script.clone(), script]);

    h.initialize(1);
    h.send(notification("$/setTrace", json!({ "value": "verbose" })));
    h.send(notification("initialized", json!({})));

    h.finish();
}

/// An invalid value is rejected once, with the same bounded warning the native
/// server sends, and is not forwarded to any backend session.
#[test]
fn an_invalid_set_trace_is_not_forwarded() {
    let mut h = Harness::two_projects(vec![
        session_script(vec![], backend_capabilities(false, false)),
        session_script(vec![], backend_capabilities(false, false)),
    ]);
    h.start();
    h.send(notification("$/setTrace", json!({ "value": "all" })));

    match h.recv() {
        Message::Notification(notification) => {
            assert_eq!(notification.method, "window/logMessage");
            let params: lsp_types::LogMessageParams =
                serde_json::from_value(notification.params).expect("logMessage params");
            assert_eq!(params.typ, lsp_types::MessageType::WARNING);
            assert!(
                params.message.contains("ignored $/setTrace"),
                "{}",
                params.message
            );
            assert!(params.message.contains("unchanged"), "{}", params.message);
        }
        other => panic!("expected one bounded warning, got {other:?}"),
    }

    h.finish();
}

#[test]
fn document_routing_isolation() {
    let mut h = Harness::two_projects(vec![
        session_script(
            vec![MockStep::ExpectRequest {
                method: "textDocument/hover",
                assert_params: Some(assert_document_uri_a),
                respond: Some(hover_result("hover from project A")),
            }],
            backend_capabilities(true, false),
        ),
        session_script(
            vec![MockStep::ExpectRequest {
                method: "textDocument/definition",
                assert_params: Some(assert_document_uri_b),
                respond: Some(json!([{
                    "uri": URI_ENTRY_B,
                    "range": {
                        "start": { "line": 3, "character": 0 },
                        "end": { "line": 3, "character": 8 },
                    },
                }])),
            }],
            backend_capabilities(false, true),
        ),
    ]);
    h.start();
    h.send(document_request(7, "textDocument/hover", URI_ENTRY_A));
    h.send(document_request(8, "textDocument/definition", URI_ENTRY_B));

    // The backends answer on independent threads; match by the client ids the
    // broker must restore on the relayed responses.
    let mut hover = None;
    let mut definition = None;
    for response in collect_responses(&h, 2) {
        let Response {
            id,
            response_result,
        } = response;
        let value = response_result.expect("expected a successful response");
        if id == RequestId::from(7) {
            hover = Some(value);
        } else if id == RequestId::from(8) {
            definition = Some(value);
        } else {
            panic!("unexpected response id {id:?}");
        }
    }
    assert_eq!(
        hover.expect("hover response"),
        hover_result("hover from project A")
    );
    assert_eq!(
        definition.expect("definition response"),
        json!([{
            "uri": URI_ENTRY_B,
            "range": {
                "start": { "line": 3, "character": 0 },
                "end": { "line": 3, "character": 8 },
            },
        }])
    );
    h.finish();
}

#[test]
fn type_hierarchy_requests_route_by_document_and_item_uri() {
    let mut h = Harness::two_projects(vec![
        session_script(
            vec![MockStep::ExpectRequest {
                method: "textDocument/prepareTypeHierarchy",
                assert_params: Some(assert_document_uri_a),
                respond: Some(json!([type_hierarchy_item("A", URI_ENTRY_A)])),
            }],
            backend_capabilities(true, false),
        ),
        session_script(
            vec![MockStep::ExpectRequest {
                method: "typeHierarchy/supertypes",
                assert_params: Some(assert_type_hierarchy_item_uri_b),
                respond: Some(json!([])),
            }],
            backend_capabilities(false, true),
        ),
    ]);
    h.start();
    // The prepare request routes by `textDocument.uri`; the edge request
    // carries no document of its own and must route by `item.uri`, which is
    // project B here. A wrong pointer would leave both mock scripts unmatched.
    h.send(request(
        7,
        "textDocument/prepareTypeHierarchy",
        json!({
            "textDocument": { "uri": URI_ENTRY_A },
            "position": { "line": 0, "character": 0 },
        }),
    ));
    h.send(request(
        8,
        "typeHierarchy/supertypes",
        json!({ "item": type_hierarchy_item("B", URI_ENTRY_B) }),
    ));
    let responses = collect_responses(&h, 2);
    for response in &responses {
        assert!(
            response.response_result.is_ok(),
            "both routed requests must succeed: {:?}",
            response.response_result
        );
    }
    let mut ids: Vec<String> = responses
        .iter()
        .map(|response| response.id.to_string())
        .collect();
    ids.sort();
    assert_eq!(ids, ["7", "8"]);
    h.finish();
}

/// A hint as the client receives it, carrying the envelope the broker routes
/// the resolve by.
fn inlay_hint_with_data(uri: &str) -> Value {
    json!({
        "position": { "line": 2, "character": 8 },
        "label": "value:",
        "kind": 2,
        "data": { "v": 1, "uri": uri, "revision": 1, "kind": "parameter" },
    })
}

fn inlay_hint_params(uri: &str) -> Value {
    json!({
        "textDocument": { "uri": uri },
        "range": {
            "start": { "line": 0, "character": 0 },
            "end": { "line": 9, "character": 0 },
        },
    })
}

#[test]
fn inlay_hint_requests_route_by_document_and_data_uri() {
    let mut h = Harness::two_projects(vec![
        session_script(
            vec![MockStep::ExpectRequest {
                method: "textDocument/inlayHint",
                assert_params: Some(assert_document_uri_a),
                respond: Some(json!([inlay_hint_with_data(URI_ENTRY_A)])),
            }],
            backend_capabilities(false, false),
        ),
        session_script(
            vec![MockStep::ExpectRequest {
                method: "inlayHint/resolve",
                assert_params: Some(assert_inlay_hint_data_uri_b),
                respond: Some(inlay_hint_with_data(URI_ENTRY_B)),
            }],
            backend_capabilities(false, false),
        ),
    ]);
    h.start();
    // The initial request routes by its `textDocument.uri`; the resolve has no
    // document of its own and must route by `data.uri`, which is project B.
    // A wrong pointer would leave both mock scripts unmatched.
    h.send(request(
        7,
        "textDocument/inlayHint",
        inlay_hint_params(URI_ENTRY_A),
    ));
    h.send(request(
        8,
        "inlayHint/resolve",
        inlay_hint_with_data(URI_ENTRY_B),
    ));
    for response in collect_responses(&h, 2) {
        assert!(
            response.response_result.is_ok(),
            "both routed requests must succeed: {:?}",
            response.response_result
        );
    }
    h.finish();
}

#[test]
fn inlay_hint_resolve_without_an_owned_data_uri_is_invalid() {
    let mut h = Harness::two_projects(vec![
        session_script(vec![], backend_capabilities(false, false)),
        session_script(vec![], backend_capabilities(false, false)),
    ]);
    h.start();

    // No envelope: the broker cannot know a project and says so deterministically.
    h.send(request(
        3,
        "inlayHint/resolve",
        json!({ "position": { "line": 0, "character": 0 }, "label": "value:" }),
    ));
    let expected = format!("URI does not belong to a known project root ({ROOT_A}, {ROOT_B})");
    let error = expect_error(&h, 3, -32602, &expected);
    assert_eq!(error.message, expected);

    // A URI no project owns is the same deterministic refusal.
    let outside = uri_for(outside_main());
    h.send(request(
        4,
        "inlayHint/resolve",
        inlay_hint_with_data(&outside),
    ));
    let error = expect_error(&h, 4, -32602, &expected);
    assert_eq!(error.message, expected);

    h.finish();
}

#[test]
fn type_hierarchy_is_advertised_only_when_every_backend_declares_it() {
    let mut h = Harness::two_projects(vec![
        session_script(
            Vec::new(),
            json!({ "capabilities": { "typeHierarchyProvider": true } }),
        ),
        // Silence is a refusal: this backend has no handler, so advertising the
        // capability would route a request it answers with MethodNotFound.
        session_script(Vec::new(), json!({ "capabilities": {} })),
    ]);
    let merged = ok_value(h.start());
    assert_eq!(
        merged["capabilities"]["typeHierarchyProvider"],
        json!(false),
        "one silent backend must veto the advertisement"
    );
    h.finish();
}

#[test]
fn diagnostics_forwarded_unchanged() {
    let diagnostics = json!({
        "uri": URI_ENTRY_A,
        "diagnostics": [{
            "range": {
                "start": { "line": 1, "character": 2 },
                "end": { "line": 3, "character": 4 },
            },
            "severity": 1,
            "message": "unused variable",
        }],
    });
    let mut h = Harness::two_projects(vec![
        session_script(
            vec![
                MockStep::ExpectNotification {
                    method: "textDocument/didOpen",
                    assert_params: Some(assert_document_uri_a),
                },
                MockStep::SendNotification(Notification::new(
                    "textDocument/publishDiagnostics".to_owned(),
                    diagnostics.clone(),
                )),
            ],
            backend_capabilities(false, false),
        ),
        session_script(vec![], backend_capabilities(false, false)),
    ]);
    h.start();
    h.send(notification(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": URI_ENTRY_A,
                "languageId": "ets",
                "version": 1,
                "text": "// fixture",
            },
        }),
    ));
    match h.recv() {
        Message::Notification(n) => {
            assert_eq!(n.method, "textDocument/publishDiagnostics");
            assert_eq!(
                n.params, diagnostics,
                "diagnostics must be forwarded unchanged"
            );
        }
        other => panic!("expected the forwarded diagnostics notification, got {other:?}"),
    }
    h.finish();
}

/// One `$/progress` work-done notification for `token`.
fn progress(token: &str, kind: &str) -> Notification {
    Notification::new(
        "$/progress".to_owned(),
        json!({ "token": token, "value": { "kind": kind, "title": "fixture" } }),
    )
}

/// The backend must see its *own* token, not the broker's namespaced one.
fn assert_cancel_carries_the_original_token(params: &Value) {
    assert_eq!(
        params["token"],
        json!("client-token"),
        "the backend sees the token it issued"
    );
}

/// A work-done stream keeps one client-visible token from `begin` through
/// `end`, a stream started after the end gets a fresh identity, and a client
/// `window/workDoneProgress/cancel` for that identity reaches the owning
/// backend with the backend's own token.
#[test]
fn progress_tokens_keep_one_identity_and_cancel_reaches_its_backend() {
    let mut h = Harness::one_project(session_script(
        vec![
            MockStep::SendNotification(progress("client-token", "begin")),
            MockStep::SendNotification(progress("client-token", "report")),
            MockStep::SendNotification(progress("client-token", "end")),
            // The same backend token reused by a later, independent stream.
            MockStep::SendNotification(progress("client-token", "begin")),
            MockStep::ExpectNotification {
                method: "window/workDoneProgress/cancel",
                assert_params: Some(assert_cancel_carries_the_original_token),
            },
        ],
        backend_capabilities(false, false),
    ));
    h.start();

    let mut tokens = Vec::new();
    for _ in 0..4 {
        match h.recv() {
            Message::Notification(notification) => {
                assert_eq!(notification.method, "$/progress");
                tokens.push(notification.params["token"].clone());
            }
            other => panic!("expected a progress notification, got {other:?}"),
        }
    }
    assert_eq!(tokens[0], tokens[1], "begin and report share one identity");
    assert_eq!(
        tokens[0], tokens[2],
        "end keeps the identity the client saw"
    );
    assert!(
        tokens[0]
            .as_str()
            .is_some_and(|token| token.starts_with("hapx/progress/")),
        "the client-visible token is namespaced: {}",
        tokens[0]
    );
    assert_ne!(
        tokens[3], tokens[0],
        "a stream started after the previous end is a new identity"
    );

    // Cancelling the live stream routes to the backend that owns the token.
    h.send(notification(
        "window/workDoneProgress/cancel",
        json!({ "token": tokens[3] }),
    ));
    h.finish();
}

/// A request that declares a `partialResultToken` sees one stable identity for
/// its partial results, still completes normally, and a late `$/progress` after
/// that completion does not disturb the session.
#[test]
fn partial_result_tokens_stay_stable_and_a_late_report_is_harmless() {
    let mut h = Harness::one_project(session_script(
        vec![
            MockStep::SendNotification(progress("client-partial", "begin")),
            MockStep::SendNotification(progress("client-partial", "report")),
            MockStep::ExpectRequest {
                method: "textDocument/hover",
                assert_params: None,
                respond: Some(hover_result("first")),
            },
            // The stream ends only after the request that owned it finished.
            MockStep::SendNotification(progress("client-partial", "end")),
            MockStep::ExpectRequest {
                method: "textDocument/hover",
                assert_params: None,
                respond: Some(hover_result("second")),
            },
        ],
        backend_capabilities(true, false),
    ));
    h.start();

    h.send(request(
        7,
        "textDocument/hover",
        json!({ "textDocument": { "uri": URI_ENTRY_A }, "partialResultToken": "client-partial" }),
    ));
    let mut partial_tokens = Vec::new();
    for _ in 0..2 {
        match h.recv() {
            Message::Notification(notification) => {
                assert_eq!(notification.method, "$/progress");
                partial_tokens.push(notification.params["token"].clone());
            }
            other => panic!("expected a partial-result progress notification, got {other:?}"),
        }
    }
    assert_eq!(
        partial_tokens[0], partial_tokens[1],
        "partial results keep one identity"
    );
    let response = expect_response(&h, 7);
    assert_eq!(ok_value(response)["contents"][0]["value"], json!("first"));

    // The late `end` after completion is delivered and the session survives it.
    h.send(request(
        8,
        "textDocument/hover",
        json!({ "textDocument": { "uri": URI_ENTRY_A } }),
    ));
    match h.recv() {
        Message::Notification(notification) => assert_eq!(notification.method, "$/progress"),
        other => panic!("expected the late progress notification, got {other:?}"),
    }
    let response = expect_response(&h, 8);
    assert_eq!(
        ok_value(response)["contents"][0]["value"],
        json!("second"),
        "a late report after a completed request must not corrupt the session"
    );
    h.finish();
}

#[test]
fn vendor_notifications_become_standard_logs_or_are_dropped() {
    let mut h = Harness::one_project(session_script(
        vec![
            MockStep::SendNotification(Notification::new(
                "aceProject/onModuleInitFinish".to_owned(),
                json!({ "result": { "isSuccess": true } }),
            )),
            MockStep::SendNotification(Notification::new(
                "aceProject/parameterNameInlayHints".to_owned(),
                json!({ "uri": URI_ENTRY_A }),
            )),
            MockStep::ExpectRequest {
                method: "workspace/symbol",
                assert_params: None,
                respond: Some(json!([])),
            },
        ],
        backend_capabilities(true, false),
    ));
    h.start();
    h.send(request(14, "workspace/symbol", json!({})));

    let mut logs = Vec::new();
    loop {
        match h.recv() {
            Message::Notification(notification) => {
                assert_ne!(
                    notification.method, "aceProject/onModuleInitFinish",
                    "a vendor notification must not reach the client"
                );
                assert_ne!(
                    notification.method, "aceProject/parameterNameInlayHints",
                    "a vendor notification must not reach the client"
                );
                assert_eq!(notification.method, "window/logMessage");
                logs.push(notification);
            }
            Message::Response(response) => {
                assert_eq!(response.id, RequestId::from(14));
                break;
            }
            other => panic!("unexpected message before the response: {other:?}"),
        }
    }
    assert_eq!(logs.len(), 1, "only the readiness notification is standard");
    assert_eq!(logs[0].params["type"], json!(3));
    assert!(
        logs[0].params["message"]
            .as_str()
            .is_some_and(|message| message.contains("indexing finished"))
    );
    h.finish();
}

#[test]
fn workspace_symbol_concats_and_dedupes_in_project_order() {
    let x1 = symbol("alpha", URI_ENTRY_A, 10);
    let x2 = symbol("beta", URI_ENTRY_A, 20);
    let x3 = symbol("gamma", URI_ENTRY_B, 30);
    let mut h = Harness::two_projects(vec![
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/symbol",
                assert_params: None,
                respond: Some(json!([x1.clone(), x2.clone()])),
            }],
            backend_capabilities(false, false),
        ),
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/symbol",
                assert_params: None,
                respond: Some(json!([x2.clone(), x3.clone()])),
            }],
            backend_capabilities(false, false),
        ),
    ]);
    h.start();
    h.send(request(12, "workspace/symbol", json!({})));
    // Exactly one aggregated response: A's items first, `x2` deduplicated.
    assert_eq!(ok_value(expect_response(&h, 12)), json!([x1, x2, x3]));
    h.finish();
}

#[test]
fn workspace_diagnostic_merges_project_reports() {
    let report_a = json!({
        "kind": "full",
        "uri": URI_ENTRY_A,
        "version": 1,
        "items": [{ "message": "a" }],
    });
    let report_b = json!({
        "kind": "full",
        "uri": URI_ENTRY_B,
        "version": 1,
        "items": [],
    });
    let mut h = Harness::two_projects(vec![
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/diagnostic",
                assert_params: None,
                respond: Some(json!({ "items": [report_a.clone()] })),
            }],
            backend_capabilities(true, false),
        ),
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/diagnostic",
                assert_params: None,
                respond: Some(json!({ "items": [report_b.clone()] })),
            }],
            backend_capabilities(true, false),
        ),
    ]);
    h.start();
    h.send(request(
        14,
        "workspace/diagnostic",
        json!({ "previousResultIds": [] }),
    ));
    // Each project reports its own files; the client sees one merged report.
    assert_eq!(
        ok_value(expect_response(&h, 14)),
        json!({ "items": [report_a, report_b] })
    );
    h.finish();
}

#[test]
fn workspace_diagnostic_empty_reports_merge_to_an_empty_report() {
    let mut h = Harness::two_projects(vec![
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/diagnostic",
                assert_params: None,
                respond: Some(json!({ "items": [] })),
            }],
            backend_capabilities(true, false),
        ),
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/diagnostic",
                assert_params: None,
                respond: Some(json!({ "items": [] })),
            }],
            backend_capabilities(true, false),
        ),
    ]);
    h.start();
    h.send(request(
        16,
        "workspace/diagnostic",
        json!({ "previousResultIds": [] }),
    ));
    assert_eq!(
        ok_value(expect_response(&h, 16)),
        json!({ "items": [] }),
        "two empty project reports stay one empty report"
    );
    h.finish();
}

#[test]
fn workspace_diagnostic_backend_error_fails_the_whole_request() {
    let mut h = Harness::two_projects(vec![
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/diagnostic",
                assert_params: None,
                // `None` makes the mock answer with an internal-error reply.
                respond: None,
            }],
            backend_capabilities(true, false),
        ),
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/diagnostic",
                assert_params: None,
                respond: Some(json!({ "items": [] })),
            }],
            backend_capabilities(true, false),
        ),
    ]);
    h.start();
    h.send(request(
        17,
        "workspace/diagnostic",
        json!({ "previousResultIds": [] }),
    ));
    let error = expect_error(&h, 17, -32603, "mock backend failure");
    assert_eq!(error.message, "mock backend failure");
    h.finish();
}

#[test]
fn broadcast_error_fails_entire_request() {
    let mut h = Harness::two_projects(vec![
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/symbol",
                assert_params: None,
                // `None` makes the mock answer with an internal-error reply.
                respond: None,
            }],
            backend_capabilities(false, false),
        ),
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/symbol",
                assert_params: None,
                respond: Some(json!([symbol("ok", URI_ENTRY_B, 1)])),
            }],
            backend_capabilities(false, false),
        ),
    ]);
    h.start();
    h.send(request(13, "workspace/symbol", json!({})));
    let error = expect_error(&h, 13, -32603, "mock backend failure");
    assert_eq!(error.message, "mock backend failure");
    h.finish();
}

#[test]
fn backend_originated_ids_are_namespaced() {
    let mut h = Harness::two_projects(vec![backend_request_script(), backend_request_script()]);
    h.start();

    let mut projects: HashSet<usize> = HashSet::new();
    let mut exits = 0;
    while projects.len() < 2 || exits < 2 {
        match h.recv() {
            Message::Request(request) if request.method == "workspace/configuration" => {
                let id = request.id.to_string();
                let id = id.trim_matches('"').to_owned();
                if id.starts_with("hapx/backend/0/") {
                    projects.insert(0);
                } else if id.starts_with("hapx/backend/1/") {
                    projects.insert(1);
                } else {
                    panic!("unexpected remapped backend id `{id}`");
                }
                // Responding with the remapped id must replay to the backend.
                h.send(Message::Response(Response::new_ok(
                    RequestId::from(id),
                    json!({ "items": [] }),
                )));
            }
            Message::Notification(notification) if notification.method == "window/showMessage" => {
                exits += 1;
            }
            other => panic!("unexpected message while draining backend traffic: {other:?}"),
        }
    }
    assert_eq!(
        projects,
        HashSet::from([0, 1]),
        "both backends must be namespaced"
    );
    h.finish();
}

#[test]
fn cancel_broadcast_reaches_all_targets_with_remapped_ids() {
    let script = session_script(
        vec![
            MockStep::ExpectRequest {
                method: "workspace/symbol",
                assert_params: None,
                respond: Some(json!([symbol("in-a", URI_ENTRY_A, 1)])),
            },
            MockStep::ExpectNotification {
                method: "$/cancelRequest",
                assert_params: Some(assert_cancel_id_remapped),
            },
        ],
        backend_capabilities(false, false),
    );
    let mut h = Harness::two_projects(vec![script.clone(), script]);
    h.start();
    h.send(request(42, "workspace/symbol", json!({})));
    h.send(notification("$/cancelRequest", json!({ "id": 42 })));
    // Both backends still answer and the client still gets the final result;
    // the identical duplicated item is deduplicated by the concat.
    let response = expect_response(&h, 42);
    assert_eq!(ok_value(response), json!([symbol("in-a", URI_ENTRY_A, 1)]));
    h.finish();
}

#[test]
fn cancel_document_reaches_single_owner() {
    let mut h = Harness::two_projects(vec![
        session_script(
            vec![
                MockStep::ExpectRequest {
                    method: "textDocument/hover",
                    assert_params: Some(assert_document_uri_a),
                    respond: Some(hover_result("hover from project A")),
                },
                MockStep::ExpectNotification {
                    method: "$/cancelRequest",
                    assert_params: Some(assert_cancel_id_remapped),
                },
            ],
            backend_capabilities(true, false),
        ),
        session_script(vec![], backend_capabilities(false, true)),
    ]);
    h.start();
    h.send(document_request(5, "textDocument/hover", URI_ENTRY_A));
    h.send(notification("$/cancelRequest", json!({ "id": 5 })));
    let response = expect_response(&h, 5);
    assert_eq!(ok_value(response), hover_result("hover from project A"));
    h.finish();
}

#[test]
fn crash_isolation_and_liveness() {
    let mut h = Harness::two_projects(vec![
        session_script(
            vec![
                MockStep::ExpectRequest {
                    method: "textDocument/hover",
                    assert_params: Some(assert_document_uri_a),
                    respond: Some(hover_result("alive from project A")),
                },
                MockStep::ExpectRequest {
                    method: "workspace/symbol",
                    assert_params: None,
                    respond: Some(json!([symbol("only-a", URI_ENTRY_A, 1)])),
                },
            ],
            backend_capabilities(true, false),
        ),
        crash_script(3),
    ]);
    h.start();

    // Project B crashed right after `initialized`; wait until the broker has
    // processed the exit so the dead-project checks below are deterministic.
    match h.recv() {
        Message::Notification(notification) => {
            assert_eq!(notification.method, "window/showMessage");
            let message = notification.params["message"]
                .as_str()
                .expect("showMessage text");
            assert!(
                message.contains("exited (code 3)"),
                "`{message}` must report the exit code"
            );
            assert!(message.contains(ROOT_B), "`{message}` must name project B");
        }
        other => panic!("expected the crash notification first, got {other:?}"),
    }

    // Document requests to the dead project fail with its project index...
    h.send(document_request(6, "textDocument/hover", URI_ENTRY_B));
    let error = expect_error(&h, 6, -32603, "backend for project 1 is not running");
    assert_eq!(error.message, "backend for project 1 is not running");

    // ...while project A keeps serving documents...
    h.send(document_request(7, "textDocument/hover", URI_ENTRY_A));
    assert_eq!(
        ok_value(expect_response(&h, 7)),
        hover_result("alive from project A")
    );

    // ...and broadcasts only reach the alive project.
    h.send(request(8, "workspace/symbol", json!({})));
    assert_eq!(
        ok_value(expect_response(&h, 8)),
        json!([symbol("only-a", URI_ENTRY_A, 1)])
    );
    h.finish();
}

#[test]
fn unowned_uri_and_unknown_method_errors() {
    let mut h = Harness::two_projects(vec![
        session_script(vec![], backend_capabilities(false, false)),
        session_script(vec![], backend_capabilities(false, false)),
    ]);
    h.start();

    let outside = uri_for(outside_main());
    h.send(document_request(3, "textDocument/hover", &outside));
    let expected = format!("URI does not belong to a known project root ({ROOT_A}, {ROOT_B})");
    let error = expect_error(&h, 3, -32602, &expected);
    assert_eq!(error.message, expected);

    h.send(request(4, "hello", json!({})));
    let error = expect_error(&h, 4, -32601, "unsupported method `hello`");
    assert_eq!(error.message, "unsupported method `hello`");
    h.finish();
}

#[test]
fn apply_edit_merges_disjoint_edits() {
    let mut h = Harness::two_projects(vec![
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/applyEdit",
                assert_params: None,
                respond: Some(apply_edit_response(
                    URI_FILE_A,
                    json!([edit(0, 2, "from A")]),
                )),
            }],
            backend_capabilities(false, false),
        ),
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/applyEdit",
                assert_params: None,
                respond: Some(apply_edit_response(
                    URI_FILE_B,
                    json!([edit(3, 4, "from B")]),
                )),
            }],
            backend_capabilities(false, false),
        ),
    ]);
    h.start();
    h.send(request(
        20,
        "workspace/applyEdit",
        json!({ "label": "apply" }),
    ));
    let response = expect_response(&h, 20);
    assert_eq!(
        ok_value(response),
        json!({
            "changes": {
                (URI_FILE_A): json!([edit(0, 2, "from A")]),
                (URI_FILE_B): json!([edit(3, 4, "from B")]),
            }
        })
    );
    h.finish();
}

#[test]
fn apply_edit_rejects_overlapping_edits() {
    let mut h = Harness::two_projects(vec![
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/applyEdit",
                assert_params: None,
                respond: Some(apply_edit_response(
                    URI_FILE_A,
                    json!([edit(1, 3, "outer")]),
                )),
            }],
            backend_capabilities(false, false),
        ),
        session_script(
            vec![MockStep::ExpectRequest {
                method: "workspace/applyEdit",
                assert_params: None,
                respond: Some(apply_edit_response(
                    URI_FILE_A,
                    json!([edit(1, 5, "inner")]),
                )),
            }],
            backend_capabilities(false, false),
        ),
    ]);
    h.start();
    h.send(request(21, "workspace/applyEdit", json!({})));
    let error = expect_error(&h, 21, -32603, "conflicting workspace edits for");
    assert!(
        error.message.contains(URI_FILE_A),
        "`{}` must name `{URI_FILE_A}`",
        error.message
    );
    h.finish();
}

#[test]
fn shutdown_waits_for_all_then_exits_cleanly() {
    let mut h = Harness::two_projects(vec![
        session_script(vec![], backend_capabilities(false, false)),
        session_script(vec![], backend_capabilities(false, false)),
    ]);
    h.start();
    // `finish` drives the AwaitAll `shutdown`: the `null` reply only arrives
    // after every backend answered, then `exit` ends both sessions.
    h.finish();
}

#[test]
fn empty_broadcast_after_crash() {
    let mut h = Harness::two_projects(vec![crash_script(3), crash_script(3)]);
    h.start();

    // Both projects crash; collect the two exit notifications before probing.
    let mut crash_messages = Vec::new();
    while crash_messages.len() < 2 {
        match h.recv() {
            Message::Notification(notification) if notification.method == "window/showMessage" => {
                let message = notification.params["message"]
                    .as_str()
                    .expect("showMessage text")
                    .to_owned();
                assert!(
                    message.contains("exited (code 3)"),
                    "`{message}` must report the exit"
                );
                crash_messages.push(message);
            }
            other => panic!("expected a crash notification, got {other:?}"),
        }
    }
    assert!(
        crash_messages.iter().any(|m| m.contains(ROOT_A)),
        "missing project A crash"
    );
    assert!(
        crash_messages.iter().any(|m| m.contains(ROOT_B)),
        "missing project B crash"
    );

    // With no live targets a broadcast completes immediately and empty.
    h.send(request(30, "workspace/symbol", json!({})));
    assert_eq!(ok_value(expect_response(&h, 30)), json!([]));
    h.send(request(31, "workspace/applyEdit", json!({})));
    assert_eq!(ok_value(expect_response(&h, 31)), json!({ "changes": {} }));
    h.finish();
}

#[test]
fn initialize_backend_failure_replies_error() {
    let mut h = Harness::one_project(vec![MockStep::ExpectRequest {
        method: "initialize",
        assert_params: None,
        // `None` makes the mock answer with an internal-error reply.
        // The driver thread exhausts its script afterwards and panics, which
        // is expected: the broker tears the session down mid-script.
        respond: None,
    }]);
    let error = h
        .initialize(1)
        .response_result
        .expect_err("initialize must fail");
    assert_eq!(error.code, -32603);
    assert!(
        error
            .message
            .contains("backend initialize failed: mock backend failure"),
        "`{}`",
        error.message
    );
    assert!(
        h.join().is_err(),
        "run() must return Err after a backend initialize failure"
    );
}

#[test]
fn resolver_failure_replies_error() {
    // No scripts: discovery fails before any backend is spawned.
    let mut h = Harness::new(FailingResolver, vec![]);
    let error = h
        .initialize(1)
        .response_result
        .expect_err("initialize must fail");
    assert_eq!(error.code, -32603);
    assert!(
        error.message.contains("fixture resolver failure"),
        "`{}`",
        error.message
    );
    assert!(
        h.join().is_err(),
        "run() must return Err when discovery fails"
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
    for entry in std::fs::read_dir(root).expect("the trace root exists") {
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

/// The first line in `lines` matching `event` and, when given, a message
/// method.
#[cfg(debug_assertions)]
fn find_line<'a>(lines: &'a [Value], event: &str, method: Option<&str>) -> Option<&'a Value> {
    lines.iter().find(|line| {
        line["event"] == json!(event)
            && method.is_none_or(|method| line["message"]["method"] == json!(method))
    })
}

/// The debug-build protocol trace records the client and the backend boundary
/// of a routed session, one directory per project, with the request-id rewrite
/// on one line — and it keeps everything that belongs to no single project
/// (`initialize`, `shutdown`, `exit`) in the session-common directory.
#[cfg(debug_assertions)]
#[test]
fn the_broker_trace_records_both_boundaries_with_the_rewritten_ids() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("lsp-trace");
    let script = session_script(
        vec![MockStep::ExpectRequest {
            method: "textDocument/hover",
            assert_params: Some(assert_document_uri_a),
            respond: Some(json!({ "contents": { "value": "mock hover" } })),
        }],
        backend_capabilities(true, false),
    );
    let mut harness = Harness::traced(
        FixtureResolver(vec![PathBuf::from(ROOT_A)]),
        vec![script],
        &root,
    );

    harness.start();
    harness.send(document_request(2, "textDocument/hover", URI_ENTRY_A));
    assert!(expect_response(&harness, 2).response_result.is_ok());
    harness.finish();
    if let Some(trace) = &harness.trace {
        trace.shutdown();
    }

    let files = trace_files(&root);
    assert_eq!(
        files.len(),
        2,
        "one project and the session-common directory: {:?}",
        files.iter().map(|(name, _, _)| name).collect::<Vec<_>>()
    );
    let (common_name, common_file, common) = &files[0];
    let (project_name, project_file, project) = &files[1];
    assert_eq!(common_name, "_session-common");
    // One recorder session: the common sink and the project sink share the
    // file name, and each directory holds exactly that file.
    assert_eq!(
        common_file, project_file,
        "the session name is shared across sinks"
    );
    let parsed = arkts_lsp::trace::managed_file(common_file)
        .unwrap_or_else(|| panic!("a managed session file name: {common_file}"));
    assert_eq!(
        parsed.session,
        common[1]["session"].as_str().expect("a session id"),
        "the file id is the line id"
    );
    assert!(
        project_name.starts_with("project-a-"),
        "the project directory is named after the project root: {project_name}"
    );

    // The project's file carries both boundaries of the routed hover call.
    let request = find_line(project, "send", Some("textDocument/hover"))
        .unwrap_or_else(|| panic!("the backend-bound request: {project:#?}"));
    assert_eq!(request["direction"], json!("client_to_server"));
    assert_eq!(request["boundary"], json!("backend"));
    assert_eq!(request["outcome"], json!("sent"));
    assert_eq!(request["scope"], json!("project"));
    assert_eq!(request["project_root"], json!(ROOT_A));
    assert_eq!(request["project"], json!(project_name));
    assert_eq!(request["backend"]["toolchain"], json!("mock-0"));
    assert_eq!(
        request["correlation"],
        json!({ "client_id": 2, "backend_id": "hapx/req/0" }),
        "the rewrite is named on one line"
    );

    // The same request is recorded where it entered the broker, attributed to
    // the project that owns its document.
    let observed = project
        .iter()
        .find(|line| {
            line["event"] == json!("message")
                && line["boundary"] == json!("client")
                && line["message"]["method"] == json!("textDocument/hover")
        })
        .unwrap_or_else(|| panic!("the client-bound request: {project:#?}"));
    assert_eq!(observed["direction"], json!("client_to_server"));
    assert_eq!(observed["correlation"], json!({ "client_id": 2 }));

    // The backend answers with the id it was given, not the client's.
    let answered = project
        .iter()
        .find(|line| {
            line["event"] == json!("message")
                && line["boundary"] == json!("backend")
                && line["message"]["id"] == json!("hapx/req/0")
        })
        .unwrap_or_else(|| panic!("the backend-bound response: {project:#?}"));
    assert_eq!(answered["direction"], json!("server_to_client"));
    assert_eq!(answered["boundary"], json!("backend"));
    assert_eq!(answered["correlation"]["backend_id"], json!("hapx/req/0"));

    let relayed = project
        .iter()
        .find(|line| {
            line["event"] == json!("send")
                && line["boundary"] == json!("client")
                && line["message"]["id"] == json!(2)
        })
        .unwrap_or_else(|| panic!("the client-bound relay: {project:#?}"));
    assert_eq!(relayed["direction"], json!("server_to_client"));
    assert_eq!(relayed["outcome"], json!("sent"));
    assert_eq!(
        relayed["correlation"],
        json!({ "client_id": 2, "backend_id": "hapx/req/0" })
    );

    // The handshake and the end of the session belong to no single project.
    assert!(
        common
            .iter()
            .all(|line| line.get("project").is_none() && line.get("project_root").is_none()),
        "a common line never claims a project: {common:#?}"
    );
    let initialize = find_line(common, "message", Some("initialize"))
        .expect("the client initialize request is recorded");
    assert_eq!(initialize["direction"], json!("client_to_server"));
    assert_eq!(initialize["scope"], json!("session"));
    let merged = common
        .iter()
        .find(|line| {
            line["event"] == json!("send")
                && line["boundary"] == json!("client")
                && line["message"]["id"] == json!(1)
        })
        .unwrap_or_else(|| panic!("the merged initialize response: {common:#?}"));
    assert_eq!(merged["outcome"], json!("sent"));
    assert_eq!(merged["correlation"]["client_id"], json!(1));
    assert!(
        find_line(common, "message", Some("shutdown")).is_some(),
        "the shutdown request is recorded"
    );
    assert!(
        find_line(common, "message", Some("exit")).is_some(),
        "the exit notification is recorded"
    );
    // The end of the client *stream* needs a real pipe to close, so it is
    // asserted by the process-level test; this in-memory client keeps its end
    // of the transport open for the whole session.
    let end = common
        .last()
        .filter(|line| line["event"] == json!("session"))
        .unwrap_or_else(|| panic!("the session end marker: {common:#?}"));
    assert_eq!(end["phase"], json!("end"));
    assert_eq!(end["dropped"], json!(0));
}

// ---------------------------------------------------------------------------
// Bounded admission
// ---------------------------------------------------------------------------

/// A client that stops reading cannot make the broker retain one ingress event
/// per message a backend produces.
///
/// The evidence is deterministic: the mock produces [`FLOOD`] messages, the
/// ingress budget is a handful of messages, and the session's own meter reports
/// the retained count and both high-waters while the flood is still in flight.
#[test]
fn a_slow_client_bounds_the_ingress_queue_instead_of_growing_it() {
    const FLOOD: usize = 200;
    const PAYLOAD_BYTES: usize = 4096;

    let report = Arc::new(AdmissionReport::default());
    let ingress_budget = QueueBudget::new(4, 64 * 1024 * 1024);
    let admission = BrokerAdmission {
        budgets: BrokerBudgets {
            ingress: ingress_budget,
            ..BrokerBudgets::default()
        },
        report: Arc::clone(&report),
    };

    let mut flood: Vec<MockStep> = (0..FLOOD)
        .map(|index| {
            MockStep::SendNotification(Notification::new(
                "$/progress".to_owned(),
                json!({
                    "token": format!("flood-{index}"),
                    "value": {
                        "kind": "report",
                        // Unique prefix, fixed size: the drain below can prove
                        // the broker delivered the flood in order.
                        "text": format!("{index}:{}", "x".repeat(PAYLOAD_BYTES)),
                    },
                }),
            ))
        })
        .collect();
    flood.push(MockStep::Exit(0));

    let (client, server_side) = slow_client_pair();
    let mut h = Harness::assemble(
        client,
        server_side,
        FixtureResolver(vec![PathBuf::from(ROOT_A)]),
        vec![session_script(flood, backend_capabilities(false, false))],
        #[cfg(debug_assertions)]
        None,
        admission,
    );
    h.start();

    // The client reads nothing on purpose: the broker blocks in its own write
    // to the client after one message, the ingress fills to its budget, and the
    // backend reader (then the mock) blocks on the mailbox instead of the heap
    // growing with every produced message.
    let ingress = report
        .ingress()
        .expect("the session registers its ingress meter");
    std::thread::sleep(Duration::from_millis(100));
    let stalled = ingress.snapshot();
    assert_eq!(
        stalled.retained_messages, ingress_budget.messages,
        "a stalled client leaves the ingress exactly at its count budget"
    );
    assert_eq!(
        stalled.high_water_messages, ingress_budget.messages,
        "the retained count never exceeds the budget"
    );
    assert!(
        stalled.admitted_messages < FLOOD,
        "the ingress blocks its producers instead of admitting a whole flood: \
         {} admitted",
        stalled.admitted_messages
    );
    assert!(
        stalled.largest_message_bytes >= PAYLOAD_BYTES,
        "the recorded payload size must include the large message: {}",
        stalled.largest_message_bytes
    );
    assert!(
        stalled.high_water_bytes <= ingress_budget.bytes,
        "the retained bytes stay within the byte budget: {}",
        stalled.high_water_bytes
    );

    // Drain the flood: every message arrives, in order, even though the
    // retained count never grew past the budget.
    let mut tokens = HashSet::new();
    // The mock's exit report is sent by a different producer than its frames,
    // so it may interleave with the drain; the frames themselves stay ordered.
    let mut reported_exit = false;
    for position in 0..FLOOD {
        let expected = format!("{position}:");
        loop {
            match h.recv() {
                Message::Notification(notification) if notification.method == "$/progress" => {
                    let text = notification.params["value"]["text"]
                        .as_str()
                        .expect("the progress payload survives");
                    assert!(
                        text.starts_with(&expected),
                        "message {position} arrived out of order: {}",
                        &text[..text.len().min(16)]
                    );
                    let token = notification.params["token"].clone();
                    assert!(
                        tokens.insert(token.clone()),
                        "every work-done stream keeps its own token: {token}"
                    );
                    break;
                }
                Message::Notification(notification)
                    if notification.method == "window/showMessage" =>
                {
                    reported_exit = true;
                }
                other => panic!("expected a progress notification, got {other:?}"),
            }
        }
    }
    let drained = ingress.snapshot();
    assert!(
        drained.admitted_messages >= FLOOD,
        "every produced message was admitted, none dropped: {}",
        drained.admitted_messages
    );
    assert_eq!(
        drained.high_water_messages, ingress_budget.messages,
        "200 produced messages do not move the retention bound"
    );

    // The backend exited; consume its report so the session finishes promptly.
    while !reported_exit {
        match h.recv() {
            Message::Notification(notification) if notification.method == "window/showMessage" => {
                reported_exit = true;
            }
            other => panic!("expected the backend exit report, got {other:?}"),
        }
    }
    h.finish();
}

/// A client's answer to a backend-originated request is a message like any
/// other: when the backend's stdin mailbox is full, the answer terminates the
/// unresponsive session and is reported instead of vanishing ( review
/// F1).
///
/// Before the fix this path used a bare `send().is_ok()`, so `Overloaded` was
/// collapsed with `Closed` and only fed the debug trace: the answer was dropped
/// silently and the backend was never declared unresponsive, because no later
/// `send_to_backend` would notice.
#[test]
fn a_client_response_to_a_full_backend_mailbox_terminates_the_backend() {
    let gate = Gate::new();
    let held = vec![
        MockStep::ExpectRequest {
            method: "initialize",
            assert_params: Some(assert_single_workspace_folder),
            respond: Some(backend_capabilities(false, false)),
        },
        MockStep::ExpectNotification {
            method: "initialized",
            assert_params: None,
        },
        // The backend asks the client something, then stops reading its stdin.
        MockStep::SendRequest(Request::new(
            RequestId::from(1),
            "workspace/configuration".to_owned(),
            json!({ "items": [] }),
        )),
        MockStep::Hold(gate.clone()),
        MockStep::Exit(0),
    ];

    let report = Arc::new(AdmissionReport::default());
    // One slot: a single hover fills it while the mock is holding.
    let stdin_budget = QueueBudget::new(1, 4096);
    let admission = BrokerAdmission {
        budgets: BrokerBudgets {
            backend_stdin: stdin_budget,
            ..BrokerBudgets::default()
        },
        report: Arc::clone(&report),
    };
    let (client, server_side) = Connection::memory();
    let mut h = Harness::assemble(
        client,
        server_side,
        FixtureResolver(vec![PathBuf::from(ROOT_A)]),
        vec![held],
        #[cfg(debug_assertions)]
        None,
        admission,
    );
    h.start();

    let backend_request = match h.recv() {
        Message::Request(request) => {
            assert_eq!(request.method, "workspace/configuration");
            request
        }
        other => panic!("expected the backend's request, got {other:?}"),
    };

    // Fill the single mailbox slot: the request is admitted and stays pending,
    // because the mock has stopped reading.
    h.send(document_request(11, "textDocument/hover", URI_ENTRY_A));

    // The answer is the message that does not fit. It must end the session, not
    // be dropped.
    h.send(Message::Response(Response::new_ok(
        backend_request.id.clone(),
        json!({ "items": [] }),
    )));

    let error = expect_error(&h, 11, -32603, "is no longer available");
    assert!(
        error.message.starts_with("textDocument/hover failed"),
        "the pending request fails explicitly: {}",
        error.message
    );
    // The failed request is answered first, then the stop is reported.
    let stop_report = match h.recv() {
        Message::Notification(notification) if notification.method == "window/showMessage" => {
            notification
        }
        other => panic!("expected the stop report, got {other:?}"),
    };
    let text = stop_report.params["message"]
        .as_str()
        .expect("the stop report carries a message");
    assert!(
        text.contains("stopped reading its input"),
        "the report states the overload policy: {text}"
    );

    // The refused answer is accounted for, and the mailbox kept its bound.
    let snapshot = report
        .backend(ProjectId(0))
        .expect("the session registers a stdin meter for project 0")
        .snapshot();
    assert_eq!(
        snapshot.high_water_messages, stdin_budget.messages,
        "the mailbox never exceeded its budget: {snapshot:?}"
    );
    assert_eq!(
        snapshot.rejected_messages, 1,
        "the client's answer is the message that did not fit: {snapshot:?}"
    );

    // Later traffic to the terminated project is refused explicitly.
    h.send(document_request(12, "textDocument/hover", URI_ENTRY_A));
    let error = expect_error(&h, 12, -32603, "backend for project 0 is not running");
    assert_eq!(error.message, "backend for project 0 is not running");

    gate.release();
    h.finish();
}

/// The backend's own token marker, then the mock stops reading its stdin.
fn hold_marker() -> Notification {
    Notification::new(
        "window/logMessage".to_owned(),
        json!({ "type": 3, "message": "holding" }),
    )
}

/// A backend that stops reading its stdin is terminated with an explicit
/// error, not accumulated: its pending requests fail, and the other project
/// keeps serving.
#[test]
fn a_backend_that_stops_reading_its_stdin_is_terminated() {
    let gate = Gate::new();
    let held = vec![
        MockStep::ExpectRequest {
            method: "initialize",
            assert_params: Some(assert_single_workspace_folder),
            respond: Some(backend_capabilities(true, false)),
        },
        MockStep::ExpectNotification {
            method: "initialized",
            assert_params: None,
        },
        // Observable barrier: once the client sees this, the mock has consumed
        // `initialized` and is about to stop reading.
        MockStep::SendNotification(hold_marker()),
        MockStep::Hold(gate.clone()),
        MockStep::Exit(0),
    ];
    let reporter = session_script(
        vec![MockStep::ExpectRequest {
            method: "textDocument/hover",
            assert_params: None,
            respond: Some(hover_result("reporter")),
        }],
        backend_capabilities(true, false),
    );

    let report = Arc::new(AdmissionReport::default());
    let stdin_budget = QueueBudget::new(2, 4096);
    let admission = BrokerAdmission {
        budgets: BrokerBudgets {
            backend_stdin: stdin_budget,
            ..BrokerBudgets::default()
        },
        report: Arc::clone(&report),
    };
    let (client, server_side) = Connection::memory();
    let mut h = Harness::assemble(
        client,
        server_side,
        FixtureResolver(vec![PathBuf::from(ROOT_A), PathBuf::from(ROOT_B)]),
        vec![held, reporter],
        #[cfg(debug_assertions)]
        None,
        admission,
    );
    h.start();
    match h.recv() {
        Message::Notification(notification) => assert_eq!(notification.method, "window/logMessage"),
        other => panic!("expected the hold marker, got {other:?}"),
    }

    // Two messages fit the two-message budget; the third is refused, which
    // terminates the session and fails every request still pending on it.
    for id in [11, 12, 13] {
        h.send(document_request(id, "textDocument/hover", URI_ENTRY_A));
    }
    let mut failures = Vec::new();
    let overload_report = loop {
        match h.recv() {
            Message::Response(response) => {
                let error = response
                    .response_result
                    .expect_err("a request to a terminated backend must fail");
                failures.push((response.id, error));
            }
            Message::Notification(notification) if notification.method == "window/showMessage" => {
                break notification;
            }
            other => panic!("expected an error response or the stop report, got {other:?}"),
        }
    };
    assert_eq!(
        failures.len(),
        3,
        "every pending request of the terminated backend fails: {failures:?}"
    );
    for (id, error) in &failures {
        assert!(
            error.message.contains("is no longer available"),
            "request {id} names the dead backend: {}",
            error.message
        );
    }
    let text = overload_report.params["message"]
        .as_str()
        .expect("the stop report carries a message");
    assert!(
        text.contains("stopped reading its input"),
        "the report states the overload policy: {text}"
    );
    assert!(
        text.contains(&format!("{} messages", stdin_budget.messages)),
        "the report names the budget that was reached: {text}"
    );

    // The bounded mailbox is what the report describes.
    let backend = report
        .backend(ProjectId(0))
        .expect("the session registers a stdin meter for project 0");
    let snapshot = backend.snapshot();
    assert_eq!(
        snapshot.high_water_messages, stdin_budget.messages,
        "the backend's stdin queue retained at most its budget"
    );
    assert_eq!(
        snapshot.rejected_messages, 1,
        "exactly the message that did not fit was refused: {snapshot:?}"
    );
    assert!(
        snapshot.largest_message_bytes > 0,
        "the payload accounting is live: {snapshot:?}"
    );

    // Documents of the terminated project are rejected; the survivor serves.
    h.send(document_request(14, "textDocument/hover", URI_ENTRY_A));
    let error = expect_error(&h, 14, -32603, "backend for project 0 is not running");

    assert_eq!(error.message, "backend for project 0 is not running");
    h.send(document_request(15, "textDocument/hover", URI_ENTRY_B));
    let response = expect_response(&h, 15);
    assert_eq!(
        ok_value(response)["contents"][0]["value"],
        json!("reporter"),
        "the other project is unaffected"
    );

    // Releasing the gate lets the mock script finish and report its exit.
    gate.release();
    h.finish();
}
