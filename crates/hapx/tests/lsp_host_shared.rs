// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Process-level contract for `hapx serve lsp --shared`.
//!
//! Every case drives the real binary over real stdio against a real Unix-socket
//! endpoint: either an in-process [`HostServer`] or a purpose-built fake host
//! that answers the same standard LSP frames. Temporary runtimes are the only
//! fixtures; no test touches the developer's home, a toolchain or the network.
//!
//! The assertions are observable protocol facts: response ids, server-to-client
//! requests, translated `initialize` options, intact frames under a burst,
//! exit codes and cleanup. They do not inspect bridge internals.
#![cfg(unix)]

use std::{
    fs,
    io::{BufReader, Read as _, Write as _},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use hapx::lsp::host::{
    Endpoint, HostOptions, HostReport, HostServer, IPC_SOCKET_FILE, ShutdownReason,
};
use lsp_server::{Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);

fn options() -> HostOptions {
    HostOptions {
        shutdown_timeout: Duration::from_secs(2),
        idle_timeout: None,
        verbose: false,
        watch_interrupt: false,
        budget: hapx::lsp::host::HostBudget::default(),
    }
}

/// An in-process host bound to the temporary runtime's default IPC endpoint.
struct Running {
    stop: Arc<AtomicBool>,
    result: mpsc::Receiver<anyhow::Result<HostReport>>,
    handle: JoinHandle<()>,
}

impl Running {
    fn start(runtime: &Path) -> Self {
        let server = HostServer::start(
            Endpoint::Unix(runtime.join(IPC_SOCKET_FILE)),
            runtime,
            options(),
        )
        .expect("host starts");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let (sender, result) = mpsc::channel();
        let handle = thread::spawn(move || {
            let _ = sender.send(server.run(&stop_for_thread));
        });
        Self {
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

/// The real `hapx serve lsp --shared` child process.
struct Bridge {
    child: Child,
    stdin: Option<ChildStdin>,
    incoming: mpsc::Receiver<std::io::Result<Option<Message>>>,
    stderr: mpsc::Receiver<String>,
}

impl Bridge {
    fn spawn(home: &Path, runtime: &Path, args: &[&str]) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_hapx"))
            .current_dir(home)
            .env("NO_COLOR", "1")
            .env("HAPX_HOME", home)
            .env("HAPX_RUNTIME_DIR", runtime)
            .args(["serve", "lsp", "--experimental", "--shared"])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the shared bridge starts");

        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("bridge stdout");
        // A small bound makes a slow test reader apply backpressure all the way
        // to the bridge and the host instead of buffering the burst here.
        let (sender, incoming) = mpsc::sync_channel(4);
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let message = arkts_lsp::server::read_message(&mut reader);
                let done = !matches!(&message, Ok(Some(_)));
                let _ = sender.send(message);
                if done {
                    return;
                }
            }
        });

        let mut stderr_stream = child.stderr.take().expect("bridge stderr");
        let (stderr_sender, stderr) = mpsc::channel();
        thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr_stream.read_to_string(&mut text);
            let _ = stderr_sender.send(text);
        });

        Self {
            child,
            stdin,
            incoming,
            stderr,
        }
    }

    fn send(&mut self, message: &Message) {
        let stdin = self.stdin.as_mut().expect("the bridge stdin is still open");
        message.write(stdin).expect("bridge write");
        stdin.flush().expect("bridge flush");
    }

    fn recv(&mut self) -> Message {
        self.incoming
            .recv_timeout(WAIT)
            .expect("the bridge answered within the test budget")
            .expect("the bridge stdout is readable")
            .expect("the bridge wrote a message")
    }

    /// Read the response to `id`, answering any server-to-client request on the
    /// way. This is the bidirectional half of the bridge contract.
    fn recv_response(&mut self, id: i32) -> Response {
        loop {
            match self.recv() {
                Message::Response(response) if response.id == RequestId::from(id) => {
                    return response;
                }
                Message::Request(request) => {
                    self.send(&Message::Response(Response::new_ok(
                        request.id,
                        Value::Null,
                    )));
                }
                // Progress and log notifications are interleaved with the
                // responses; they are part of the same forward-only stream.
                Message::Notification(_) => {}
                other => panic!("unexpected bridge message before response {id}: {other:?}"),
            }
        }
    }

    fn close_stdin(&mut self) {
        self.stdin.take();
    }

    /// Wait for the bridge to exit, then return its code, stderr and every
    /// stdout frame that arrived.
    fn wait(mut self) -> (i32, String, Vec<Message>) {
        // Keep stdin open while waiting: a bridge that is expected to fail on
        // the host side must not race a client EOF that would mask the exit
        // code under test. Tests that end the session themselves close stdin
        // or send `exit` first.
        let status = wait_for_exit(&mut self.child);
        let mut messages = Vec::new();
        while let Ok(result) = self.incoming.recv_timeout(Duration::from_secs(1)) {
            match result {
                Ok(Some(message)) => messages.push(message),
                Ok(None) => break,
                Err(error) => panic!("bridge stdout read failed: {error}"),
            }
        }
        let stderr = self.stderr.recv_timeout(WAIT).unwrap_or_default();
        (status, stderr, messages)
    }
}

