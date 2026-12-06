// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

#![cfg(unix)]

//! The real DevEco SDK, over a **real `hapx serve lsp --experimental`
//! process** (see `docs/arkts-lsp-design.md`, the transport half).
//!
//! This is the process half of
//! `crates/arkts/lsp/tests/process/real_sdk_e2e.rs::the_real_sdk_common_declarations_parse_and_publish_no_diagnostics`,
//! which keeps the in-process claims. What only a spawned child can show is the
//! transport: stdout carries nothing but JSON-RPC frames while an SDK
//! declaration is opened and queried, and the session still exits cleanly.
//!
//! It used to spawn the removed standalone `arkts-lsp` binary with
//! `--sdk-root <platform>`; it now drives `hapx serve lsp --experimental`
//! which resolves the SDK from a **registered toolchain**. The
//! session below registers a toolchain whose `sdk/default` is a symlink to the
//! opted-in installation's platform directory, so nothing below the
//! installation is written and the SDK is served read-only.
//!
//! Opt-in, like the rest of the real-SDK gate: it runs only when
//! `HAPX_DEVECO_ROOT` names a DevEco Studio **Contents** directory (or a
//! toolchain root). It is deliberately `#[ignore]`d, reads the platform
//! directory read-only, and never guesses a default install. Unset (or empty)
//! is a `HAPX-SKIP:` line; **set but invalid is a failure**, never a silent
//! pass.
//!
//! ```text
//! HAPX_DEVECO_ROOT=<DevEco Contents> \
//!   cargo test -p hapx --test lsp_native_real_sdk_process -- --ignored --nocapture
//! ```

