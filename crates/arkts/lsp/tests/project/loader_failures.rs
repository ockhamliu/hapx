//! R1-INIT-FAILURE-RESPONSE: an `initialize` the server cannot serve is still
//! *answered* (see `docs/arkts-lsp-design.md` §13/§14 lifecycle).
//!
//! The defect this file pins: `ServerState::new` runs
//! before `initialize_finish`, so a project the server cannot discover — a
//! missing `build-profile.json5`, an unreadable one — made `run` return before
//! any response was sent. The client waited on a request that could never be
//! answered and could only report a closed connection, which every LSP client
//! shows as a broken server rather than as *why* the server refused to start.
//!
//!  narrowed what is a failure at all: a directory with **no**
//! `build-profile.json5` is no longer refused — it is served as a detached file
//! service (`tests/detached_workspace.rs`). What remains a failure, and is
//! still *answered* rather than hung, is an initialize the server genuinely
//! cannot serve: a manifest that cannot be used, and params it cannot parse.
//!
//! Every claim is measured on an in-memory `lsp_server::Connection`: the client
//! asserts the exact message it receives, and the session's end is observed as
//! the closed channel after the server thread has joined. Nothing here sleeps
//! or polls on the wall clock.
//!
//! Residuals this file does not claim: the client is not told to retry, the
//! server does not fall back to a degraded empty project (see the task report),
//! and the stdio transport still ends when the client's writer closes — the
//! in-memory contract asserted here is the transport-independent one.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::base_db::{LoaderIo, MemLoaderIo};
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::protocol::notify;
use arkts_lsp_test_support::protocol::request;
use arkts_lsp_test_support::protocol::uri;
use lsp_server::{Connection, Message, RequestId, Response};

// ------------------------------------------------------------------ helpers

const INITIALIZE_ID: i32 = 1;
const RELOAD_ID: i32 = 2;
const SHUTDOWN_ID: i32 = 3;

fn initialize_request(id: i32, root: &Path) -> Message {
    request(
        id,
        "initialize",
        lsp_types::InitializeParams {
            capabilities: lsp_types::ClientCapabilities::default(),
            workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
                uri: uri(&path_to_uri(root)),
                name: "r1-init-failure".to_string(),
            }]),
            ..lsp_types::InitializeParams::default()
        },
    )
}

// divergence: the signature differs from arkts_lsp_test_support::protocol::spawn_server (arity or return type).
fn spawn_server(
    config: ServerConfig,
    io: Arc<dyn LoaderIo>,
) -> (Connection, JoinHandle<anyhow::Result<()>>) {
    let (server, client) = Connection::memory();
    let handle =
        std::thread::spawn(move || arkts_lsp::server::run_connection_with_io(server, config, io));
    (client, handle)
}

// divergence: same signature as arkts_lsp_test_support::protocol::receive_response, but the body means something the shared one must not.
/// Receive until the response to `id` arrives. A closed channel before that is
/// the defect: the client would wait on a request the server never answers.
fn receive_response(client: &Connection, id: i32) -> Response {
    loop {
        match client.receiver.recv() {
            Ok(Message::Response(response)) if response.id == RequestId::from(id) => {
                return response;
            }
            Ok(_) => {}
            Err(error) => {
                panic!("the connection closed before the response to request {id} arrived: {error}")
            }
        }
    }
}

/// The session is over: the server thread has finished and the client's end of
/// the connection is closed, so no message can still be in flight.
fn expect_closed_session(client: &Connection, handle: JoinHandle<anyhow::Result<()>>) {
    let outcome = handle.join().expect("the server thread must not panic");
    assert!(
        outcome.is_err(),
        "a server that never served reports why it stopped: {outcome:?}"
    );
    match client.receiver.recv() {
        Err(_) => {}
        Ok(message) => panic!("the closed session must send nothing else, got {message:?}"),
    }
}

// --------------------------------------------------------- initialize failures