fn wait_for_exit(child: &mut Child) -> i32 {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(status) = child.try_wait().expect("child status") {
            return status.code().expect("the bridge exited normally");
        }
        assert!(
            Instant::now() < deadline,
            "the bridge did not exit in {WAIT:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn initialize(capabilities: Value) -> Message {
    Message::Request(Request::new(
        RequestId::from(1),
        "initialize".to_owned(),
        json!({ "capabilities": capabilities, "processId": null }),
    ))
}

fn initialized() -> Message {
    Message::Notification(Notification::new("initialized".to_owned(), json!({})))
}

fn shutdown() -> Message {
    Message::Request(Request::new(
        RequestId::from(2),
        "shutdown".to_owned(),
        Value::Null,
    ))
}

fn exit() -> Message {
    Message::Notification(Notification::new("exit".to_owned(), Value::Null))
}

fn hapx_initialize_result() -> Value {
    json!({
        "capabilities": {
            "positionEncoding": "utf-16",
            "experimental": { "hapx": { "maturity": "technical-preview" } }
        },
        "serverInfo": { "name": "hapx-lsp-host", "version": "test" },
    })
}

fn assert_initialize_response(response: &Response) {
    assert!(
        response.response_result.is_ok(),
        "initialize failed: {:?}",
        response.response_result
    );
    let result = response.response_result.as_ref().unwrap();
    assert_eq!(result["serverInfo"]["name"], "hapx-lsp-host");
}

/// A second, direct client used to prove the bridge only closed its own
/// connection.
struct DirectClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl DirectClient {
    fn connect(path: &Path) -> Self {
        let stream = UnixStream::connect(path).expect("connect to the host endpoint");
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

    fn finish(&mut self) {
        self.send(&initialize(json!({})));
        let Message::Response(response) = self.recv() else {
            panic!("expected an initialize response");
        };
        assert_initialize_response(&response);
        self.send(&shutdown());
        let Message::Response(response) = self.recv() else {
            panic!("expected a shutdown response");
        };
        assert_eq!(response.response_result.ok(), Some(Value::Null));
        self.send(&exit());
    }
}

/// Start a fake endpoint that accepts exactly one connection and runs `script`.
fn fake_host<F>(path: &Path, script: F) -> JoinHandle<()>
where
    F: FnOnce(UnixStream) + Send + 'static,
{
    let listener = UnixListener::bind(path).expect("fake host binds");
    thread::spawn(move || {
        let (stream, _) = listener.accept().expect("fake host accepts");
        stream
            .set_read_timeout(Some(WAIT))
            .expect("fake host read timeout");
        script(stream);
    })
}

fn directories(root: &Path) -> (PathBuf, PathBuf) {
    (root.join("home"), root.join("runtime"))
}

/// `/tmp` keeps the AF_UNIX endpoint under SUN_LEN on macOS; the default
/// per-user temp directory plus `runtime/lsp-host.sock` is too long.
fn short_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("hx")
        .tempdir_in("/tmp")
        .unwrap()
}

// ---------------------------------------------------------------------------
// Success path: the real bridge against the real host.
// ---------------------------------------------------------------------------

#[test]
fn the_bridge_serves_bidirectional_lsp_and_closes_only_its_session() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    fs::create_dir_all(&home).unwrap();
    let host = Running::start(&runtime);
    let socket = runtime.join(IPC_SOCKET_FILE);
    let mut bridge = Bridge::spawn(&home, &runtime, &[]);

    bridge.send(&initialize(json!({
        "workspace": {
            "configuration": true,
            "workspaceFolders": true,
            "didChangeWatchedFiles": { "dynamicRegistration": true }
        },
        "window": { "workDoneProgress": true }
    })));
    let response = bridge.recv_response(1);
    assert_initialize_response(&response);

    // `initialized` makes the host issue its own server-to-client requests.
    // Answering them through the bridge proves the reverse direction: the
    // host's request ids and the client's responses cross the same pump.
    bridge.send(&initialized());
    bridge.send(&Message::Request(Request::new(
        RequestId::from(3),
        "workspace/symbol".to_owned(),
        json!({ "query": "" }),
    )));
    let symbols = bridge.recv_response(3);
    assert!(
        symbols.response_result.is_ok(),
        "workspace/symbol failed: {:?}",
        symbols.response_result
    );

    bridge.send(&shutdown());
    let shutdown_response = bridge.recv_response(2);
    assert_eq!(shutdown_response.response_result.ok(), Some(Value::Null));
    bridge.send(&exit());
    let (code, stderr, _messages) = bridge.wait();
    assert_eq!(code, 0, "a client-ended session exits cleanly: {stderr}");
    assert!(
        stderr.is_empty(),
        "a clean bridge writes diagnostics to stderr only when something failed: {stderr}"
    );

    // The bridge closed one connection, not the host: a new client can still
    // initialize and finish against the same process.
    let mut direct = DirectClient::connect(&socket);
    direct.finish();
    let report = host.finish();
    assert_eq!(report.reason, ShutdownReason::Stopped);
    assert!(
        report.connections >= 2,
        "the host served the bridge and the direct client: {report:?}"
    );
}

