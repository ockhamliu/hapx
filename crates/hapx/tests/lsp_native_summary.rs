// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Process-level tests for the `hapx serve lsp --experimental` startup summary.
//!
//! the startup-summary contract (`editors/zed-arkts/README.md`, "Which build
//! and SDK is the server actually running?") requires the experimental backend
//! to print, on **stderr**, one searchable line that
//! identifies the running build, the canonical project root, the selected
//! toolchain, the SDK root and the SDK's API/display/identity metadata. These
//! tests spawn the real `hapx` binary over real pipes and drive it with the
//! same `initialize → initialized → shutdown → exit` flow as
//! `lsp_native_process.rs`, but assert the summary and the build identity:
//!
//! - the summary line exists exactly once, carries every required field, and
//!   names the same `arkts-lsp-version` string the `initialize` response
//!   reports as `serverInfo.version`;
//! - stdout stays a pure stream of framed JSON-RPC messages — the summary is
//!   never allowed on stdout, where a raw line would corrupt the next frame;
//! - a plan that cannot read the SDK identity fails before stdio, so no
//!   summary and no stdout byte is produced.
//!
//! The fixture is hermetic: a fresh `tempdir` roots `HAPX_DATA_DIR` and
//! `HAPX_CACHE_DIR`, a fake `api-6.0-ide-1.0` toolchain carries only an SDK
//! identity file (no Node, no `ace-server`), and the project is a minimal
//! HarmonyOS project. No recording executor is needed at this layer: the
//! boundary under test is the real process.

use std::{
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
};

use lsp_server::{Message, Notification, Request, RequestId, Response};
use serde_json::{Value, json};

/// The one-line marker every summary line starts with.
const SUMMARY_PREFIX: &str = "hapx-lsp startup | ";

// ---------------------------------------------------------------------------
// Framing helpers (lsp-server already implements the wire format)
// ---------------------------------------------------------------------------

fn initialize(id: i32) -> Message {
    Message::Request(Request::new(
        RequestId::from(id),
        "initialize".to_owned(),
        json!({ "processId": null, "rootUri": null, "capabilities": {} }),
    ))
}