#[test]
fn a_workspace_without_a_manifest_is_no_longer_an_initialize_failure() {
    let temp = tempfile::tempdir().expect("tempdir");
    // A directory that is not a HarmonyOS project: `build-profile.json5` is the
    // one manifest discovery requires, and it is absent. replaced the
    // former refusal with a detached file service, so the handshake must
    // complete — the full baseline for that service is asserted in
    // `tests/detached_workspace.rs`, and this test pins only that the old
    // failure is gone.
    let root = temp.path().join("not-a-project");
    std::fs::create_dir_all(&root).expect("create project root");
    let config = ServerConfig::new(
        root.clone(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let (client, handle) = spawn_server(config, Arc::new(MemLoaderIo::new()));

    client
        .sender
        .send(initialize_request(INITIALIZE_ID, &root))
        .unwrap();
    let response = receive_response(&client, INITIALIZE_ID);

    let result = response.response_result.unwrap_or_else(|error| {
        panic!("a manifest-less workspace must initialize detached (): {error:?}")
    });
    assert_eq!(
        result["serverInfo"]["name"],
        serde_json::json!("arkts-lsp"),
        "the session started"
    );

    client
        .sender
        .send(notify("initialized", lsp_types::InitializedParams {}))
        .unwrap();
    client
        .sender
        .send(request(SHUTDOWN_ID, "shutdown", serde_json::Value::Null))
        .unwrap();
    let _ = receive_response(&client, SHUTDOWN_ID);
    client
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
    handle
        .join()
        .expect("the server thread must not panic")
        .expect("a detached session exits cleanly");
}

/// A manifest that declares a module *outside* the project root is refused the
/// same way a missing manifest is: an answered `initialize` error, not a server
/// that quietly serves a project spanning a directory the user never opened.
///
/// The escaped directory exists, so the refusal is provably about confinement.
/// Mutation evidence: restoring the unconfined `srcPath` join makes the server
/// start (the response is a result, not this error) and the assertions below
/// fail in-process.
#[test]
fn a_module_outside_the_project_root_is_answered_with_an_internal_error() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("project");
    let outside = temp.path().join("outside");
    for module_root in [&root, &outside] {
        std::fs::create_dir_all(module_root.join("entry/src/main/ets")).expect("module dir");
        std::fs::write(module_root.join("entry/src/main/ets/Index.ets"), "x").expect("source");
    }
    std::fs::write(
        root.join("build-profile.json5"),
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"../outside\" }\n  ]\n}\n",
    )
    .expect("build profile");
    let config = ServerConfig::new(
        root.clone(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let (client, handle) = spawn_server(config, Arc::new(MemLoaderIo::new()));

    client
        .sender
        .send(initialize_request(INITIALIZE_ID, &root))
        .unwrap();
    let response = receive_response(&client, INITIALIZE_ID);

    let error = response
        .response_result
        .expect_err("a project whose module escapes its root is not served");
    println!(
        "R1-INIT-FAILURE escaping-src-path response code={} message={}",
        error.code, error.message
    );
    assert_eq!(
        error.code,
        lsp_server::ErrorCode::InternalError as i32,
        "the failure is the server's, not the client's request: {error:?}"
    );
    let message = error.message;
    assert!(
        message.starts_with("initialize failed:"),
        "the message names the failed step: {message}"
    );
    assert!(
        message.contains("escapes the project root"),
        "the message says what is wrong with the manifest: {message}"
    );
    assert!(
        message.contains("modules[0].srcPath"),
        "the message names the field at fault: {message}"
    );

    expect_closed_session(&client, handle);
}

/// A manifest that exists but cannot be **read** is the same class of failure as
/// one that cannot be parsed: an answered `initialize`, never a hang. This is
/// the I/O half of the "missing and corrupt are separate" acceptance — the file
/// is present, so the server must not treat the root as manifest-less.
#[cfg(unix)]
#[test]
fn an_unreadable_manifest_is_answered_rather_than_hung() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("project");
    std::fs::create_dir_all(&root).expect("project root");
    let manifest = root.join("build-profile.json5");
    std::fs::write(&manifest, "{ \"modules\": [] }\n").expect("manifest");
    std::fs::set_permissions(&manifest, std::fs::Permissions::from_mode(0o000))
        .expect("drop the mode bits");
    if std::fs::read(&manifest).is_ok() {
        // A user the mode bits do not constrain (root) cannot establish this
        // test's premise; say so rather than assert a claim not being measured.
        println!(
            "SKIPPED an_unreadable_manifest_is_answered_rather_than_hung: running as a user that ignores mode 000"
        );
        return;
    }

    let config = ServerConfig::new(
        root.clone(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let (client, handle) = spawn_server(config, Arc::new(MemLoaderIo::new()));
    client
        .sender
        .send(initialize_request(INITIALIZE_ID, &root))
        .unwrap();
    let response = receive_response(&client, INITIALIZE_ID);

    let error = response
        .response_result
        .expect_err("an unreadable manifest is not a detached session");
    println!(
        "R1-INIT-FAILURE unreadable-manifest response code={} message={}",
        error.code, error.message
    );
    assert_eq!(
        error.code,
        lsp_server::ErrorCode::InternalError as i32,
        "an I/O failure while reading the project is the server's to report: {error:?}"
    );
    assert!(
        error.message.contains("build-profile.json5"),
        "the message names the file it could not read: {}",
        error.message
    );

    expect_closed_session(&client, handle);
}

#[test]
fn an_initialize_the_server_cannot_parse_is_answered_with_invalid_params() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("project");
    std::fs::create_dir_all(&root).expect("create project root");
    let config = ServerConfig::new(
        root.clone(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let (client, handle) = spawn_server(config, Arc::new(MemLoaderIo::new()));

    // `null` is not `InitializeParams`: the handshake cannot even start, and
    // the client still gets an answer to the request it sent.
    client
        .sender
        .send(request(
            INITIALIZE_ID,
            "initialize",
            serde_json::Value::Null,
        ))
        .unwrap();
    let response = receive_response(&client, INITIALIZE_ID);

    let error = response
        .response_result
        .expect_err("malformed initialize params are answered with an error");
    println!(
        "R1-INIT-FAILURE invalid-params response code={} message={}",
        error.code, error.message
    );
    assert_eq!(
        error.code,
        lsp_server::ErrorCode::InvalidParams as i32,
        "malformed params are the client's mistake: {error:?}"
    );
    assert!(
        error.message.contains("initialize params"),
        "the message names what could not be parsed: {}",
        error.message
    );

    expect_closed_session(&client, handle);
}

// ------------------------------------------------------------- load budget

/// A real project on disk (discovery reads the manifests) whose source text the
/// injected provider answers from memory: hermetic and discoverable.
struct ProjectFixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    io: Arc<MemLoaderIo>,
}

const PAGE_TEXT: &str = "import { helper } from '../helper';\nconst total = helper;\n";
const HELPER_TEXT: &str = "export const helper = 1;\n";

const BUILD_PROFILE: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n";
const MODULE_MANIFEST: &str = "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n";

fn project_fixture() -> ProjectFixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("source root");
    std::fs::write(root.join("build-profile.json5"), BUILD_PROFILE).expect("build profile");
    std::fs::write(root.join("entry/src/main/module.json5"), MODULE_MANIFEST)
        .expect("module manifest");
    let page = ets.join("pages/Index.ets");
    let helper = ets.join("helper.ets");
    std::fs::write(&page, PAGE_TEXT).expect("page");
    std::fs::write(&helper, HELPER_TEXT).expect("helper");
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(&page, PAGE_TEXT).add_file(&helper, HELPER_TEXT);
    ProjectFixture {
        _temp: temp,
        root,
        io,
    }
}

/// The `arkts/reloadProject` answer, as the server serializes it: the values the
/// host published as `InputCompleteness` plus what the load read.
#[derive(Debug, serde::Deserialize)]
struct ReloadReport {
    targets: usize,
    loaded: usize,
    files: usize,
    truncated: bool,
    failures: usize,
    complete: bool,
}

/// One full session on `config`: initialize (asserted to succeed), one reload
/// answered by what the configuration's budget allowed, then a clean shutdown.
fn run_session(config: ServerConfig, io: Arc<MemLoaderIo>) -> ReloadReport {
    let root = config.project_root.clone();
    let (client, handle) = spawn_server(config, io);

    client
        .sender
        .send(initialize_request(INITIALIZE_ID, &root))
        .unwrap();
    let response = receive_response(&client, INITIALIZE_ID);
    let result: lsp_types::InitializeResult = serde_json::from_value(
        response
            .response_result
            .expect("a discoverable project completes the handshake"),
    )
    .expect("initialize result");
    assert_eq!(
        result.server_info.as_ref().map(|info| info.name.as_str()),
        Some("arkts-lsp")
    );
    assert!(result.capabilities.definition_provider.is_some());
    client
        .sender
        .send(notify("initialized", lsp_types::InitializedParams {}))
        .unwrap();

    client
        .sender
        .send(request(
            RELOAD_ID,
            "arkts/reloadProject",
            serde_json::Value::Null,
        ))
        .unwrap();
    let report: ReloadReport = serde_json::from_value(
        receive_response(&client, RELOAD_ID)
            .response_result
            .expect("the reload reports what it published"),
    )
    .expect("reload report");

    client
        .sender
        .send(request(SHUTDOWN_ID, "shutdown", serde_json::Value::Null))
        .unwrap();
    assert!(
        receive_response(&client, SHUTDOWN_ID)
            .response_result
            .is_ok()
    );
    client
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
    handle.join().expect("server thread").expect("clean exit");

    report
}

/// The optional load-budget entry: a zero file budget still completes the
/// handshake, and the truncation it causes is reported as
/// `InputCompleteness::truncated` — never as a failed initialize and never as a
/// silently complete project table.
#[test]
fn a_zero_file_budget_still_completes_the_handshake_and_reports_truncation() {
    let fixture = project_fixture();
    let roots = || {
        (
            fixture.root.clone(),
            fixture.root.join("sdk"),
            fixture.root.join("cache"),
        )
    };

    // Control: the same fixture without a budget loads the whole project, so the
    // truncation below is the budget's doing.
    let (root, sdk, cache) = roots();
    let control = run_session(ServerConfig::new(root, sdk, cache), fixture.io.clone());
    println!("R1-CONFIG-LOAD-BUDGET control {control:?}");
    assert!(!control.truncated, "the default budget fits the fixture");
    assert!(control.complete);
    assert_eq!(control.files, 2, "page + helper");
    assert_eq!(control.loaded, control.targets);

    // Zero files: the preload reads nothing, says so, and the client still gets
    // a working handshake it can decide what to do with.
    let (root, sdk, cache) = roots();
    let truncated = run_session(
        ServerConfig::new(root, sdk, cache).with_load_budget(LoadBudget {
            max_files: 0,
            max_dirs: 1024,
            max_rounds: 4,
            ..LoadBudget::default()
        }),
        fixture.io.clone(),
    );
    println!("R1-CONFIG-LOAD-BUDGET zero-file-budget {truncated:?}");
    assert!(
        truncated.truncated,
        "a spent budget is reported, not hidden: {truncated:?}"
    );
    assert!(
        !truncated.complete,
        "a truncated load must not claim a complete project table: {truncated:?}"
    );
    assert_eq!(truncated.files, 0, "no file was read: {truncated:?}");
    assert_eq!(truncated.targets, 2, "the enumeration still happened");
    assert_eq!(
        truncated.failures, 0,
        "a refusal is not a failure: {truncated:?}"
    );
}