#[test]
fn the_bridge_can_reach_an_explicit_tcp_endpoint() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    fs::create_dir_all(&home).unwrap();
    let server = HostServer::start(
        Endpoint::Tcp("127.0.0.1:0".parse().unwrap()),
        &runtime,
        options(),
    )
    .expect("the host binds an ephemeral loopback port");
    let Endpoint::Tcp(address) = server.endpoint().clone() else {
        panic!("expected a TCP endpoint");
    };
    let stop = Arc::new(AtomicBool::new(false));
    let stop_for_thread = Arc::clone(&stop);
    let (sender, result) = mpsc::channel();
    let handle = thread::spawn(move || {
        let _ = sender.send(server.run(&stop_for_thread));
    });

    let endpoint = format!("tcp:{address}");
    let mut bridge = Bridge::spawn(&home, &runtime, &["--endpoint", &endpoint]);
    bridge.send(&initialize(json!({})));
    assert_initialize_response(&bridge.recv_response(1));
    bridge.send(&shutdown());
    assert_eq!(
        bridge.recv_response(2).response_result.ok(),
        Some(Value::Null)
    );
    bridge.send(&exit());
    let (code, stderr, _) = bridge.wait();
    assert_eq!(code, 0, "{stderr}");

    stop.store(true, Ordering::SeqCst);
    result
        .recv_timeout(WAIT)
        .expect("the TCP host stopped")
        .expect("the TCP host run succeeded");
    handle.join().unwrap();
}

// ---------------------------------------------------------------------------
// Project discovery: the command line is translated, not ignored.
// ---------------------------------------------------------------------------

