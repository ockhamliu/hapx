// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Windows named-pipe runtime tests for the user-global `lsp-host`.
//!
//! These tests bind real pipe instances under a temporary runtime directory,
//! speak the production LSP `Content-Length` framing and join the real accept
//! loop. They are gated with `cfg(windows)` rather than `#[ignore]`: on a
//! Windows host they are part of `cargo test`, and on every other host the
//! module does not exist. They cannot run on macOS/Linux, so they are not
//! evidence of Windows runtime acceptance until a Windows host executes them.
#![cfg(windows)]

use std::{
    fs,
    io::{BufReader, Write},
    path::Path,
    process,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use hapx::lsp::host::{
    DISCOVERY_FILE, Endpoint, HostOptions, HostReport, HostServer, LOCK_FILE, ShutdownReason,
    pipe_name_for_user, read_discovery,
};
use lsp_server::{Message, Notification, Request, RequestId};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(10);
const PIPE_BUSY: i32 = 231;

fn options() -> HostOptions {
    HostOptions {
        shutdown_timeout: Duration::from_secs(2),
        idle_timeout: None,
        verbose: false,
        watch_interrupt: false,
        budget: hapx::lsp::host::HostBudget::default(),
    }
}

/// A pipe name unique to this test process and case, so parallel tests cannot
/// collide without changing the production naming rule.
fn pipe_name(label: &str) -> String {
    pipe_name_for_user(&format!("test-{}-{label}", process::id())).expect("test pipe name")
}

struct Running {
    stop: Arc<AtomicBool>,
    result: mpsc::Receiver<anyhow::Result<HostReport>>,
    handle: JoinHandle<()>,
}

impl Running {
    fn start(runtime: &Path, endpoint: Endpoint, options: HostOptions) -> Self {
        let server = HostServer::start(endpoint, runtime, options).expect("host starts");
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
        self.wait()
    }

    fn wait(self) -> HostReport {
        let Self { result, handle, .. } = self;
        let report = result
            .recv_timeout(WAIT)
            .expect("the host stopped within the test budget")
            .expect("the host run succeeded");
        handle.join().expect("the host thread joined");
        report
    }
}

enum Incoming {
    Message(Message),
    Closed,
    Failed(std::io::Error),
}

/// Open one pipe instance, retrying while every backlog instance is busy.
fn open_pipe(name: &str) -> fs::File {
    let deadline = Instant::now() + WAIT;
    loop {
        match fs::OpenOptions::new().read(true).write(true).open(name) {
            Ok(file) => return file,
            Err(error) if error.raw_os_error() == Some(PIPE_BUSY) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("cannot connect to {name}: {error}"),
        }
    }
}

/// One LSP client over a named-pipe handle.
///
/// The reader lives on its own thread so every wait has the test budget: a
/// `File` read on a pipe cannot carry a timeout. That keeps a missing server
/// close a bounded failure instead of a hung suite.
///
/// It reads only after `recv` asks for the next message. Windows serializes
/// synchronous I/O on one pipe object, so leaving a blocking read outstanding
/// would also block the client's writes.
struct Client {
    writer: fs::File,
    read_next: mpsc::Sender<()>,
    incoming: mpsc::Receiver<Incoming>,
    reader: Option<JoinHandle<()>>,
}

impl Client {
    fn connect(name: &str) -> Self {
        let file = open_pipe(name);
        let writer = file.try_clone().expect("clone the pipe client handle");
        let (read_next, next) = mpsc::channel();
        let (sender, incoming) = mpsc::channel();
        let reader = thread::spawn(move || {
            let mut reader = BufReader::new(file);
            while next.recv().is_ok() {
                match arkts_lsp::server::read_message(&mut reader) {
                    Ok(Some(message)) => {
                        if sender.send(Incoming::Message(message)).is_err() {
                            return;
                        }
                    }
                    Ok(None) => {
                        let _ = sender.send(Incoming::Closed);
                        return;
                    }
                    Err(error) => {
                        let _ = sender.send(Incoming::Failed(error));
                        return;
                    }
                }
            }
        });
        Self {
            writer,
            read_next,
            incoming,
            reader: Some(reader),
        }
    }

    fn send(&mut self, message: &Message) {
        message.write(&mut &self.writer).expect("client write");
    }

    fn send_raw(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).expect("raw client write");
        self.writer.flush().expect("raw client flush");
    }

    fn recv(&mut self) -> Message {
        let _ = self.read_next.send(());
        match self
            .incoming
            .recv_timeout(WAIT)
            .expect("the server answered within the test budget")
        {
            Incoming::Message(message) => message,
            Incoming::Closed => panic!("the server closed instead of answering"),
            Incoming::Failed(error) => panic!("the server connection failed: {error}"),
        }
    }

    fn assert_closed(&mut self) {
        let _ = self.read_next.send(());
        match self
            .incoming
            .recv_timeout(WAIT)
            .expect("the server closed the connection within the test budget")
        {
            Incoming::Closed | Incoming::Failed(_) => {}
            Incoming::Message(message) => {
                panic!("expected the connection to close, got {message:?}")
            }
        }
        if let Some(reader) = self.reader.take() {
            reader.join().expect("the pipe reader joined");
        }
    }
}

