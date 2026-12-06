// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The build identity over a **real process** (the `build-id` and
//! `arkts-lsp-version` the startup summary reports).
//!
//! This is the process half of `crates/arkts/lsp/tests/protocol/build_identity.rs`, which
//! keeps the two in-process claims: the identity is a stable single token, and
//! the `initialize` handshake reports it as `serverInfo.version`. What only a
//! real process can show is the third claim — that the child's stdout stays a
//! pure stream of framed JSON-RPC messages while it reports that same identity,
//! so a pasted editor log can be matched against the running server.
//!
//! It used to spawn the removed standalone `arkts-lsp` binary with
//! `--project-root`/`--sdk-root`/`--cache-root`; it now drives
//! `hapx serve lsp --experimental`, the only product entry, with
//! [`HapxSession`] supplying a hermetic toolchain whose SDK carries nothing but
//! its identity file.
//!
//! The fixture is the shared hermetic diagnostics project, served out of the
//! `arkts-lsp` crate that owns it, so nothing here reads a developer's DevEco
//! installation.

use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{ChildStdin, Stdio},
};

use arkts_lsp_test_support::hapx_session::HapxSession;
use lsp_server::{Message, Notification, Request, RequestId, Response};
use lsp_types::InitializedParams;
use serde_json::{Value, json};

/// The `binder-duplicate-const` diagnostics project. Canonical, because the
/// server canonicalises the project root it is given.
fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../arkts/lsp/tests/fixtures/diagnostics/binder-duplicate-const/project")
        .canonicalize()
        .expect("the binder-duplicate-const fixture is in the arkts-lsp crate")
}

fn initialize(id: i32) -> Message {
    let params = lsp_types::InitializeParams {
        capabilities: lsp_types::ClientCapabilities::default(),
        workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
            uri: arkts_lsp_test_support::protocol::uri(&arkts_lsp::text::path_to_uri(
                &fixture_project(),
            )),
            name: "fixture".to_owned(),
        }]),
        ..lsp_types::InitializeParams::default()
    };
    Message::Request(Request::new(
        RequestId::from(id),
        "initialize".to_owned(),
        serde_json::to_value(params).expect("the initialize params serialise"),
    ))
}

fn initialized_notification() -> Message {
    Message::Notification(Notification::new(
        "initialized".to_owned(),
        serde_json::to_value(InitializedParams {}).expect("the initialized params serialise"),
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

fn send(stdin: &mut ChildStdin, message: &Message) {
    message
        .write(stdin)
        .expect("the message is written to the child");
    stdin.flush().expect("the pipe flushes");
}

fn expect_response(reader: &mut impl BufRead, id: i32) -> Response {
    let expected = RequestId::from(id);
    loop {
        match Message::read(reader).expect("the child writes framed messages") {
            Some(Message::Response(response)) if response.id == expected => return response,
            Some(_) => {}
            None => panic!("stdout closed before response {id}"),
        }
    }
}

/// Every frame after the ones a test already consumed. A non-frame byte on the
/// stream makes `Message::read` fail, which is the stdout-purity assertion.
fn remaining_frames(reader: &mut impl BufRead) -> Vec<Message> {
    let mut rest = Vec::new();
    loop {
        match Message::read(reader) {
            Ok(Some(message)) => rest.push(message),
            Ok(None) => return rest,
            Err(error) => panic!("stdout carried bytes that are not framed JSON-RPC: {error}"),
        }
    }
}

/// The real process over real pipes answers the same identity, and its stdout is
/// nothing but framed JSON-RPC.
#[test]
fn the_stdio_process_reports_the_build_id_and_keeps_stdout_framed() {
    let session = HapxSession::new();
    let mut child = session
        .command_for_project(
            Path::new(env!("CARGO_BIN_EXE_hapx")),
            &fixture_project(),
            &[],
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the hapx binary starts");
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let stdout = child.stdout.take().expect("stdout was piped");
    let mut reader = BufReader::new(stdout);

    send(&mut stdin, &initialize(1));
    let result = expect_response(&mut reader, 1)
        .response_result
        .expect("initialize succeeds");
    assert_eq!(result["serverInfo"]["name"], json!("arkts-lsp"));
    let version = result["serverInfo"]["version"]
        .as_str()
        .expect("serverInfo.version is a string");
    assert_eq!(version, arkts_lsp::build_version().as_str());
    assert!(version.contains(arkts_lsp::build_id()));

    send(&mut stdin, &initialized_notification());
    send(&mut stdin, &shutdown(2));
    expect_response(&mut reader, 2)
        .response_result
        .expect("shutdown answers null");
    send(&mut stdin, &exit());
    drop(stdin);

    let status = child.wait().expect("the child is waited for");
    assert!(status.success(), "a clean session exits 0, got {status}");
    assert!(
        remaining_frames(&mut reader).is_empty(),
        "stdout is exactly the framed responses the client consumed"
    );
}