#[test]
fn command_line_discovery_is_merged_over_the_client_initialize_options() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    fs::create_dir_all(&home).unwrap();
    let endpoint = directory.path().join("fake.sock");

    let fake = fake_host(&endpoint, |mut stream| {
        let mut reader = BufReader::new(stream.try_clone().expect("clone the fake stream"));
        let message = arkts_lsp::server::read_message(&mut reader)
            .expect("fake host read")
            .expect("a client frame");
        let Message::Request(request) = message else {
            panic!("expected initialize, got {message:?}");
        };
        assert_eq!(request.method, "initialize");
        assert_eq!(
            request
                .params
                .pointer("/initializationOptions/hapx/discovery"),
            Some(&json!({
                // The command line pins every field it names; it also wins
                // over the client's `mode`, and the client's `maxProjects`
                // would only survive where the command line is silent.
                "mode": "explicit",
                "scanDepth": 3,
                "maxProjects": 5
            })),
            "the bridge must translate its discovery options into the host session"
        );
        Message::Response(Response::new_ok(request.id, hapx_initialize_result()))
            .write(&mut stream)
            .expect("fake host write");
        stream.flush().expect("fake host flush");
        // Echo EOF from the bridge back to the caller.
        let mut sink = [0u8; 8];
        let _ = stream.read(&mut sink);
    });

    let endpoint_flag = format!("unix:{}", endpoint.display());
    let mut bridge = Bridge::spawn(
        &home,
        &runtime,
        &[
            "--endpoint",
            &endpoint_flag,
            "--discovery",
            "explicit",
            "--scan-depth",
            "3",
            "--max-projects",
            "5",
        ],
    );
    bridge.send(&Message::Request(Request::new(
        RequestId::from(1),
        "initialize".to_owned(),
        json!({
            "capabilities": {},
            "initializationOptions": {
                "hapx": { "discovery": { "mode": "auto", "maxProjects": 9 } }
            }
        }),
    )));
    assert_initialize_response(&bridge.recv_response(1));
    bridge.close_stdin();
    let (code, stderr, _) = bridge.wait();
    assert_eq!(code, 0, "a client EOF is a clean bridge exit: {stderr}");
    fake.join().expect("the fake host finished");
}

/// The bridge's CLI `--lang` is written into the client's initialize options
/// and the shared host reads it. The static-only empty array dimension is
/// therefore diagnosed, even though the client sent a conflicting `arkts`
/// option: the host command line wins.
#[test]
fn a_static_ets_bridge_mode_reaches_the_shared_host_parser() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    fs::create_dir_all(&home).unwrap();
    let project = directory.path().join("static-project");
    fs::create_dir_all(project.join("entry/src/main/ets")).unwrap();
    // `/tmp` is a symlink on macOS; use the canonical root for both the
    // workspace and the opened file so the source root matches the document.
    let project = project.canonicalize().unwrap();
    let source = project.join("entry/src/main/ets");
    fs::write(
        project.join("build-profile.json5"),
        "{ modules: [{ name: 'entry', srcPath: './entry', targets: [{ name: 'default' }] }] }\n",
    )
    .unwrap();
    let page = source.join("Page.ets");
    let text = "let values: int[] = new int[];\n";
    fs::write(&page, text).unwrap();

    let host = Running::start(&runtime);
    let mut bridge = Bridge::spawn(&home, &runtime, &["--lang", "ets-static"]);
    let root_uri = arkts_lsp::text::path_to_uri(&project);
    bridge.send(&Message::Request(Request::new(
        RequestId::from(1),
        "initialize".to_owned(),
        json!({
            "capabilities": { "workspace": { "workspaceFolders": true } },
            "workspaceFolders": [{ "uri": root_uri, "name": "static" }],
            "initializationOptions": { "hapx": { "languageMode": "arkts" } }
        }),
    )));
    assert_initialize_response(&bridge.recv_response(1));
    bridge.send(&initialized());

    let page_uri = arkts_lsp::text::path_to_uri(&page);
    bridge.send(&Message::Notification(Notification::new(
        "textDocument/didOpen".to_owned(),
        json!({
            "textDocument": {
                "uri": page_uri,
                "languageId": "ets",
                "version": 1,
                "text": text,
            }
        }),
    )));
    bridge.send(&Message::Request(Request::new(
        RequestId::from(3),
        "textDocument/diagnostic".to_owned(),
        json!({ "textDocument": { "uri": page_uri } }),
    )));
    let report = bridge.recv_response(3);
    let result = report
        .response_result
        .expect("the shared host answered the diagnostic request");
    let items = result
        .get("items")
        .and_then(Value::as_array)
        .expect("a full diagnostic report has items");
    assert!(
        items.iter().any(
            |item| item.get("message").and_then(Value::as_str).is_some_and(
                |message| message.contains("Expression to initialize array element is missing")
            )
        ),
        "the static grammar must report the empty array dimension: {result}"
    );

    bridge.send(&shutdown());
    assert_eq!(
        bridge.recv_response(2).response_result.ok(),
        Some(Value::Null)
    );
    bridge.send(&exit());
    let (code, stderr, _) = bridge.wait();
    assert_eq!(code, 0, "{stderr}");
    host.finish();
}

