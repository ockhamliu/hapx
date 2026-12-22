// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Hermetic transport tests for the user-global `lsp-host`.
//!
//! Every test binds a real Unix socket or loopback TCP port under a temporary
//! runtime directory, talks the real LSP `Content-Length` framing and joins the
//! real accept loop. Nothing here touches the developer's runtime directory,
//! the network or a toolchain, and every wait is bounded so a missing shutdown
//! fails the test instead of hanging it.
#![cfg(unix)]

use std::{
    fs,
    io::{BufReader, Write},
    net::{TcpListener, TcpStream},
    os::unix::{
        fs::{PermissionsExt as _, symlink},
        net::{UnixListener, UnixStream},
    },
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
    DISCOVERY_FILE, Discovery, Endpoint, HostOptions, HostReport, HostServer, IPC_SOCKET_FILE,
    LOCK_FILE, ShutdownReason, read_discovery,
};
use lsp_server::{Message, Notification, Request, RequestId};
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
    fn start(runtime: &Path, endpoint: Endpoint, options: HostOptions) -> Self {
        let server = HostServer::start(endpoint, runtime, options).expect("host starts");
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

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Client {
    fn connect(path: &Path) -> Self {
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

    fn send_raw(&mut self, bytes: &[u8]) {
        self.writer.write_all(bytes).expect("raw client write");
        self.writer.flush().expect("raw client flush");
    }

    fn recv(&mut self) -> Message {
        arkts_lsp::server::read_message(&mut self.reader)
            .expect("client read")
            .expect("a server message")
    }

    fn assert_closed(&mut self) {
        match arkts_lsp::server::read_message(&mut self.reader) {
            Ok(None) => {}
            Ok(Some(message)) => panic!("expected the connection to close, got {message:?}"),
            // A read timeout means the server kept the connection open. Treating
            // it as "closed" would let a first-frame regression pass after two
            // 10-second waits instead of failing.
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                panic!("the server kept the connection open instead of closing it: {error}")
            }
            Err(_) => {}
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
    assert!(result["serverInfo"]["version"].is_string());
    let capabilities = &result["capabilities"];
    assert_eq!(capabilities["positionEncoding"], "utf-16");
    assert_eq!(capabilities["textDocumentSync"]["openClose"], true);
    assert_eq!(capabilities["textDocumentSync"]["change"], 2);
    assert_eq!(capabilities["workspaceSymbolProvider"], true);
    assert_eq!(capabilities["definitionProvider"], true);
    assert_eq!(capabilities["diagnosticProvider"]["identifier"], "hapx");
    assert_eq!(
        capabilities["workspace"]["workspaceFolders"]["supported"],
        true
    );
    assert!(
        capabilities["workspace"].get("fileOperations").is_none(),
        "the shared host serves no file operations; the stdio server owns \
         workspace/willRenameFiles"
    );
    assert_eq!(
        capabilities["experimental"]["hapx"]["maturity"],
        "technical-preview"
    );
    assert_eq!(capabilities["experimental"]["hapx"]["native"], true);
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

fn mode(path: &Path) -> u32 {
    fs::metadata(path)
        .expect("path exists")
        .permissions()
        .mode()
        & 0o777
}

#[test]
fn the_host_serves_multiple_clients_and_cleans_up_its_endpoint() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(
        &runtime,
        Endpoint::Unix(runtime.join(IPC_SOCKET_FILE)),
        options(),
    );
    let socket = runtime.join(IPC_SOCKET_FILE);

    assert!(socket.exists(), "the host bound its socket");
    assert_eq!(mode(&runtime), 0o700, "the runtime directory is private");
    assert_eq!(mode(&socket), 0o600, "the socket is owner-only");
    let discovery = read_discovery(&runtime)
        .expect("discovery reads")
        .expect("the host published a discovery record");
    assert_eq!(discovery.pid, process::id());
    assert_eq!(discovery.endpoint, host.endpoint.canonical().unwrap());
    assert_eq!(mode(&runtime.join(DISCOVERY_FILE)), 0o600);

    let mut first = Client::connect(&socket);
    let mut second = Client::connect(&socket);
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
    let mut third = Client::connect(&socket);
    initialize_client(&mut third);
    finish_client(&mut third, 2);

    let report = host.finish();
    assert_eq!(report.connections, 3);
    assert_eq!(report.reason, ShutdownReason::Stopped);
    assert!(!socket.exists(), "a clean shutdown unlinks the socket");
    assert_eq!(
        read_discovery(&runtime).unwrap(),
        None,
        "a clean shutdown removes the discovery record"
    );
    assert!(
        runtime.join(LOCK_FILE).exists(),
        "the lock file is a stable inode and is never deleted"
    );

    // The lock and endpoint are usable again after the host dropped.
    let restarted = HostServer::start(
        Endpoint::Unix(runtime.join(IPC_SOCKET_FILE)),
        &runtime,
        options(),
    )
    .expect("the endpoint and lock are reusable after cleanup");
    drop(restarted);
}

#[test]
fn malformed_and_oversized_frames_close_only_their_connection() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(
        &runtime,
        Endpoint::Unix(runtime.join(IPC_SOCKET_FILE)),
        options(),
    );
    let socket = runtime.join(IPC_SOCKET_FILE);

    let cases: &[(&str, &[u8])] = &[
        ("non-numeric length", b"Content-Length: nope\r\n\r\n"),
        ("missing length", b"X-Test: yes\r\n\r\n"),
        (
            "oversized declaration",
            b"Content-Length: 999999999999\r\n\r\n",
        ),
        ("invalid JSON body", b"Content-Length: 4\r\n\r\nnope"),
    ];
    for (name, bytes) in cases {
        let mut broken = Client::connect(&socket);
        broken.send_raw(bytes);
        broken.assert_closed();

        // The host itself is unaffected: a well-behaved client still works.
        let mut good = Client::connect(&socket);
        initialize_client(&mut good);
        finish_client(&mut good, 2);
        assert!(
            socket.exists(),
            "{name}: the malformed client must not stop the listener"
        );
    }

    let report = host.finish();
    assert_eq!(report.connections, 2 * cases.len() as u64);
}

#[test]
fn a_request_before_initialize_is_refused_and_closed() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(
        &runtime,
        Endpoint::Unix(runtime.join(IPC_SOCKET_FILE)),
        options(),
    );
    let mut client = Client::connect(&runtime.join(IPC_SOCKET_FILE));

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
fn a_notification_or_response_before_initialize_closes_the_connection() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(
        &runtime,
        Endpoint::Unix(runtime.join(IPC_SOCKET_FILE)),
        options(),
    );
    let socket = runtime.join(IPC_SOCKET_FILE);

    // A first-frame `initialized` notification has no request id, so the only
    // protocol-correct answer is to close. It must not be ignored and followed
    // by a successful `initialize`.
    let mut notification = Client::connect(&socket);
    notification.send(&Message::Notification(Notification::new(
        "initialized".to_owned(),
        json!({}),
    )));
    notification.assert_closed();

    let mut response = Client::connect(&socket);
    response.send(&Message::Response(lsp_server::Response::new_ok(
        RequestId::from(9),
        Value::Null,
    )));
    response.assert_closed();

    // The listener itself keeps serving well-behaved clients.
    let mut good = Client::connect(&socket);
    initialize_client(&mut good);
    finish_client(&mut good, 2);

    let report = host.finish();
    assert_eq!(report.connections, 3);
}

#[test]
fn the_same_endpoint_in_a_different_runtime_is_still_occupied() {
    let directory = short_tempdir();
    let runtime_a = directory.path().join("runtime-a");
    let runtime_b = directory.path().join("runtime-b");
    let endpoint = directory.path().join("shared.sock");
    let host = Running::start(&runtime_a, Endpoint::Unix(endpoint.clone()), options());

    // The startup lock is per runtime, so runtime B can take its lock; the
    // endpoint probe is what refuses to start a second listener there.
    let error = HostServer::start(Endpoint::Unix(endpoint.clone()), &runtime_b, options())
        .err()
        .expect("the live endpoint is refused even from another runtime");
    assert!(error.to_string().contains("already accepting"), "{error}");
    assert!(endpoint.exists(), "the live endpoint was not removed");
    UnixStream::connect(&endpoint).expect("the first host still owns the endpoint");

    let report = host.finish();
    // The endpoint probe above may have been accepted before the stop flag is
    // observed; either outcome still proves the first host owned the endpoint
    // and stopped cleanly.
    assert!(report.connections <= 1);
    let restarted = HostServer::start(Endpoint::Unix(endpoint.clone()), &runtime_b, options())
        .expect("the endpoint is free after the first host stops");
    drop(restarted);
}

#[test]
fn the_public_start_revalidates_platform_and_loopback() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");

    let error = HostServer::start(
        Endpoint::Tcp("0.0.0.0:0".parse().unwrap()),
        &runtime,
        options(),
    )
    .err()
    .expect("non-loopback TCP is refused before any side effect");
    assert!(error.to_string().contains("non-loopback"), "{error}");
    assert!(
        !runtime.exists(),
        "validation runs before the runtime is created"
    );

    let error = HostServer::start(
        Endpoint::Pipe(r"\\.\pipe\hapx".to_owned()),
        &runtime,
        options(),
    )
    .err()
    .expect("a named pipe is refused on Unix");
    assert!(
        error.to_string().contains("only available on Windows"),
        "{error}"
    );
    assert!(!runtime.exists());
}

