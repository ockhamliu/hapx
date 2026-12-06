// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Process-level contract for `hapx serve lsp-host`.
//!
//! These tests drive the real binary: help is pure, usage errors exit `2`, and
//! a foreground host starts from the documented runtime/config directories,
//! answers an LSP `initialize` over its real endpoint and cleans the endpoint up
//! when it stops. Every wait is bounded; no test touches the developer's runtime
//! directory, a real toolchain or the network.
#![cfg(unix)]

use std::{
    fs,
    io::BufReader,
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    thread,
    time::{Duration, Instant},
};

use hapx::lsp::host::{Discovery, IPC_SOCKET_FILE, read_discovery};
use lsp_server::{Message, Notification, Request, RequestId};
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(15);

fn hapx(cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hapx"));
    command.current_dir(cwd).env("NO_COLOR", "1");
    command
}

fn directories(root: &Path) -> (PathBuf, PathBuf) {
    let home = root.join("home");
    let runtime = root.join("runtime");
    (home, runtime)
}

/// `/tmp` keeps the AF_UNIX endpoint under SUN_LEN on macOS; the default
/// per-user temp directory plus `runtime/lsp-host.sock` is too long.
fn short_tempdir() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("hx")
        .tempdir_in("/tmp")
        .unwrap()
}

fn run(cwd: &Path, arguments: &[&str], home: &Path, runtime: &Path) -> Output {
    hapx(cwd)
        .args(arguments)
        .env("HAPX_HOME", home)
        .env("HAPX_RUNTIME_DIR", runtime)
        .stdin(Stdio::null())
        .output()
        .expect("hapx starts")
}

fn entries(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let read = match fs::read_dir(&directory) {
            Ok(read) => read,
            Err(_) => continue,
        };
        for entry in read {
            let path = entry.expect("directory entry").path();
            if path.is_dir() {
                pending.push(path.clone());
            }
            found.push(path);
        }
    }
    found.sort();
    found
}