#[test]
fn the_bridge_uses_the_lsp_host_user_configuration_endpoint() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    let config = home.join("config");
    fs::create_dir_all(&config).unwrap();
    let endpoint = directory.path().join("configured.sock");
    fs::write(
        config.join("config.toml"),
        format!(
            "schema_version = 1\n\n[lsp_host]\nendpoint = \"unix:{}\"\n",
            endpoint.display()
        ),
    )
    .unwrap();

    let fake = fake_host(&endpoint, |mut stream| {
        let mut reader = BufReader::new(stream.try_clone().expect("clone the fake stream"));
        let message = arkts_lsp::server::read_message(&mut reader)
            .expect("fake host read")
            .expect("initialize");
        let Message::Request(request) = message else {
            panic!("expected initialize, got {message:?}");
        };
        Message::Response(Response::new_ok(request.id, hapx_initialize_result()))
            .write(&mut stream)
            .expect("fake host write");
        stream.flush().expect("fake host flush");
        let mut sink = [0u8; 8];
        let _ = stream.read(&mut sink);
    });

    // No --endpoint/--transport: the bridge must resolve the same
    // `[lsp_host]` configuration `hapx serve lsp-host` reads.
    let mut bridge = Bridge::spawn(&home, &runtime, &[]);
    bridge.send(&initialize(json!({})));
    assert_initialize_response(&bridge.recv_response(1));
    bridge.close_stdin();
    let (code, stderr, _) = bridge.wait();
    assert_eq!(code, 0, "{stderr}");
    fake.join().expect("the fake host finished");
}

#[test]
fn a_transport_that_disagrees_with_the_endpoint_is_a_usage_error() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    fs::create_dir_all(&home).unwrap();
    let endpoint = directory.path().join("some.sock");
    let endpoint_flag = format!("unix:{}", endpoint.display());

    let bridge = Bridge::spawn(
        &home,
        &runtime,
        &["--transport", "tcp", "--endpoint", &endpoint_flag],
    );
    let (code, stderr, messages) = bridge.wait();
    assert_eq!(
        code, 2,
        "the shared bridge reuses the host's conflict rule: {stderr}"
    );
    assert!(messages.is_empty());
    assert!(stderr.contains("disagrees"), "{stderr}");
}

#[test]
fn standalone_only_options_are_refused_instead_of_silently_ignored() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    fs::create_dir_all(&home).unwrap();

    let bridge = Bridge::spawn(&home, &runtime, &["--project-path", "/tmp/project"]);
    let (code, stderr, messages) = bridge.wait();
    assert_eq!(code, 2, "a usage error exits 2: {stderr}");
    assert!(messages.is_empty(), "usage errors must not write stdout");
    assert!(stderr.contains("--project-path"), "{stderr}");
    assert!(
        stderr.contains("refused instead of being silently ignored"),
        "{stderr}"
    );
    assert!(
        stderr.contains("workspaceFolders/rootUri"),
        "the message points at the shared host's workspace source: {stderr}"
    );

    let bridge = Bridge::spawn(&home, &runtime, &["--max-memory-bytes", "16777216"]);
    let (code, stderr, messages) = bridge.wait();
    assert_eq!(code, 2, "the host-owned memory budget is refused: {stderr}");
    assert!(messages.is_empty(), "usage errors must not write stdout");
    assert!(stderr.contains("--max-memory-bytes"), "{stderr}");
    assert!(
        stderr.contains("max_memory_bytes"),
        "the diagnosis names the host configuration key: {stderr}"
    );

    // `--shared` is the native preview's transport: without the explicit
    // opt-in clap refuses before any endpoint is touched.
    let child = Command::new(env!("CARGO_BIN_EXE_hapx"))
        .current_dir(&home)
        .env("NO_COLOR", "1")
        .env("HAPX_HOME", &home)
        .env("HAPX_RUNTIME_DIR", &runtime)
        .args(["serve", "lsp", "--shared"])
        .stdin(Stdio::null())
        .output()
        .expect("hapx runs");
    assert_eq!(child.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&child.stderr);
    assert!(stderr.contains("--experimental"), "{stderr}");
    assert!(child.stdout.is_empty());
    assert!(
        !runtime.join(IPC_SOCKET_FILE).exists(),
        "a usage error must not create an endpoint"
    );
}