#[test]
fn a_silent_client_is_closed_within_the_shutdown_budget() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(
        &runtime,
        Endpoint::Unix(runtime.join(IPC_SOCKET_FILE)),
        HostOptions {
            shutdown_timeout: Duration::from_millis(200),
            ..options()
        },
    );
    let mut client = Client::connect(&runtime.join(IPC_SOCKET_FILE));
    initialize_client(&mut client);

    let started = Instant::now();
    let report = host.finish();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(report.reason, ShutdownReason::Stopped);
    client.assert_closed();
    assert!(!runtime.join(IPC_SOCKET_FILE).exists());
}

#[test]
fn the_idle_timeout_starts_after_the_first_client_leaves() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let socket = runtime.join(IPC_SOCKET_FILE);
    let host = Running::start(
        &runtime,
        Endpoint::Unix(socket.clone()),
        HostOptions {
            idle_timeout: Some(Duration::from_millis(150)),
            ..options()
        },
    );

    // No client has connected yet: the idle clock must not have started.
    thread::sleep(Duration::from_millis(300));
    let mut client = Client::connect(&socket);
    initialize_client(&mut client);
    finish_client(&mut client, 2);

    let report = host.wait();
    assert_eq!(report.reason, ShutdownReason::Idle);
    assert_eq!(report.connections, 1);
    assert!(!socket.exists());
}