fn wait_for_discovery(runtime: &Path) -> Discovery {
    let deadline = Instant::now() + WAIT;
    loop {
        match read_discovery(runtime) {
            Ok(Some(record)) => return record,
            Ok(None) => {}
            Err(error) => panic!("discovery record is unreadable: {error:#}"),
        }
        assert!(
            Instant::now() < deadline,
            "the host did not publish a discovery record in {WAIT:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(status) = child.try_wait().expect("child status") {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "the host process did not exit in {WAIT:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl Client {
    fn connect(path: &Path) -> Self {
        let stream = UnixStream::connect(path).expect("connect to the published endpoint");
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

    fn close(&mut self) {
        self.send(&Message::Notification(Notification::new(
            "exit".to_owned(),
            Value::Null,
        )));
        let _ = arkts_lsp::server::read_message(&mut self.reader);
    }
}

fn initialize() -> Message {
    Message::Request(Request::new(
        RequestId::from(1),
        "initialize".to_owned(),
        json!({ "capabilities": {} }),
    ))
}

fn shutdown() -> Message {
    Message::Request(Request::new(
        RequestId::from(2),
        "shutdown".to_owned(),
        Value::Null,
    ))
}

fn assert_initialize_response(message: &Message) {
    let Message::Response(response) = message else {
        panic!("expected an initialize response, got {message:?}");
    };
    let result = response
        .response_result
        .as_ref()
        .expect("initialize result");
    assert_eq!(result["serverInfo"]["name"], "hapx-lsp-host");
    assert!(result["serverInfo"]["version"].is_string());
    assert_eq!(result["capabilities"]["positionEncoding"], "utf-16");
    assert_eq!(
        result["capabilities"]["textDocumentSync"]["openClose"],
        true
    );
    assert_eq!(result["capabilities"]["workspaceSymbolProvider"], true);
    assert_eq!(
        result["capabilities"]["experimental"]["hapx"]["maturity"],
        "technical-preview"
    );
}

fn connect_and_finish(path: &Path) {
    let mut client = Client::connect(path);
    client.send(&initialize());
    assert_initialize_response(&client.recv());
    client.send(&shutdown());
    let Message::Response(response) = client.recv() else {
        panic!("expected a shutdown response");
    };
    assert_eq!(response.response_result.ok(), Some(Value::Null));
    client.close();
}

#[test]
fn help_is_read_only_and_lists_the_host_options() {
    let directory = short_tempdir();
    let empty = directory.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let (home, runtime) = directories(directory.path());
    let before = entries(directory.path());

    for arguments in [
        &["serve", "--help"][..],
        &["serve", "lsp-host", "--help"][..],
        &["serve", "lsp-host", "-h"][..],
    ] {
        let output = run(&empty, arguments, &home, &runtime);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("lsp-host"), "{arguments:?}: {stdout}");
        assert!(
            !stdout.contains('\u{1b}'),
            "{arguments:?} emitted ANSI under an explicit never-colour request"
        );
    }

    let help = run(&empty, &["serve", "lsp-host", "--help"], &home, &runtime);
    let stdout = String::from_utf8_lossy(&help.stdout);
    for flag in [
        "--transport",
        "--endpoint",
        "--shutdown-timeout",
        "--idle-timeout",
    ] {
        assert!(stdout.contains(flag), "help is missing {flag}: {stdout}");
    }
    assert_eq!(
        entries(directory.path()),
        before,
        "help created files: {:?}",
        entries(directory.path())
    );
}

#[test]
fn invalid_arguments_are_usage_errors_and_create_nothing() {
    let directory = short_tempdir();
    let empty = directory.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let (home, runtime) = directories(directory.path());

    let cases: &[(&[&str], &str)] = &[
        (
            &[
                "serve",
                "lsp-host",
                "--transport",
                "tcp",
                "--endpoint",
                "0.0.0.0:9257",
            ],
            "non-loopback",
        ),
        (
            &[
                "serve",
                "lsp-host",
                "--transport",
                "tcp",
                "--endpoint",
                "unix:/tmp/other.sock",
            ],
            "disagrees",
        ),
        (
            &["serve", "lsp-host", "--endpoint", "unix:relative.sock"],
            "absolute",
        ),
        (
            &["serve", "lsp-host", "--endpoint", "pipe:hapx"],
            "only available on Windows",
        ),
        (&["serve", "lsp-host", "--idle-timeout", "0s"], "positive"),
        (&["serve", "lsp-host", "--shutdown-timeout", "5"], "no unit"),
        (
            &["serve", "lsp-host", "--transport", "udp"],
            "invalid value",
        ),
    ];
    for (arguments, expected) in cases {
        let output = run(&empty, arguments, &home, &runtime);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{arguments:?} should be a usage error: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains(expected),
            "{arguments:?}: expected {expected:?} in {stderr}"
        );
        assert!(output.stdout.is_empty(), "{arguments:?} wrote stdout");
    }
    assert!(
        !runtime.exists(),
        "a usage error must not create the runtime directory: {:?}",
        entries(directory.path())
    );
}

#[test]
fn the_process_serves_ipc_cleans_up_and_exits_when_idle() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    let mut child = hapx(directory.path())
        .args(["serve", "lsp-host", "--quiet", "--idle-timeout", "150ms"])
        .env("HAPX_HOME", &home)
        .env("HAPX_RUNTIME_DIR", &runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("hapx serve lsp-host starts");

    let record = wait_for_discovery(&runtime);
    let socket = runtime.join(IPC_SOCKET_FILE);
    assert_eq!(record.endpoint, format!("unix:{}", socket.display()));
    assert_eq!(record.transport, "ipc");
    assert!(socket.exists(), "the host bound the published socket");
    connect_and_finish(&socket);

    let status = wait_for_exit(&mut child);
    assert!(status.success(), "the idle host exits cleanly: {status:?}");
    assert!(!socket.exists(), "a clean shutdown unlinks the socket");
    assert_eq!(
        read_discovery(&runtime).unwrap(),
        None,
        "a clean shutdown removes the discovery record"
    );
}

#[test]
fn the_user_configuration_endpoint_is_used_without_a_flag() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    let configured = directory.path().join("configured.sock");
    let config = home.join("config");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        format!(
            "schema_version = 1\n\n[lsp_host]\nendpoint = \"unix:{}\"\n",
            configured.display()
        ),
    )
    .unwrap();

    let mut child = hapx(directory.path())
        .args(["serve", "lsp-host", "--quiet", "--idle-timeout", "150ms"])
        .env("HAPX_HOME", &home)
        .env("HAPX_RUNTIME_DIR", &runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("hapx serve lsp-host starts");

    let record = wait_for_discovery(&runtime);
    assert_eq!(
        record.endpoint,
        format!("unix:{}", configured.display()),
        "the user configuration supplies the endpoint"
    );
    connect_and_finish(&configured);
    let status = wait_for_exit(&mut child);
    assert!(status.success(), "{status:?}");
    assert!(!configured.exists());
}

#[test]
fn the_command_line_endpoint_beats_the_user_configuration() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    let configured = directory.path().join("configured.sock");
    let selected = directory.path().join("selected.sock");
    let config = home.join("config");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        format!(
            "schema_version = 1\n\n[lsp_host]\nendpoint = \"unix:{}\"\n",
            configured.display()
        ),
    )
    .unwrap();
    let endpoint = format!("unix:{}", selected.display());

    let mut child = hapx(directory.path())
        .args([
            "serve",
            "lsp-host",
            "--quiet",
            "--idle-timeout",
            "150ms",
            "--endpoint",
            &endpoint,
        ])
        .env("HAPX_HOME", &home)
        .env("HAPX_RUNTIME_DIR", &runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("hapx serve lsp-host starts");

    let record = wait_for_discovery(&runtime);
    assert_eq!(record.endpoint, endpoint);
    assert!(!configured.exists());
    connect_and_finish(&selected);
    let status = wait_for_exit(&mut child);
    assert!(status.success(), "{status:?}");
}

#[test]
fn a_tcp_loopback_endpoint_works_from_the_command_line() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    let mut child = hapx(directory.path())
        .args([
            "serve",
            "lsp-host",
            "--quiet",
            "--idle-timeout",
            "150ms",
            "--transport",
            "tcp",
            "--endpoint",
            "tcp:127.0.0.1:0",
        ])
        .env("HAPX_HOME", &home)
        .env("HAPX_RUNTIME_DIR", &runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("hapx serve lsp-host starts");

    let record = wait_for_discovery(&runtime);
    let address = record
        .endpoint
        .strip_prefix("tcp:")
        .expect("the discovery record uses the tcp: scheme");
    let address: std::net::SocketAddr = address.parse().expect("a concrete TCP address");
    assert_ne!(address.port(), 0, "the ephemeral port is resolved");
    let stream = std::net::TcpStream::connect(address).expect("connect to the loopback endpoint");
    stream
        .set_read_timeout(Some(WAIT))
        .expect("read timeout applies");
    let writer = stream.try_clone().expect("clone the TCP client");
    let mut reader = BufReader::new(stream);
    initialize()
        .write(&mut &writer)
        .expect("initialize over TCP");
    let response = arkts_lsp::server::read_message(&mut reader)
        .expect("client read")
        .expect("an initialize response");
    assert_initialize_response(&response);
    shutdown().write(&mut &writer).expect("shutdown over TCP");
    let _ = arkts_lsp::server::read_message(&mut reader).expect("shutdown response");
    Message::Notification(Notification::new("exit".to_owned(), Value::Null))
        .write(&mut &writer)
        .expect("exit over TCP");

    let status = wait_for_exit(&mut child);
    assert!(status.success(), "{status:?}");
}

#[test]
fn an_occupied_endpoint_fails_without_falling_back() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    let occupied = directory.path().join("occupied.sock");
    let listener = std::os::unix::net::UnixListener::bind(&occupied).unwrap();
    let endpoint = format!("unix:{}", occupied.display());

    let output = run(
        directory.path(),
        &["serve", "lsp-host", "--endpoint", &endpoint],
        &home,
        &runtime,
    );
    assert_eq!(
        output.status.code(),
        Some(1),
        "a collision is a runtime failure: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("already accepting"), "{stderr}");
    assert!(
        UnixStream::connect(&occupied).is_ok(),
        "the foreign endpoint is untouched"
    );
    assert_eq!(read_discovery(&runtime).unwrap(), None);
    drop(listener);
}

#[test]
fn a_second_foreground_host_is_refused() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    let mut first = hapx(directory.path())
        .args(["serve", "lsp-host", "--quiet", "--idle-timeout", "5s"])
        .env("HAPX_HOME", &home)
        .env("HAPX_RUNTIME_DIR", &runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the first host starts");
    wait_for_discovery(&runtime);

    let output = run(
        directory.path(),
        &["serve", "lsp-host", "--quiet"],
        &home,
        &runtime,
    );
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("already owns"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    first.kill().expect("stop the first host");
    let _ = first.wait();
}

#[test]
fn a_killed_host_leaves_a_socket_that_the_next_start_recovers_and_requires_initialize() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    let socket = runtime.join(IPC_SOCKET_FILE);
    let spawn = |label: &str| {
        hapx(directory.path())
            .args(["serve", "lsp-host", "--quiet", "--idle-timeout", "5s"])
            .env("HAPX_HOME", &home)
            .env("HAPX_RUNTIME_DIR", &runtime)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|error| panic!("the {label} host starts: {error}"))
    };

    let mut first = spawn("first");
    let first_discovery = wait_for_discovery(&runtime);
    let mut client = Client::connect(&socket);
    client.send(&initialize());
    assert_initialize_response(&client.recv());
    client.send(&Message::Notification(Notification::new(
        "textDocument/didOpen".to_owned(),
        json!({
            "textDocument": {
                "uri": arkts_lsp::text::path_to_uri(&directory.path().join("Index.ets")),
                "languageId": "typescript",
                "version": 1,
                "text": "export const unsaved = 1;\n",
            }
        }),
    )));

    // SIGKILL runs no shutdown path: the socket file and any overlay state die
    // with the process, and the advisory startup lock is released by the OS.
    first.kill().expect("kill -9 the first host");
    let status = wait_for_exit(&mut first);
    assert!(!status.success());
    assert!(
        socket.exists(),
        "a killed host can leave its socket behind; the next start must recover"
    );

    let mut second = spawn("second");
    let deadline = Instant::now() + WAIT;
    let second_discovery = loop {
        let record = wait_for_discovery(&runtime);
        if record.pid != first_discovery.pid {
            break record;
        }
        assert!(
            Instant::now() < deadline,
            "the second host did not publish its own discovery record"
        );
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(second_discovery.endpoint, first_discovery.endpoint);

    // A restarted host has no overlay state from the previous process: the
    // first frame on a new connection must be `initialize`, and a document
    // notification first closes it instead of guessing a resume.
    let mut fresh = Client::connect(&socket);
    fresh.send(&Message::Notification(Notification::new(
        "textDocument/didOpen".to_owned(),
        json!({
            "textDocument": {
                "uri": arkts_lsp::text::path_to_uri(&directory.path().join("Index.ets")),
                "languageId": "typescript",
                "version": 2,
                "text": "export const resumed = 1;\n",
            }
        }),
    )));
    match arkts_lsp::server::read_message(&mut fresh.reader) {
        Ok(None) | Err(_) => {}
        Ok(Some(message)) => panic!(
            "a restarted host must close a pre-initialize document notification, got {message:?}"
        ),
    }

    // An explicit new initialize succeeds on the same endpoint.
    let mut initialized = Client::connect(&socket);
    initialized.send(&initialize());
    assert_initialize_response(&initialized.recv());
    initialized.send(&shutdown());
    let Message::Response(response) = initialized.recv() else {
        panic!("expected a shutdown response");
    };
    assert!(response.response_result.is_ok());
    initialized.close();

    second.kill().expect("stop the second host");
    let _ = wait_for_exit(&mut second);
}

#[test]
fn the_configured_connection_budget_is_enforced_with_an_actionable_initialize_error() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    fs::create_dir_all(home.join("config")).unwrap();
    fs::write(
        home.join("config/config.toml"),
        "schema_version = 1\n\n[lsp_host]\nmax_connections = 1\n",
    )
    .unwrap();
    let mut host = hapx(directory.path())
        .args(["serve", "lsp-host", "--quiet", "--idle-timeout", "300ms"])
        .env("HAPX_HOME", &home)
        .env("HAPX_RUNTIME_DIR", &runtime)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("the budgeted host starts");
    wait_for_discovery(&runtime);

    let mut first = Client::connect(&runtime.join(IPC_SOCKET_FILE));
    first.send(&initialize());
    assert_initialize_response(&first.recv());

    let mut second = Client::connect(&runtime.join(IPC_SOCKET_FILE));
    second.send(&initialize());
    let message = second.recv();
    let Message::Response(response) = message else {
        panic!("expected an initialize error, got {message:?}");
    };
    let error = response
        .response_result
        .expect_err("the second initialize exceeds the budget");
    assert!(error.message.contains("connection-count"), "{error:?}");
    assert!(error.message.contains("max_connections"), "{error:?}");
    assert!(error.message.contains("limit 1"), "{error:?}");

    first.send(&shutdown());
    let Message::Response(response) = first.recv() else {
        panic!("expected a shutdown response");
    };
    assert!(response.response_result.is_ok());
    first.close();
    let status = wait_for_exit(&mut host);
    assert_eq!(status.code(), Some(0), "the host stopped cleanly");
}

#[test]
fn a_zero_budget_in_the_configuration_is_a_usage_error() {
    let directory = short_tempdir();
    let (home, runtime) = directories(directory.path());
    fs::create_dir_all(home.join("config")).unwrap();
    fs::write(
        home.join("config/config.toml"),
        "schema_version = 1\n\n[lsp_host]\nmax_auto_projects = 0\n",
    )
    .unwrap();
    let output = run(
        directory.path(),
        &["serve", "lsp-host", "--quiet"],
        &home,
        &runtime,
    );
    assert_eq!(
        output.status.code(),
        Some(2),
        "a zero budget is a usage/configuration error: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("max_auto_projects"), "{stderr}");
    assert!(!runtime.exists(), "a refused configuration binds nothing");
}