fn initialized() -> Message {
    Message::Notification(Notification::new("initialized".to_owned(), json!({})))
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

// ---------------------------------------------------------------------------
// Fixtures on disk
// ---------------------------------------------------------------------------

struct NativeWorkspace {
    _tempdir: tempfile::TempDir,
    parent: PathBuf,
    project: PathBuf,
    data_dir: PathBuf,
    cache_dir: PathBuf,
    /// The hermetic `HAPX_STATE_DIR`: the debug-build trace writes below it.
    state_dir: PathBuf,
}

impl NativeWorkspace {
    fn new() -> Self {
        let tempdir = tempfile::tempdir().unwrap();
        let parent = tempdir.path().canonicalize().unwrap();
        let data_dir = parent.join("data");
        let cache_dir = parent.join("cache");
        let project = parent.join("app");
        let state_dir = parent.join("state");
        write_toolchain(&data_dir);
        write_project(&project);
        Self {
            _tempdir: tempdir,
            parent,
            project,
            data_dir,
            cache_dir,
            state_dir,
        }
    }

    fn project_root(&self) -> PathBuf {
        self.project.canonicalize().unwrap()
    }

    fn toolchain_root(&self) -> PathBuf {
        self.data_dir.join("toolchains/api-6.0-ide-1.0/ide")
    }

    fn sdk_root(&self) -> PathBuf {
        self.toolchain_root().join("sdk/default")
    }
}

/// A toolchain with a fully populated SDK identity file but no Node and no
/// `ace-server`, so only the native backend can possibly start.
fn write_toolchain(data_dir: &Path) {
    let sdk = data_dir.join("toolchains/api-6.0-ide-1.0/ide/sdk/default");
    std::fs::create_dir_all(&sdk).unwrap();
    std::fs::write(
        sdk.join("sdk-pkg.json"),
        r#"{ "data": { "version": "6.0.0.1", "apiVersion": "6.0", "displayName": "Hermetic 6.0.0", "platformVersion": "6.0.0" } }"#,
    )
    .unwrap();
}

/// A minimal HarmonyOS project the native server can discover and preload.
fn write_project(root: &Path) {
    let source = root.join("entry/src/main/ets/pages");
    std::fs::create_dir_all(&source).unwrap();
    std::fs::write(
        root.join("build-profile.json5"),
        "{ modules: [{ name: 'entry', srcPath: './entry' }] }",
    )
    .unwrap();
    std::fs::create_dir_all(root.join("AppScope")).unwrap();
    std::fs::write(
        root.join("AppScope/app.json5"),
        "{ app: { bundleName: 'com.example.preview' } }",
    )
    .unwrap();
    std::fs::write(
        source.join("Index.ets"),
        "function greet(name: string): string {\n  return `hello ${name}`;\n}\n",
    )
    .unwrap();
}

/// Spawn `hapx serve lsp --experimental` against the hermetic fixture.
fn start_hapx(workspace: &NativeWorkspace) -> Child {
    Command::new(env!("CARGO_BIN_EXE_hapx"))
        .arg("serve")
        .arg("lsp")
        .arg("--experimental")
        .arg("--project-path")
        .arg(&workspace.project)
        .current_dir(&workspace.parent)
        .env("HAPX_DATA_DIR", &workspace.data_dir)
        .env("HAPX_CACHE_DIR", &workspace.cache_dir)
        .env("HAPX_STATE_DIR", &workspace.state_dir)
        .env("HAPX_TOOLCHAIN", "api-6.0-ide-1.0")
        .env_remove("HAPX_HOME")
        .env_remove("HAPX_CONFIG_DIR")
        .env_remove("HAPX_RUNTIME_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn hapx")
}

/// The one summary line from `stderr`, assuming the session ran to completion.
fn summary_line(stderr: &str) -> &str {
    let mut lines = stderr
        .lines()
        .filter(|line| line.starts_with(SUMMARY_PREFIX));
    let line = lines
        .next()
        .unwrap_or_else(|| panic!("no startup summary in stderr:\n{stderr}"));
    assert!(
        lines.next().is_none(),
        "exactly one startup summary line:\n{stderr}"
    );
    line
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// The summary names the build, project, toolchain and SDK; `serverInfo.version`
/// agrees with it; and stdout never carried anything but framed JSON-RPC.
#[test]
fn the_startup_summary_identifies_the_build_project_toolchain_and_sdk() {
    let workspace = NativeWorkspace::new();
    let mut child = start_hapx(&workspace);
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let stdout = child.stdout.take().expect("stdout was piped");
    let mut stderr = child.stderr.take().expect("stderr was piped");
    let mut reader = BufReader::new(stdout);

    send(&mut stdin, &initialize(1));
    let result = expect_response(&mut reader, 1)
        .response_result
        .expect("the native server must initialize");
    assert_eq!(result["serverInfo"]["name"], json!("arkts-lsp"));
    let version = result["serverInfo"]["version"]
        .as_str()
        .expect("serverInfo.version is a string");
    assert_eq!(
        version,
        arkts_lsp::build_version(),
        "the handshake reports the crate version plus the build id"
    );
    assert!(
        version.contains(arkts_lsp::build_id()),
        "serverInfo.version {version:?} contains the build id {:?}",
        arkts_lsp::build_id()
    );

    send(&mut stdin, &initialized());
    send(&mut stdin, &shutdown(2));
    expect_response(&mut reader, 2)
        .response_result
        .expect("shutdown answers null");
    send(&mut stdin, &exit());
    drop(stdin);

    let status = child.wait().expect("hapx is waited for");
    assert!(status.success(), "a clean session exits 0, got {status}");
    assert!(
        remaining_frames(&mut reader).is_empty(),
        "stdout is exactly the framed responses the client consumed"
    );

    let mut stderr_text = String::new();
    stderr
        .read_to_string(&mut stderr_text)
        .expect("stderr is read after exit");
    let summary = summary_line(&stderr_text);

    let expected = vec![
        "backend=native-experimental".to_owned(),
        format!("hapx-version={}", env!("CARGO_PKG_VERSION")),
        format!("arkts-lsp-version={version}"),
        format!("build-id={}", arkts_lsp::build_id()),
        format!("project-root={}", workspace.project_root().display()),
        "toolchain=api-6.0-ide-1.0".to_owned(),
        format!("toolchain-root={}", workspace.toolchain_root().display()),
        format!("sdk-root={}", workspace.sdk_root().display()),
        "sdk-api-version=6.0".to_owned(),
        "sdk-display-name=Hermetic 6.0.0".to_owned(),
        "sdk-identity=6.0.0.1".to_owned(),
    ];
    for needle in expected {
        assert!(summary.contains(&needle), "missing {needle:?} in {summary}");
    }
}

/// An SDK identity file that is not JSON is rejected while the plan is built:
/// nothing reaches stdout, the process exits non-zero, and the error names the
/// file — and no startup summary claims a session that never started.
#[test]
fn a_corrupt_sdk_identity_file_fails_before_stdout_without_a_summary() {
    let workspace = NativeWorkspace::new();
    std::fs::write(workspace.sdk_root().join("sdk-pkg.json"), "not json").unwrap();
    let mut child = start_hapx(&workspace);
    let stdout = child.stdout.take().expect("stdout was piped");
    let mut stderr = child.stderr.take().expect("stderr was piped");
    let mut reader = BufReader::new(stdout);

    let status = child.wait().expect("hapx is waited for");
    assert!(!status.success(), "a rejected plan must exit non-zero");

    assert!(
        remaining_frames(&mut reader).is_empty(),
        "no partial protocol output is written before initialization"
    );

    let mut stderr_text = String::new();
    stderr
        .read_to_string(&mut stderr_text)
        .expect("stderr is read after exit");
    assert!(stderr_text.contains("invalid JSON"), "{stderr_text}");
    assert!(stderr_text.contains("sdk-pkg.json"), "{stderr_text}");
    assert!(
        !stderr_text.contains(SUMMARY_PREFIX),
        "a plan that failed to build prints no startup summary:\n{stderr_text}"
    );
}