#[test]
fn loopback_tcp_uses_the_same_framing_and_publishes_its_ephemeral_port() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(
        &runtime,
        Endpoint::Tcp("127.0.0.1:0".parse().unwrap()),
        options(),
    );
    let Endpoint::Tcp(address) = host.endpoint.clone() else {
        panic!("expected a TCP endpoint, got {:?}", host.endpoint);
    };
    assert_ne!(address.port(), 0, "the bound port is resolved");
    assert!(address.ip().is_loopback());

    let discovery = read_discovery(&runtime)
        .expect("discovery reads")
        .expect("the TCP host publishes its endpoint");
    assert_eq!(discovery.endpoint, format!("tcp:{address}"));
    assert_eq!(discovery.transport, "tcp");

    let stream = TcpStream::connect(address).expect("connect to the loopback endpoint");
    stream
        .set_read_timeout(Some(WAIT))
        .expect("read timeout applies");
    let writer = stream.try_clone().expect("clone the TCP client");
    let mut reader = BufReader::new(stream);

    initialize(1)
        .write(&mut &writer)
        .expect("initialize over TCP");
    let response = arkts_lsp::server::read_message(&mut reader)
        .expect("read the TCP initialize response")
        .expect("a response frame");
    assert_initialized(&response);

    shutdown(2).write(&mut &writer).expect("shutdown over TCP");
    let response = arkts_lsp::server::read_message(&mut reader)
        .expect("read the TCP shutdown response")
        .expect("a response frame");
    let Message::Response(response) = response else {
        panic!("expected the shutdown response frame");
    };
    assert_eq!(response.id, RequestId::from(2));
    assert_eq!(response.response_result.ok(), Some(Value::Null));
    exit().write(&mut &writer).expect("exit over TCP");

    let report = host.finish();
    assert_eq!(report.connections, 1);
    assert_eq!(read_discovery(&runtime).unwrap(), None);
}