fn initialize(id: i32) -> Message {
    Message::Request(Request::new(
        RequestId::from(id),
        "initialize".to_owned(),
        json!({ "capabilities": {} }),
    ))
}

fn shutdown(id: i32) -> Message {
    Message::Request(Request::new(
        RequestId::from(id),
        "shutdown".to_owned(),
        Value::Null,
    ))
}

fn exit() -> Message {
    Message::Notification(Notification::new("exit".to_owned(), Value::Null))
}

fn assert_initialized(message: &Message) {
    let Message::Response(response) = message else {
        panic!("expected an initialize response, got {message:?}");
    };
    let result = response
        .response_result
        .as_ref()
        .expect("initialize result");
    assert_eq!(result["serverInfo"]["name"], "hapx-lsp-host");
    let capabilities = &result["capabilities"];
    assert_eq!(capabilities["positionEncoding"], "utf-16");
    assert_eq!(capabilities["textDocumentSync"]["openClose"], true);
    assert_eq!(capabilities["textDocumentSync"]["change"], 2);
    assert_eq!(capabilities["definitionProvider"], true);
    assert_eq!(capabilities["workspaceSymbolProvider"], true);
    assert_eq!(
        capabilities["experimental"]["hapx"]["host"],
        "hapx-lsp-host"
    );
}

fn initialize_client(client: &mut Client) {
    client.send(&initialize(1));
    assert_initialized(&client.recv());
}

fn finish_client(client: &mut Client, shutdown_id: i32) {
    client.send(&shutdown(shutdown_id));
    let Message::Response(response) = client.recv() else {
        panic!("expected a shutdown response");
    };
    assert_eq!(response.response_result.ok(), Some(Value::Null));
    client.send(&exit());
    client.assert_closed();
}

#[test]
fn the_named_pipe_host_serves_multiple_clients_and_cleans_up() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = directory.path().join("runtime");
    let pipe = pipe_name("multi");
    let host = Running::start(&runtime, Endpoint::Pipe(pipe.clone()), options());

    let discovery = read_discovery(&runtime)
        .expect("discovery reads")
        .expect("the pipe host published a discovery record");
    assert_eq!(discovery.pid, process::id());
    assert_eq!(discovery.endpoint, format!("pipe:{pipe}"));
    assert_eq!(discovery.transport, "ipc");

    let mut first = Client::connect(&pipe);
    let mut second = Client::connect(&pipe);
    initialize_client(&mut first);
    initialize_client(&mut second);

    first.send(&Message::Request(Request::new(
        RequestId::from(7),
        "textDocument/hover".to_owned(),
        json!({}),
    )));
    let Message::Response(response) = first.recv() else {
        panic!("expected an error response");
    };
    let error = response
        .response_result
        .expect_err("the request is not implemented");
    assert_eq!(error.code, lsp_server::ErrorCode::MethodNotFound as i32);
    assert!(
        error
            .message
            .contains("does not serve `textDocument/hover`"),
        "{}",
        error.message
    );

    finish_client(&mut first, 2);
    finish_client(&mut second, 2);

    // A client leaving is not a host shutdown: a third connection still works.
    let mut third = Client::connect(&pipe);
    initialize_client(&mut third);
    finish_client(&mut third, 2);

    let report = host.finish();
    assert_eq!(report.connections, 3);
    assert_eq!(report.reason, ShutdownReason::Stopped);
    assert_eq!(
        read_discovery(&runtime).unwrap(),
        None,
        "a clean shutdown removes the discovery record"
    );
    assert!(
        runtime.join(LOCK_FILE).exists(),
        "the lock file is a stable inode and is never deleted"
    );

    // A pipe instance disappears with its owner; after the host stopped no
    // instance accepts this name any more.
    let error = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&pipe)
        .expect_err("the stopped host leaves no live pipe");
    assert_eq!(
        error.raw_os_error(),
        Some(2),
        "the pipe name is absent after cleanup: {error}"
    );

    // The lock and name are usable again after the host dropped.
    let restarted = HostServer::start(Endpoint::Pipe(pipe), &runtime, options())
        .expect("the pipe name and lock are reusable after cleanup");
    drop(restarted);
}

#[test]
fn an_abandoned_client_does_not_stop_the_host() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = directory.path().join("runtime");
    let pipe = pipe_name("abandoned");
    let host = Running::start(&runtime, Endpoint::Pipe(pipe.clone()), options());

    // A same-user client can connect and close before the server's
    // `ConnectNamedPipe` observes it; Win32 reports that instance as
    // `ERROR_NO_DATA`. One such client must never shut the shared host down.
    for _ in 0..8 {
        let file = open_pipe(&pipe);
        drop(file);
    }

    // A real client still initializes and completes a session afterwards.
    let mut client = Client::connect(&pipe);
    initialize_client(&mut client);
    finish_client(&mut client, 2);

    let report = host.finish();
    assert_eq!(report.reason, ShutdownReason::Stopped);
    assert!(
        report.connections >= 1,
        "the host accepted the real client after the abandoned ones"
    );
}

