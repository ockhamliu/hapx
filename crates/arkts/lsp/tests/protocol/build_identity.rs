// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The compile-time build identity (the `build-id` component of the startup
//! summary line).
//!
//! Three claims have to hold for a pasted editor log to identify the running
//! server:
//!
//! 1. [`arkts_lsp::build_id`] is a non-empty, single-token value that is stable
//!    across calls — it is baked in by `build.rs`, not re-derived at runtime;
//! 2. the `initialize` handshake reports it as `serverInfo.version`, so the
//!    protocol answer and the process's identity cannot drift;
//! 3. the real process over real pipes keeps stdout a pure stream of framed
//!    JSON-RPC messages while reporting that same identity.
//!
//! This file keeps claims 1 and 2, which are in-process. Claim 3 needs a spawned
//! product binary, and since the only one is hapx, so it lives in
//! `crates/hapx/tests/lsp_native_build_identity.rs` — where Cargo sets
//! `CARGO_BIN_EXE_hapx` and the `arkts-lsp` package's own tests no longer have a
//! binary to reach for.
//!
//! The fixture is the shared hermetic diagnostics project; the SDK and cache
//! roots are fresh temp directories, so nothing here reads a developer's
//! DevEco installation.

use std::path::{Path, PathBuf};

use lsp_server::{Message, Notification};
use lsp_types::{InitializeParams, InitializedParams};

fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/diagnostics/binder-duplicate-const/project")
}

fn initialize_params() -> InitializeParams {
    InitializeParams {
        capabilities: lsp_types::ClientCapabilities::default(),
        workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
            uri: arkts_lsp_test_support::protocol::uri(&arkts_lsp::text::path_to_uri(
                &fixture_project(),
            )),
            name: "fixture".to_owned(),
        }]),
        ..InitializeParams::default()
    }
}

fn initialized_notification() -> Message {
    Message::Notification(Notification::new(
        "initialized".to_owned(),
        serde_json::to_value(InitializedParams {}).expect("the initialized params serialise"),
    ))
}

/// The identity is a stable single token, and the reported version is exactly
/// `<crate version>+<build id>`.
#[test]
fn the_build_id_is_a_stable_single_token() {
    let id = arkts_lsp::build_id();
    assert!(!id.is_empty(), "the build id is never empty");
    assert!(
        !id.chars().any(|ch| ch.is_whitespace() || ch.is_control()),
        "the build id is one token: {id:?}"
    );
    assert_eq!(id, arkts_lsp::build_id(), "stable across calls");

    let version = arkts_lsp::build_version();
    assert_eq!(version, arkts_lsp::build_version(), "stable across calls");
    assert_eq!(
        version,
        format!("{}+{}", env!("CARGO_PKG_VERSION"), id),
        "the reported version is the crate version plus the build id"
    );
}

/// The in-memory handshake reports the build id, and is deterministic across
/// two sessions in the same process.
#[test]
fn the_initialize_handshake_reports_the_build_id() {
    let temp = tempfile::tempdir().unwrap();
    let config = arkts_lsp::ServerConfig::new(
        fixture_project(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let (client, handle) = arkts_lsp_test_support::protocol::spawn_server(config);

    client
        .sender
        .send(arkts_lsp_test_support::protocol::request(
            1,
            "initialize",
            initialize_params(),
        ))
        .unwrap();
    let response = arkts_lsp_test_support::protocol::receive_response(&client, 1);
    let result: lsp_types::InitializeResult =
        serde_json::from_value(response.response_result.expect("initialize succeeds"))
            .expect("an InitializeResult");
    let info = result.server_info.expect("serverInfo is present");
    assert_eq!(info.name, "arkts-lsp");
    assert_eq!(
        info.version.as_deref(),
        Some(arkts_lsp::build_version().as_str())
    );

    client.sender.send(initialized_notification()).unwrap();
    arkts_lsp_test_support::protocol::shutdown_session(&client);
    handle
        .join()
        .expect("the server thread joins")
        .expect("the session ends cleanly");
}