// ---------------------------------------------------------------------------
// Failure paths: missing host, refused, incompatible, disconnect.
// ---------------------------------------------------------------------------

#[test]
fn a_missing_host_is_a_diagnosis_and_a_start_command_with_exit_one() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    fs::create_dir_all(&home).unwrap();

    let bridge = Bridge::spawn(&home, &runtime, &[]);
    let (code, stderr, messages) = bridge.wait();
    assert_eq!(code, 1, "a missing host is a runtime failure: {stderr}");
    assert!(
        messages.is_empty(),
        "the bridge must not write non-LSP stdout"
    );
    assert!(
        stderr.contains("no lsp-host accepted a connection"),
        "{stderr}"
    );
    assert!(stderr.contains("hapx serve lsp-host"), "{stderr}");
    assert!(
        stderr.contains("never falls back to a standalone server"),
        "{stderr}"
    );
    assert!(
        !runtime.join(IPC_SOCKET_FILE).exists(),
        "the bridge never starts a host of its own"
    );
}

#[test]
fn a_stale_socket_is_reported_as_refused_with_the_exact_start_command() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    fs::create_dir_all(&home).unwrap();
    let stale = directory.path().join("stale.sock");
    // Bind and drop: the socket file remains but nothing accepts on it.
    drop(UnixListener::bind(&stale).expect("stale socket binds"));
    let endpoint = format!("unix:{}", stale.display());

    let bridge = Bridge::spawn(&home, &runtime, &["--endpoint", &endpoint]);
    let (code, stderr, messages) = bridge.wait();
    assert_eq!(code, 1, "{stderr}");
    assert!(messages.is_empty());
    assert!(
        stderr.contains("Connection refused") || stderr.contains("connection refused"),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("hapx serve lsp-host --endpoint {endpoint}")),
        "the diagnosis carries the command that binds the requested endpoint: {stderr}"
    );
}

#[test]
fn an_endpoint_that_does_not_speak_standard_lsp_is_a_clear_diagnosis() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    fs::create_dir_all(&home).unwrap();
    let endpoint = directory.path().join("garbage.sock");

    let fake = fake_host(&endpoint, |mut stream| {
        stream
            .write_all(b"Content-Length: 5\r\n\r\nhello")
            .expect("fake host writes");
        stream.flush().expect("fake host flush");
    });
    let endpoint_flag = format!("unix:{}", endpoint.display());
    let bridge = Bridge::spawn(&home, &runtime, &["--endpoint", &endpoint_flag]);
    let (code, stderr, messages) = bridge.wait();
    assert_eq!(code, 1, "{stderr}");
    assert!(
        messages.is_empty(),
        "an incompatible endpoint writes no stdout"
    );
    assert!(
        stderr.contains("not a compatible hapx lsp-host"),
        "{stderr}"
    );
    assert!(stderr.contains("hapx serve lsp-host"), "{stderr}");
    fake.join().expect("the fake host finished");
}

#[test]
fn a_host_disconnect_ends_the_bridge_without_replay_and_allows_a_new_session() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    fs::create_dir_all(&home).unwrap();
    let socket = runtime.join(IPC_SOCKET_FILE);

    let host = Running::start(&runtime);
    let mut bridge = Bridge::spawn(&home, &runtime, &[]);
    bridge.send(&initialize(json!({})));
    assert_initialize_response(&bridge.recv_response(1));

    host.finish();
    let (code, stderr, messages) = bridge.wait();
    assert_eq!(code, 1, "a host disconnect is a runtime failure: {stderr}");
    assert!(
        messages
            .iter()
            .all(|message| !matches!(message, Message::Request(_))),
        "the bridge must not replay or invent requests after a disconnect: {messages:?}"
    );
    assert!(stderr.contains("does not reconnect or replay"), "{stderr}");
    assert!(stderr.contains("hapx serve lsp-host"), "{stderr}");
    assert!(!socket.exists(), "the stopped host cleaned its socket up");

    // The client can start a fresh bridge against a restarted host and
    // initialize a new session; nothing is replayed from the old one.
    let host = Running::start(&runtime);
    let mut bridge = Bridge::spawn(&home, &runtime, &[]);
    bridge.send(&initialize(json!({})));
    assert_initialize_response(&bridge.recv_response(1));
    bridge.send(&shutdown());
    assert_eq!(
        bridge.recv_response(2).response_result.ok(),
        Some(Value::Null)
    );
    bridge.send(&exit());
    let (code, stderr, _) = bridge.wait();
    assert_eq!(code, 0, "{stderr}");
    host.finish();
}