use std::{
    io::{BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use arkts_lsp_test_support::deveco::{self, DevEcoRoot};
use arkts_lsp_test_support::hapx_session::HapxSession;
use arkts_lsp_test_support::optin;

/// The project manifests the temporary project is built from, the same shape
/// `real_sdk_e2e.rs` uses: read-only against the SDK, fresh below a tempdir.
const BUILD_PROFILE: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n";
const MODULE_MANIFEST: &str = "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n";

/// The DevEco **Contents** directory, or `None` when the environment did not
/// opt in. The shared [`deveco`] contract owns the normalization, so this file
/// and `real_sdk_e2e.rs` accept the same values.
fn opt_in_root(context: &str) -> Option<DevEcoRoot> {
    deveco::opt_in_root_or_skip(context)
}

/// The `sdk/default` platform directory below `contents`, which must exist with
/// its `sdk-pkg.json`. A set-but-wrong root is an error here, never a fallback
/// to a guessed install.
fn platform_dir(contents: &DevEcoRoot) -> PathBuf {
    contents
        .platform_dir()
        .unwrap_or_else(|reason| optin::fail_missing(&reason))
}

/// The SDK package metadata, printed for version-difference diagnosis.
fn sdk_metadata(platform: &Path) -> String {
    let Ok(text) = std::fs::read_to_string(platform.join("sdk-pkg.json")) else {
        return "<sdk-pkg.json unreadable>".to_string();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return "<sdk-pkg.json not json>".to_string();
    };
    let data = value.get("data").unwrap_or(&value);
    let api = data
        .get("apiVersion")
        .and_then(|value| value.as_str())
        .unwrap_or("?");
    let display = data
        .get("displayName")
        .and_then(|value| value.as_str())
        .unwrap_or("?");
    format!("apiVersion={api} displayName={display}")
}

/// Write the temporary project's manifests and page, returning the page path.
fn project_fixture(root: &Path) -> PathBuf {
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("source root");
    std::fs::write(root.join("build-profile.json5"), BUILD_PROFILE).expect("build profile");
    std::fs::write(root.join("entry/src/main/module.json5"), MODULE_MANIFEST)
        .expect("module manifest");
    let page = ets.join("pages/Index.ets");
    std::fs::write(&page, "// driver page, rewritten below\n").expect("page text");
    page
}

fn position_of(source: &str, needle: &str, occurrence: usize) -> lsp_types::Position {
    arkts_lsp_test_support::coords::position_of(source, needle, occurrence)
}

fn path_to_uri(path: &Path) -> String {
    arkts_lsp::text::path_to_uri(path)
}

/// The same `common.d.ts` contract over the **real `hapx serve lsp
/// --experimental` process**: the workspace binary, real pipes, real
/// `Content-Length` framing, and a real handshake. What the in-process test
/// cannot show is the transport half — that stdout carries nothing but JSON-RPC
/// frames while an SDK declaration is opened and queried, and that the session
/// still exits cleanly.
///
/// The document work is the same three claims as the in-process test, asked
/// over the protocol: the pull report is a full report with no items, a
/// project use site navigates **into** `common.d.ts` (the `width` attribute
/// chain lands on `CommonMethod`'s overload group there), and hover *inside*
/// the declaration renders its own signature.
#[test]
fn the_real_sdk_common_declarations_answer_over_a_stdio_process() {
    let Some(contents) = opt_in_root("the real DevEco SDK stdio-process check") else {
        return;
    };
    let platform = platform_dir(&contents);
    let metadata_line = sdk_metadata(&platform);
    let common = platform.join("openharmony/ets/component/common.d.ts");
    assert!(common.is_file(), "the opted-in SDK ships common.d.ts");

    // A temporary project whose page names a type `common.d.ts` itself
    // declares (`DrawModifier`, an ambient component-area declaration), so the
    // use site has a real `common.d.ts` answer to resolve to.
    // The session owns the toolchain/cache/state directories; its registered
    // toolchain serves the opted-in platform directory read-only.
    let session = HapxSession::linking_sdk(&platform);
    let project_root = session.project_root.clone();
    let page = project_fixture(&project_root);
    const DRIVER_PAGE: &str = "\
@Component
struct Sample {
  build() {
    Column() {
      Text('x').fontSize(12)
    }
  }
}
let modifier: DrawModifier;
";
    std::fs::write(&page, DRIVER_PAGE).expect("the driver page");

    let mut child: Child = session
        .command_for_project(Path::new(env!("CARGO_BIN_EXE_hapx")), &project_root, &[])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // The debug-build protocol trace must not land in a developer's real
        // hapx log directory: HapxSession points HAPX_STATE_DIR at its own
        // temporary directory.
        .stderr(Stdio::null())
        .spawn()
        .expect("the hapx binary starts");
    let mut stdin = child.stdin.take().expect("the child's stdin pipe");
    let stdout = child.stdout.take().expect("the child's stdout pipe");
    let (frames_tx, frames) = mpsc::channel();
    let (corrupt_tx, corrupt) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            match lsp_server::Message::read(&mut reader) {
                Ok(Some(message)) => {
                    if frames_tx.send(message).is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                // A byte that is not a frame ends the reader: the channel was
                // not pure JSON-RPC.
                Err(_) => {
                    let _ = corrupt_tx.send(());
                    break;
                }
            }
        }
    });

    let mut send = |message: &lsp_server::Message| {
        message
            .write(&mut stdin)
            .expect("the message is written to the child");
        stdin.flush().expect("the pipe flushes");
    };
    let mut pending: Vec<lsp_server::Message> = Vec::new();
    let mut response = |id: i32| -> serde_json::Value {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Some(index) = pending.iter().position(|message| {
                matches!(message, lsp_server::Message::Response(response)
                    if response.id == lsp_server::RequestId::from(id))
            }) {
                match pending.remove(index) {
                    lsp_server::Message::Response(response) => {
                        return response
                            .response_result
                            .unwrap_or_else(|error| panic!("request {id} failed: {error:?}"));
                    }
                    other => panic!("expected a response, got {other:?}"),
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = frames
                .recv_timeout(remaining)
                .unwrap_or_else(|error| panic!("no response for {id}: {error}"));
            pending.push(message);
        }
    };

    let root_uri = path_to_uri(&project_root);
    send(&lsp_server::Message::Request(lsp_server::Request::new(
        lsp_server::RequestId::from(1),
        "initialize".to_owned(),
        serde_json::json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "capabilities": { "textDocument": { "diagnostic": {} } },
            "workspaceFolders": [{ "uri": root_uri, "name": "project" }],
        }),
    )));
    let init = response(1);
    assert!(
        init["capabilities"]["diagnosticProvider"].is_object(),
        "pull diagnostics are advertised: {init}"
    );
    send(&lsp_server::Message::Notification(
        lsp_server::Notification::new("initialized".to_owned(), serde_json::json!({})),
    ));

    let page_uri = path_to_uri(&page);
    let common_uri = path_to_uri(&common);
    let common_text = std::fs::read_to_string(&common).expect("common.d.ts is readable");
    for (uri, text) in [
        (page_uri.clone(), DRIVER_PAGE.to_string()),
        (common_uri.clone(), common_text.clone()),
    ] {
        send(&lsp_server::Message::Notification(
            lsp_server::Notification::new(
                "textDocument/didOpen".to_owned(),
                serde_json::json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": "typescript",
                        "version": 1,
                        "text": text,
                    }
                }),
            ),
        ));
    }

    // 1. The pull report for the open SDK declaration: full, no items.
    send(&lsp_server::Message::Request(lsp_server::Request::new(
        lsp_server::RequestId::from(2),
        "textDocument/diagnostic".to_owned(),
        serde_json::json!({ "textDocument": { "uri": common_uri } }),
    )));
    let report = response(2);
    assert_eq!(
        report["kind"],
        serde_json::json!("full"),
        "the first pull is a full report ({metadata_line}): {report}"
    );
    assert_eq!(
        report["items"],
        serde_json::json!([]),
        "the real common.d.ts publishes no diagnostic ({metadata_line})"
    );

    // 2. A project use site navigates into common.d.ts.
    let at_type = position_of(DRIVER_PAGE, "DrawModifier", 0);
    send(&lsp_server::Message::Request(lsp_server::Request::new(
        lsp_server::RequestId::from(3),
        "textDocument/definition".to_owned(),
        serde_json::json!({
            "textDocument": { "uri": page_uri },
            "position": { "line": at_type.line, "character": at_type.character },
        }),
    )));
    let definition = response(3);
    let definition_text = serde_json::to_string(&definition).expect("definition serializes");
    assert!(
        definition_text.contains("common.d.ts"),
        "the `DrawModifier` use site must resolve into common.d.ts ({metadata_line}): {definition}"
    );
    eprintln!("  stdio: DrawModifier -> common.d.ts, SDK report items = 0");

    // 3. Hover inside the declaration renders its own signature.
    let at_draw = position_of(&common_text, "drawForeground", 0);
    send(&lsp_server::Message::Request(lsp_server::Request::new(
        lsp_server::RequestId::from(4),
        "textDocument/hover".to_owned(),
        serde_json::json!({
            "textDocument": { "uri": common_uri },
            "position": { "line": at_draw.line, "character": at_draw.character },
        }),
    )));
    let hover = response(4);
    let hover_text = serde_json::to_string(&hover).expect("hover serializes");
    assert!(
        hover_text.contains("drawForeground"),
        "hover inside common.d.ts renders the declaration ({metadata_line}): {hover}"
    );

    // Clean shutdown, and a stdout stream that carried only frames.
    send(&lsp_server::Message::Request(lsp_server::Request::new(
        lsp_server::RequestId::from(5),
        "shutdown".to_owned(),
        serde_json::Value::Null,
    )));
    let _ = response(5);
    send(&lsp_server::Message::Notification(
        lsp_server::Notification::new("exit".to_owned(), serde_json::Value::Null),
    ));
    drop(stdin);
    let status = child.wait().expect("the child is reaped");
    assert!(status.success(), "a clean session exits 0, got {status}");
    assert!(
        corrupt.try_recv().is_err(),
        "stdout must carry only JSON-RPC frames"
    );
    reader.join().expect("the reader thread joins");
}