#[test]
fn a_second_host_on_the_same_runtime_is_refused() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(
        &runtime,
        Endpoint::Unix(runtime.join(IPC_SOCKET_FILE)),
        options(),
    );

    let error = HostServer::start(
        Endpoint::Unix(runtime.join("other.sock")),
        &runtime,
        options(),
    )
    .err()
    .expect("one host owns the user runtime");
    assert!(error.to_string().contains("already owns"), "{error}");

    let mut client = Client::connect(&runtime.join(IPC_SOCKET_FILE));
    initialize_client(&mut client);
    finish_client(&mut client, 2);

    host.finish();
}

#[test]
fn an_occupied_endpoint_is_an_error_and_never_a_fallback() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let occupied = directory.path().join("occupied.sock");
    let listener = UnixListener::bind(&occupied).expect("occupy the IPC path");

    let error = HostServer::start(Endpoint::Unix(occupied.clone()), &runtime, options())
        .err()
        .expect("an occupied endpoint is refused");
    assert!(error.to_string().contains("already accepting"), "{error}");
    let probe = UnixStream::connect(&occupied).expect("the foreign listener still owns the path");
    drop(probe);
    drop(listener);
    assert!(occupied.exists(), "the host never removed a live endpoint");
    assert_eq!(
        read_discovery(&runtime).unwrap(),
        None,
        "a failed start publishes nothing"
    );

    let tcp_listener = TcpListener::bind("127.0.0.1:0").expect("occupy a loopback port");
    let address = tcp_listener.local_addr().unwrap();
    let tcp_runtime = directory.path().join("tcp-runtime");
    let error = HostServer::start(Endpoint::Tcp(address), &tcp_runtime, options())
        .err()
        .expect("an occupied TCP port is refused");
    let message = format!("{error:#}");
    assert!(message.contains("cannot bind"), "{message}");
    assert_eq!(read_discovery(&tcp_runtime).unwrap(), None);
    drop(tcp_listener);
}

#[test]
fn a_stale_socket_and_discovery_record_are_replaced() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&runtime).unwrap();
    let socket = runtime.join(IPC_SOCKET_FILE);

    // A crashed host leaves the socket file and its record behind.
    let dead = UnixListener::bind(&socket).expect("create the stale socket");
    drop(dead);
    let stale = Discovery {
        schema: 1,
        endpoint: format!("unix:{}", socket.display()),
        transport: "ipc".to_owned(),
        pid: 1,
        version: "stale".to_owned(),
        started: 1,
    };
    fs::write(
        runtime.join(DISCOVERY_FILE),
        serde_json::to_vec(&stale).unwrap(),
    )
    .unwrap();

    let host = Running::start(&runtime, Endpoint::Unix(socket.clone()), options());
    let record = read_discovery(&runtime)
        .expect("discovery reads")
        .expect("the new host replaced the record");
    assert_ne!(record.pid, stale.pid);
    assert_eq!(record.version, env!("CARGO_PKG_VERSION"));

    let mut client = Client::connect(&socket);
    initialize_client(&mut client);
    finish_client(&mut client, 2);
    let report = host.finish();
    assert_eq!(report.connections, 1);
    assert!(!socket.exists());
}