// ---------------------------------------------------------------------------
// Framing and backpressure.
// ---------------------------------------------------------------------------

#[test]
fn a_large_burst_and_split_frames_survive_the_bridge_in_order() {
    const MESSAGES: usize = 24;
    const PAYLOAD: usize = 96 * 1024;

    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    fs::create_dir_all(&home).unwrap();
    let endpoint = directory.path().join("burst.sock");

    let fake = fake_host(&endpoint, |mut stream| {
        let mut reader = BufReader::new(stream.try_clone().expect("clone the fake stream"));
        let message = arkts_lsp::server::read_message(&mut reader)
            .expect("fake host read")
            .expect("initialize");
        let Message::Request(request) = message else {
            panic!("expected initialize, got {message:?}");
        };
        Message::Response(Response::new_ok(request.id, hapx_initialize_result()))
            .write(&mut stream)
            .expect("fake host write");
        stream.flush().expect("fake host flush");

        for index in 0..MESSAGES {
            let body = serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "method": "window/logMessage",
                "params": {
                    "type": 3,
                    "message": format!("{index:04}:{}", "x".repeat(PAYLOAD))
                }
            }))
            .expect("serialise the burst");
            write!(stream, "Content-Length: {}\r\n\r\n", body.len()).expect("burst header");
            // Split the body across writes: the bridge's bounded frame reader
            // must join both halves instead of assuming one read per frame.
            let (head, tail) = body.split_at(body.len() / 2);
            stream.write_all(head).expect("burst head");
            stream.flush().expect("burst flush");
            thread::sleep(Duration::from_millis(1));
            stream.write_all(tail).expect("burst tail");
            stream.flush().expect("burst flush");
        }
        // Close: the bridge must report the host disconnect rather than hang.
    });
    let endpoint_flag = format!("unix:{}", endpoint.display());
    let mut bridge = Bridge::spawn(&home, &runtime, &["--endpoint", &endpoint_flag]);
    bridge.send(&initialize(json!({})));
    assert_initialize_response(&bridge.recv_response(1));

    for index in 0..MESSAGES {
        let Message::Notification(notification) = bridge.recv() else {
            panic!("expected the burst notification {index}");
        };
        assert_eq!(notification.method, "window/logMessage");
        let message = notification.params["message"]
            .as_str()
            .expect("a burst message");
        assert!(
            message.starts_with(&format!("{index:04}:")),
            "frames arrived out of order at {index}: {}",
            &message[..8.min(message.len())]
        );
        assert_eq!(message.len(), 5 + PAYLOAD);
    }

    let (code, stderr, messages) = bridge.wait();
    assert_eq!(code, 1, "the closed host ends the bridge: {stderr}");
    assert!(
        messages.is_empty(),
        "no extra frames after the burst: {messages:?}"
    );
    assert!(stderr.contains("does not reconnect or replay"), "{stderr}");
    fake.join().expect("the fake host finished");
}

#[test]
fn help_lists_the_shared_options_without_touching_the_runtime() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    let output = Command::new(env!("CARGO_BIN_EXE_hapx"))
        .current_dir(directory.path())
        .env("NO_COLOR", "1")
        .env("HAPX_HOME", &home)
        .env("HAPX_RUNTIME_DIR", &runtime)
        .args(["serve", "lsp", "--help"])
        .output()
        .expect("hapx runs");
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    for flag in ["--shared", "--transport", "--endpoint", "--experimental"] {
        assert!(stdout.contains(flag), "help is missing {flag}: {stdout}");
    }
    assert!(stdout.contains("--shared"), "{stdout}");
    assert!(
        !runtime.exists(),
        "help must not create the runtime directory"
    );
}