#[test]
fn a_request_before_initialize_is_refused_and_closed_over_the_pipe() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = directory.path().join("runtime");
    let pipe = pipe_name("pre-init");
    let host = Running::start(&runtime, Endpoint::Pipe(pipe.clone()), options());
    let mut client = Client::connect(&pipe);

    client.send(&shutdown(1));
    let Message::Response(response) = client.recv() else {
        panic!("expected a framed error");
    };
    let error = response
        .response_result
        .expect_err("a server-not-initialized error");
    assert_eq!(
        error.code,
        lsp_server::ErrorCode::ServerNotInitialized as i32
    );
    client.assert_closed();

    let report = host.finish();
    assert_eq!(report.connections, 1);
}

#[test]
fn malformed_frames_close_only_their_pipe_connection() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = directory.path().join("runtime");
    let pipe = pipe_name("frames");
    let host = Running::start(&runtime, Endpoint::Pipe(pipe.clone()), options());

    let cases: &[&[u8]] = &[
        b"Content-Length: nope\r\n\r\n",
        b"X-Test: yes\r\n\r\n",
        b"Content-Length: 999999999999\r\n\r\n",
        b"Content-Length: 4\r\n\r\nnope",
    ];
    for bytes in cases {
        let mut broken = Client::connect(&pipe);
        broken.send_raw(bytes);
        broken.assert_closed();

        let mut good = Client::connect(&pipe);
        initialize_client(&mut good);
        finish_client(&mut good, 2);
    }

    let report = host.finish();
    assert_eq!(report.connections, 2 * cases.len() as u64);
}

#[test]
fn a_second_host_on_the_same_pipe_name_is_refused_without_disturbing_the_first() {
    let directory = tempfile::tempdir().unwrap();
    let runtime_a = directory.path().join("runtime-a");
    let runtime_b = directory.path().join("runtime-b");
    let pipe = pipe_name("occupied");
    let host = Running::start(&runtime_a, Endpoint::Pipe(pipe.clone()), options());

    let error = HostServer::start(Endpoint::Pipe(pipe.clone()), &runtime_b, options())
        .err()
        .expect("a live pipe name is refused even from another runtime");
    assert!(error.to_string().contains("already accepting"), "{error}");

    let mut client = Client::connect(&pipe);
    initialize_client(&mut client);
    finish_client(&mut client, 2);

    let report = host.finish();
    assert_eq!(report.connections, 1);
    let restarted = HostServer::start(Endpoint::Pipe(pipe), &runtime_b, options())
        .expect("the pipe name is free after the first host stops");
    drop(restarted);
}

#[test]
fn a_silent_pipe_client_is_closed_within_the_shutdown_budget() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = directory.path().join("runtime");
    let pipe = pipe_name("silent");
    let host = Running::start(
        &runtime,
        Endpoint::Pipe(pipe.clone()),
        HostOptions {
            shutdown_timeout: Duration::from_millis(200),
            ..options()
        },
    );
    let mut client = Client::connect(&pipe);
    initialize_client(&mut client);

    let started = Instant::now();
    let report = host.finish();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(report.reason, ShutdownReason::Stopped);
    client.assert_closed();
}

#[test]
fn the_idle_timeout_stops_a_named_pipe_host_after_the_first_client_leaves() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = directory.path().join("runtime");
    let pipe = pipe_name("idle");
    let host = Running::start(
        &runtime,
        Endpoint::Pipe(pipe.clone()),
        HostOptions {
            idle_timeout: Some(Duration::from_millis(150)),
            ..options()
        },
    );

    // No client has connected yet: the idle clock must not have started.
    thread::sleep(Duration::from_millis(300));
    let mut client = Client::connect(&pipe);
    initialize_client(&mut client);
    finish_client(&mut client, 2);

    let report = host.wait();
    assert_eq!(report.reason, ShutdownReason::Idle);
    assert_eq!(report.connections, 1);
}

#[test]
fn the_discovery_record_names_the_pipe_endpoint() {
    let directory = tempfile::tempdir().unwrap();
    let runtime = directory.path().join("runtime");
    let pipe = pipe_name("discovery");
    let host = Running::start(&runtime, Endpoint::Pipe(pipe.clone()), options());

    let record = read_discovery(&runtime).unwrap().unwrap();
    assert_eq!(record.endpoint, format!("pipe:{pipe}"));
    assert_eq!(record.transport, "ipc");
    // The record is a normal file under the user runtime even on Windows.
    assert!(runtime.join(DISCOVERY_FILE).is_file());

    let report = host.finish();
    assert_eq!(report.connections, 0);
}