#[test]
fn a_regular_file_at_the_socket_path_blocks_startup() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&runtime).unwrap();
    let socket = runtime.join(IPC_SOCKET_FILE);
    fs::write(&socket, b"not ours").unwrap();

    let error = HostServer::start(Endpoint::Unix(socket.clone()), &runtime, options())
        .err()
        .expect("a non-socket is never deleted");
    assert!(error.to_string().contains("not a socket"), "{error}");
    assert_eq!(fs::read(&socket).unwrap(), b"not ours");
}

#[test]
fn a_symlink_at_the_socket_path_blocks_startup() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    fs::create_dir_all(&runtime).unwrap();
    let target = runtime.join("target");
    fs::write(&target, b"target").unwrap();
    let socket = runtime.join(IPC_SOCKET_FILE);
    symlink(&target, &socket).unwrap();

    let error = HostServer::start(Endpoint::Unix(socket.clone()), &runtime, options())
        .err()
        .expect("a symlink is never followed or deleted");
    assert!(error.to_string().contains("symlink"), "{error}");
    assert!(socket.is_symlink());
    assert_eq!(fs::read(&target).unwrap(), b"target");
}

#[test]
fn the_shutdown_timeout_option_must_be_positive() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let error = HostServer::start(
        Endpoint::Unix(runtime.join(IPC_SOCKET_FILE)),
        &runtime,
        HostOptions {
            shutdown_timeout: Duration::ZERO,
            ..options()
        },
    )
    .err()
    .expect("a zero shutdown budget is refused");
    assert!(error.to_string().contains("positive"), "{error}");
}

#[test]
fn the_idle_timeout_option_must_be_positive() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let error = HostServer::start(
        Endpoint::Unix(runtime.join(IPC_SOCKET_FILE)),
        &runtime,
        HostOptions {
            idle_timeout: Some(Duration::ZERO),
            ..options()
        },
    )
    .err()
    .expect("a zero idle timeout is refused");
    assert!(error.to_string().contains("positive"), "{error}");
}

#[test]
fn stopping_with_a_silent_client_closes_connections_and_releases_the_endpoint() {
    let directory = short_tempdir();
    let runtime = directory.path().join("runtime");
    let host = Running::start(
        &runtime,
        Endpoint::Unix(runtime.join(IPC_SOCKET_FILE)),
        options(),
    );
    let socket = runtime.join(IPC_SOCKET_FILE);
    let mut client = Client::connect(&socket);
    // Initialize so the accept loop has certainly taken the connection: the
    // session and its shared-host state then have to be closed before the
    // endpoint can be released.
    initialize_client(&mut client);
    let started = Instant::now();
    let report = host.finish();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the shutdown stayed inside its budget"
    );
    assert_eq!(report.reason, ShutdownReason::Stopped);
    assert_eq!(report.connections, 1);
    assert!(
        report.shutdown_complete,
        "every connection thread ended inside the budget"
    );
    assert_eq!(report.sessions_released, 1);
    assert_eq!(report.inflight_snapshots, 0, "no abandoned snapshot lease");
    assert_eq!(report.inflight_snapshot_bytes, 0);
    assert!(!socket.exists(), "the host removed its own endpoint");
    assert_eq!(read_discovery(&runtime).unwrap(), None);
    assert!(
        runtime.join(LOCK_FILE).exists(),
        "the lock file is never deleted, only its lock released"
    );
    client.assert_closed();
    // The released lock and endpoint let the same runtime start again.
    let server = HostServer::start(
        Endpoint::Unix(socket),
        &runtime,
        HostOptions {
            shutdown_timeout: Duration::from_millis(200),
            ..options()
        },
    )
    .expect("the runtime is reusable after a clean stop");
    drop(server);
}
