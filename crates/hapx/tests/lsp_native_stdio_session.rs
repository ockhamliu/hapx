//! The stdio session, end to end: the real `hapx serve lsp --experimental`
//! child, real pipes, no sleeps (design §8.4; the W5 round's Parts 2 and 3).
//!
//! Two claims can only be made against a real process with real pipes, and both
//! are defects a hermetic in-memory session cannot show:
//!
//! 1. **A failure exits.** An `initialize` the server cannot serve is answered
//!    with an error response and then ends the session (`R1-INIT-FAILURE-RESPONSE`).
//!    On stdio the process must then *return* — non-zero, the repository's
//!    convention — and not wait for the client to close the input pipe. Waiting
//!    there is a process that neither answers nor exits, because the reader
//!    thread is parked in `read` on a pipe the client keeps open and nothing
//!    can ever unblock it. The client in this test keeps its stdin open for the
//!    whole test, which is exactly that state.
//! 2. **A dropped notification is visible and harmless.** A malformed
//!    notification is dropped (not fatal), the client is told through a
//!    `window/logMessage` notification, and the session keeps answering — over
//!    the real stream, where a trace that had been written as raw bytes instead
//!    of a framed message would corrupt every frame after it. The client here
//!    reads frames with `Message::read`, so a corrupted stream fails the test
//!    rather than being papered over.
//!
//! This file used to spawn the removed standalone `arkts-lsp` binary with
//! `--project-root`/`--sdk-root`/`--cache-root`; it now drives the workspace
//! `hapx` binary (`CARGO_BIN_EXE_hapx`) through the one product entry, with
//! [`HapxSession`] supplying the hermetic toolchain/cache/state environment
//! Nothing else is executed, nothing sleeps, and the only waits
//! are failure detectors around messages a live server sends at once.

use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use lsp_server::{Message, Notification, Request, RequestId};
use std::io::Write;

use arkts_lsp_test_support::coords::{location_in, offset_at, position_at, position_of};
use arkts_lsp_test_support::hapx_session::HapxSession;
use arkts_lsp_test_support::protocol::{did_change, did_open};
use arkts_lsp_test_support::sdk_fixture::{
    ABILITY_DECLARATION, ABILITY_DECLARATION_NAME, ABILITY_DECLARATION_REL, EXAMPLE_KIT,
    EXAMPLE_KIT_NAME, KIT_PAGE, MISSING_KIT_PAGE, PAGE_REL, SdkFixture,
};

/// How long one expected message — or the process's exit — is waited for.
///
/// A failure detector, not a synchronisation delay: a live server answers at
/// once, and only the defect these tests pin (a session that waits on a reader
/// which cannot finish, or a trace that was never sent) waits at all.
const FAILURE_WAIT: Duration = Duration::from_secs(30);

/// The `binder-duplicate-const` diagnostics project, which still lives in the
/// language server's own test tree — that crate owns the case — so this process
/// test names it across crates rather than duplicating the project. It is read
/// from its checkout read-only and served through a hermetic
/// [`HapxSession`]'s toolchain/cache/state environment.
fn fixture_project() -> PathBuf {
    // Canonical, because the server canonicalises the project root it is given:
    // a URI built from the `../`-relative checkout path would not compare equal
    // to the one an answer carries.
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../arkts/lsp/tests/fixtures/diagnostics/binder-duplicate-const/project")
        .canonicalize()
        .expect("the binder-duplicate-const fixture is in the arkts-lsp crate")
}

/// A hermetic hapx session serving `fixture` below its own project root and
/// registered toolchain SDK.
fn session_for(fixture: SdkFixture) -> HapxSession {
    let mut session = HapxSession::new();
    session
        .materialize(fixture)
        .expect("the fixture materializes");
    session
}

fn fixture_path() -> PathBuf {
    fixture_project().join("entry/src/main/ets/pages/Index.ets")
}

/// The duplicate-name diagnostic the fixture declares (case.json).
const DUPLICATE_NAME: i32 = 3005;

/// The server binary, speaking framed LSP over its own stdin and stdout.
///
/// The child's stdin is kept open for the whole test — that is the client the
/// failure path must not wait for — and its stdout is read on a thread, so a
/// test can wait for one frame with a deadline instead of blocking on a pipe
/// that a hung server never closes.
struct StdioChild {
    child: Child,
    stdin: ChildStdin,
    frames: Receiver<Message>,
    closed: Receiver<()>,
    /// Set when the reader loop ended on a **frame error** rather than on EOF:
    /// the observable form of a corrupted stdout stream. A server that wrote a
    /// trace as raw bytes would trip this, where a client reading with
    /// `Message::read` might otherwise just see the stream end early.
    corrupt: Receiver<()>,
    reader: JoinHandle<()>,
}

impl StdioChild {
    /// Start `hapx serve lsp --experimental` on `project_root`, with the
    /// toolchain/cache/state environment `session` owns, plus any extra CLI
    /// arguments.
    fn start(session: &HapxSession, project_root: &Path, extra_args: &[&str]) -> StdioChild {
        let mut child = session
            .command_for_project(
                Path::new(env!("CARGO_BIN_EXE_hapx")),
                project_root,
                extra_args,
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the hapx binary starts");
        let stdin = child.stdin.take().expect("the child's stdin pipe");
        let stdout = child.stdout.take().expect("the child's stdout pipe");
        let (frames_sender, frames) = channel();
        let (closed, closed_rx) = channel();
        let (corrupt, corrupt_rx) = channel();
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            // EOF (the process closed stdout) ends the loop. A frame this
            // client cannot parse is a different event and is recorded as
            // such: either way the stream is over.
            loop {
                match Message::read(&mut reader) {
                    Ok(Some(message)) => {
                        if frames_sender.send(message).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(_) => {
                        let _ = corrupt.send(());
                        break;
                    }
                }
            }
            let _ = closed.send(());
        });
        StdioChild {
            child,
            stdin,
            frames,
            closed: closed_rx,
            corrupt: corrupt_rx,
            reader,
        }
    }

    fn send(&mut self, message: &Message) {
        message
            .write(&mut self.stdin)
            .expect("the request is written to the child");
        self.stdin.flush().expect("the pipe flushes");
    }

    /// The next frame the server sent, within the failure detector.
    fn next_frame(&self) -> Message {
        self.frames
            .recv_timeout(FAILURE_WAIT)
            .unwrap_or_else(|error| panic!("no frame arrived within {FAILURE_WAIT:?}: {error}"))
    }

    /// The next frame matching `predicate`, within the failure detector.
    ///
    /// The session sends more than the answer a test is waiting for — the
    /// watcher registration arrives between the handshake and the first
    /// notification, and a trace may arrive before a response — so the waits
    /// that are about *a* frame select it instead of assuming the order. The
    /// deadline is the same failure detector, so a frame that never arrives is
    /// a failure, not a hang.
    fn next_frame_matching(&self, what: &str, predicate: impl Fn(&Message) -> bool) -> Message {
        let deadline = std::time::Instant::now() + FAILURE_WAIT;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let message = self.frames.recv_timeout(remaining).unwrap_or_else(|error| {
                panic!("no frame for {what} arrived within {FAILURE_WAIT:?}: {error}")
            });
            if predicate(&message) {
                return message;
            }
        }
    }

    /// Wait until the server has closed its stdout, i.e. the process is on its
    /// way out. Kills the child and fails when it does not, so a hung server
    /// reds this test instead of hanging it — and does not outlive it either.
    fn expect_stdout_closed(&mut self) {
        if self.closed.recv_timeout(FAILURE_WAIT).is_ok() {
            return;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!(
            "the server did not exit within {FAILURE_WAIT:?} while the client kept its input \
             pipe open"
        );
    }

    /// Assert that stdout was nothing but well-formed frames: the reader loop
    /// ended on EOF, never on a frame this client could not parse. Call after
    /// [`expect_stdout_closed`](Self::expect_stdout_closed) — the reader reports
    /// a corruption before it reports the close.
    fn assert_stream_was_framed(&self) {
        assert!(
            self.corrupt.try_recv().is_err(),
            "the server's stdout was a stream of framed LSP messages"
        );
    }

    /// The exit status, and everything the process wrote to stderr.
    fn finish(self) -> (std::process::ExitStatus, String) {
        let StdioChild {
            child,
            reader,
            stdin,
            ..
        } = self;
        drop(stdin);
        let output = child
            .wait_with_output()
            .expect("the child is waited for after its stdout closed");
        let _ = reader.join();
        (
            output.status,
            String::from_utf8_lossy(&output.stderr).into_owned(),
        )
    }
}

fn initialize(id: i32) -> Message {
    Message::Request(Request::new(
        RequestId::from(id),
        "initialize".to_string(),
        lsp_types::InitializeParams {
            capabilities: lsp_types::ClientCapabilities::default(),
            ..lsp_types::InitializeParams::default()
        },
    ))
}

fn shutdown(id: i32) -> Message {
    Message::Request(Request::new(
        RequestId::from(id),
        "shutdown".to_string(),
        serde_json::Value::Null,
    ))
}

fn exit() -> Message {
    Message::Notification(Notification::new(
        "exit".to_string(),
        serde_json::Value::Null,
    ))
}

// ----------------------------------------------------- SDK navigation helpers

/// `textDocument/didOpen` of `path` with `text`, reusing the shared driver:
/// the canonical `did_open` takes the URI, so this only spells the path.
fn open_page(path: &Path, text: &str) -> Message {
    did_open(&arkts_lsp::text::path_to_uri(path), 1, text)
}

/// `textDocument/didChange` replacing the whole of `path`'s text at `version`,
/// reusing the shared driver.
fn replace_page(path: &Path, version: i32, text: &str) -> Message {
    did_change(
        &arkts_lsp::text::path_to_uri(path),
        version,
        vec![lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.to_string(),
        }],
    )
}

/// `textDocument/definition` at `position` of `path`.
fn definition(path: &Path, id: i32, position: lsp_types::Position) -> Message {
    Message::Request(Request::new(
        RequestId::from(id),
        "textDocument/definition".to_string(),
        lsp_types::GotoDefinitionParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: arkts_lsp::text::path_to_uri(path)
                        .parse()
                        .expect("fixture uri"),
                },
                position,
            },
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            partial_result_params: lsp_types::PartialResultParams::default(),
        },
    ))
}

/// `textDocument/references` at `position` of `path`.
fn references(path: &Path, id: i32, position: lsp_types::Position) -> Message {
    Message::Request(Request::new(
        RequestId::from(id),
        "textDocument/references".to_string(),
        lsp_types::ReferenceParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: arkts_lsp::text::path_to_uri(path)
                        .parse()
                        .expect("fixture uri"),
                },
                position,
            },
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            partial_result_params: lsp_types::PartialResultParams::default(),
            context: lsp_types::ReferenceContext {
                include_declaration: true,
            },
        },
    ))
}

/// `textDocument/rename` at `position` of `path`.
fn rename(path: &Path, id: i32, position: lsp_types::Position, new_name: &str) -> Message {
    Message::Request(Request::new(
        RequestId::from(id),
        "textDocument/rename".to_string(),
        lsp_types::RenameParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: arkts_lsp::text::path_to_uri(path)
                        .parse()
                        .expect("fixture uri"),
                },
                position,
            },
            new_name: new_name.to_string(),
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
        },
    ))
}

/// The reference ranges of the answer to `id`, exact and ascending.
fn reference_ranges(server: &mut StdioChild, id: i32) -> Vec<lsp_types::Range> {
    let Message::Response(response) =
        server.next_frame_matching("the references answer", |message| {
            matches!(message, Message::Response(response) if response.id == RequestId::from(id))
        })
    else {
        panic!("the references request is answered");
    };
    let value = response
        .response_result
        .expect("the references request succeeds");
    let mut locations: Vec<lsp_types::Location> =
        serde_json::from_value(value).expect("a reference list");
    locations.sort_by_key(|location| (location.range.start.line, location.range.start.character));
    locations
        .into_iter()
        .map(|location| location.range)
        .collect()
}

/// The edits of the answer to a `textDocument/rename` request `id`, ascending.
fn rename_edits(server: &mut StdioChild, id: i32) -> Vec<(lsp_types::Range, String)> {
    let Message::Response(response) = server.next_frame_matching("the rename answer", |message| {
        matches!(message, Message::Response(response) if response.id == RequestId::from(id))
    }) else {
        panic!("the rename request is answered");
    };
    let value = response
        .response_result
        .expect("the rename request succeeds");
    let edit: lsp_types::WorkspaceEdit = serde_json::from_value(value).expect("a workspace edit");
    let mut edits: Vec<(lsp_types::Range, String)> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flatten()
        .map(|edit| (edit.range, edit.new_text))
        .collect();
    edits.sort_by_key(|(range, _)| (range.start.line, range.start.character));
    edits
}

/// `initialize` + `initialized`, asserting the handshake completes.
fn handshake(server: &mut StdioChild) {
    server.send(&initialize(1));
    let Message::Response(response) = server.next_frame_matching("the initialize answer", |message| {
        matches!(message, Message::Response(response) if response.id == RequestId::from(1))
    }) else {
        panic!("the initialize is answered with a response");
    };
    assert!(
        response.response_result.is_ok(),
        "the handshake completes: {:?}",
        response.response_result
    );
    server.send(&Message::Notification(Notification::new(
        "initialized".to_string(),
        lsp_types::InitializedParams {},
    )));
}

/// The answer to the definition request `id`, as a flat location list.
fn definition_locations(server: &mut StdioChild, id: i32) -> Vec<lsp_types::Location> {
    let Message::Response(response) = server.next_frame_matching("the definition answer", |message| {
        matches!(message, Message::Response(response) if response.id == RequestId::from(id))
    }) else {
        panic!("the definition request is answered");
    };
    let value = response
        .response_result
        .expect("the definition request succeeds");
    parse_definition_locations(value)
}

fn parse_definition_locations(value: serde_json::Value) -> Vec<lsp_types::Location> {
    if value.is_null() {
        return Vec::new();
    }
    let response: lsp_types::GotoDefinitionResponse =
        serde_json::from_value(value).expect("a definition result");
    match response {
        lsp_types::GotoDefinitionResponse::Scalar(location) => vec![location],
        lsp_types::GotoDefinitionResponse::Array(locations) => locations,
        other => panic!("expected locations, got {other:?}"),
    }
}

/// Input publication can cancel a read; require a successful reissued answer
/// before checking its locations, with a bounded retry budget.
fn definition_after_input_changes(
    server: &mut StdioChild,
    path: &Path,
    first_id: i32,
    position: lsp_types::Position,
) -> Vec<lsp_types::Location> {
    for id in first_id..first_id + 8 {
        server.send(&definition(path, id, position));
        let Message::Response(response) = server.next_frame_matching("the definition answer", |message| {
            matches!(message, Message::Response(response) if response.id == RequestId::from(id))
        }) else {
            panic!("the definition request is answered");
        };
        match response.response_result {
            Ok(value) => return parse_definition_locations(value),
            Err(error) if error.code == lsp_server::ErrorCode::ContentModified as i32 => {
                eprintln!("definition request {id} cancelled: {}", error.message);
            }
            Err(error) => panic!("the definition request failed: {error:?}"),
        }
    }
    panic!("the definition was cancelled on all eight attempts");
}

/// `shutdown` + `exit`, then the process's exit status and stderr — asserting
/// the stream was framed, the process exited zero, and nothing hung.
fn finish_cleanly(mut server: StdioChild, shutdown_id: i32) -> String {
    server.send(&shutdown(shutdown_id));
    let Message::Response(response) =
        server.next_frame_matching("the shutdown answer", |message| {
            matches!(message, Message::Response(response) if response.id == RequestId::from(shutdown_id))
        })
    else {
        panic!("the shutdown is answered");
    };
    assert!(response.response_result.is_ok(), "the session shuts down");
    server.send(&exit());
    server.expect_stdout_closed();
    server.assert_stream_was_framed();
    let (status, stderr) = server.finish();
    assert!(
        status.success(),
        "a clean session exits zero: {status:?} stderr={stderr}"
    );
    stderr
}

/// An `initialize` the server cannot serve ends the session — and on stdio the
/// **process** ends too, with a non-zero status, while the client keeps its
/// input pipe open and sends nothing more.
///
/// Mutation evidence: restoring the unconditional `IoThreads::join()` (i.e.
/// waiting for the reader thread as well) makes this test fail at
/// `expect_stdout_closed` after [`FAILURE_WAIT`]: the reader is parked in `read`
/// on the open pipe for the whole test, so there is no faster honest red — the
/// red *is* the wait, and the timeout is the failure detector.
///
///  narrowed what a failure is: a directory with **no** manifest now
/// initializes as a detached file service (`tests/detached_workspace.rs`), so
/// this fixture uses the failure that remains — a `build-profile.json5` that
/// exists and cannot be used.
#[test]
fn an_initialize_failure_exits_without_waiting_for_the_client_to_close_the_pipe() {
    // A project `hapx` builds a plan for but the *server* refuses: the module's
    // `srcPath` escapes the project root, which hapx's own discovery tolerates
    // and `ProjectModel` rejects. That is what makes the failure an
    // `initialize` error rather than a pre-transport usage error — a project
    // hapx itself rejects exits before stdout exists at all, which
    // `lsp_native_process.rs::native_reports_a_directory_that_is_not_a_project`
    // pins instead.
    let session = HapxSession::new();
    // The escaping module directory exists; what the server refuses is the
    // manifest, not a missing directory.
    std::fs::create_dir_all(session.project_root.join("../outside/entry/src/main/ets"))
        .expect("the escaping module directory");
    std::fs::write(
        session.project_root.join("build-profile.json5"),
        "{ modules: [{ name: 'entry', srcPath: '../outside' }] }",
    )
    .expect("the escaping project profile");
    let mut server = StdioChild::start(&session, &session.project_root, &[]);

    server.send(&initialize(1));
    let Message::Response(response) = server.next_frame() else {
        panic!("the initialize is answered with a response");
    };
    let error = response
        .response_result
        .expect_err("a project the server cannot use is an initialize error");
    println!(
        "STDIO-SESSION initialize failure: code={} message={}",
        error.code, error.message
    );
    assert_eq!(
        error.code,
        lsp_server::ErrorCode::InternalError as i32,
        "the failure is the server's: {error:?}"
    );
    assert!(
        error.message.starts_with("initialize failed:"),
        "the client is told why: {}",
        error.message
    );

    // The client says nothing more and does not close its stdin: the process
    // must still exit.
    server.expect_stdout_closed();
    let (status, stderr) = server.finish();
    assert!(
        !status.success(),
        "a failed session exits non-zero: {status:?}"
    );
    assert_eq!(
        status.code(),
        Some(1),
        "the binary propagates the failure as the repository's convention does: {status:?}"
    );
    assert!(
        stderr.contains("initialize failed:"),
        "the diagnosis also reaches the operator's stderr: {stderr}"
    );
}

/// A malformed notification is dropped, traced and survived **over the real
/// stream**: the trace is a framed `window/logMessage`, and the request after it
/// is answered with the document the session already had.
///
/// Mutation evidence: restoring the `?` on `textDocument/didChange` ends the
/// session, so `next_frame` sees the initialize's answer and then nothing (the
/// process exits and the stream closes) — this test fails at the trace wait.
#[test]
fn a_malformed_notification_is_traced_and_the_session_keeps_answering_over_stdio() {
    let session = HapxSession::new();
    let mut server = StdioChild::start(&session, &fixture_project(), &[]);

    server.send(&initialize(1));
    assert!(
        matches!(&server.next_frame(), Message::Response(response) if response.response_result.is_ok()),
        "the handshake completes"
    );
    server.send(&Message::Notification(Notification::new(
        "initialized".to_string(),
        lsp_types::InitializedParams {},
    )));
    // the fixture has no SDK, so the session's
    // first trace is that it indexed no SDK package. It is consumed here because
    // this test reads the **next** logMessage as the malformed-notification
    // trace; the notice itself is pinned by
    // `detached_workspace.rs::an_attached_project_without_a_discoverable_sdk_accuses_no_ambient_names`.
    let Message::Notification(notice) = server.next_frame_matching("the SDK notice", |message| {
        matches!(message, Message::Notification(notification) if notification.method == "window/logMessage")
    }) else {
        panic!("the notice is a notification");
    };
    assert!(
        notice
            .params
            .get("message")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|text| text.contains("indexed no SDK package")),
        "the fixture's only handshake trace is the SDK context it never read: {notice:?}"
    );
    server.send(&Message::Notification(Notification::new(
        "textDocument/didOpen".to_string(),
        lsp_types::DidOpenTextDocumentParams {
            text_document: lsp_types::TextDocumentItem {
                uri: arkts_lsp::text::path_to_uri(&fixture_path())
                    .parse()
                    .expect("fixture uri"),
                language_id: "arkts".to_string(),
                version: 1,
                text: std::fs::read_to_string(fixture_path()).expect("fixture text"),
            },
        },
    )));
    // The malformed one: `null` is not `DidChangeTextDocumentParams`.
    server.send(&Message::Notification(Notification::new(
        "textDocument/didChange".to_string(),
        serde_json::Value::Null,
    )));

    let Message::Notification(trace) = server.next_frame_matching("the trace", |message| {
        matches!(message, Message::Notification(notification) if notification.method == "window/logMessage")
    }) else {
        panic!("the trace is a notification");
    };
    assert_eq!(
        trace.method, "window/logMessage",
        "the trace is a standard LSP notification"
    );
    let params: lsp_types::LogMessageParams =
        serde_json::from_value(trace.params).expect("logMessage params");
    println!("STDIO-SESSION trace: {}", params.message);
    assert!(
        params.message.contains("textDocument/didChange")
            && params.message.contains("did not parse"),
        "the trace names the notification and the reason: {}",
        params.message
    );

    server.send(&Message::Request(Request::new(
        RequestId::from(2),
        "textDocument/diagnostic".to_string(),
        lsp_types::DocumentDiagnosticParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: arkts_lsp::text::path_to_uri(&fixture_path())
                    .parse()
                    .expect("fixture uri"),
            },
            identifier: None,
            previous_result_id: None,
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            partial_result_params: lsp_types::PartialResultParams::default(),
        },
    )));
    let Message::Response(response) = server.next_frame_matching("the diagnostic answer", |message| {
        matches!(message, Message::Response(response) if response.id == RequestId::from(2))
    }) else {
        panic!("the request after the dropped notification is answered");
    };
    let result: lsp_types::DocumentDiagnosticReportResult = serde_json::from_value(
        response
            .response_result
            .expect("the session answers after the drop"),
    )
    .expect("a diagnostic report");
    let lsp_types::DocumentDiagnosticReportResult::Report(
        lsp_types::DocumentDiagnosticReport::Full(full),
    ) = result
    else {
        panic!("a full report: {result:?}");
    };
    let codes: Vec<i32> = full
        .full_document_diagnostic_report
        .items
        .iter()
        .filter_map(|item| match item.code.as_ref() {
            Some(lsp_types::NumberOrString::Number(code)) => Some(*code),
            _ => None,
        })
        .collect();
    assert_eq!(
        codes,
        vec![DUPLICATE_NAME],
        "the session is still serving the document it opened: {codes:?}"
    );

    server.send(&shutdown(3));
    let Message::Response(response) = server.next_frame_matching("the shutdown answer", |message| {
        matches!(message, Message::Response(response) if response.id == RequestId::from(3))
    }) else {
        panic!("the shutdown is answered");
    };
    assert!(response.response_result.is_ok(), "the session shuts down");
    server.send(&exit());
    server.expect_stdout_closed();
    let (status, stderr) = server.finish();
    assert!(
        status.success(),
        "a clean session exits zero: {status:?} stderr={stderr}"
    );
}

// ------------------------------------------------------- SDK navigation, real

/// The SDK-navigation closure over the **real binary and real pipes**: a kit
/// import navigates into the SDK declaration file, the declaration is never
/// `didOpen`-ed, and the process answers, shuts down and exits zero with no
/// sleeps and no unframed byte on stdout.
///
/// This is the process-level twin of
/// `protocol_sdk_navigation.rs::a_kit_import_navigates_into_the_sdk_declaration`;
/// both drive the shared `SdkFixture`, so the two levels cannot test different
/// trees.
#[test]
fn a_stdio_session_navigates_a_kit_import_into_the_sdk_declaration() {
    let session = session_for(SdkFixture::kit_import());
    let page = session.page_path();
    let declaration = session.sdk_path(ABILITY_DECLARATION_REL);
    let expected = location_in(
        &arkts_lsp::text::path_to_uri(&declaration),
        ABILITY_DECLARATION,
        "ability",
        0,
    );
    let mut server = StdioChild::start(&session, &session.project_root, &[]);
    handshake(&mut server);
    // The project page is the only document the client opens; the SDK
    // declaration is never `didOpen`-ed.
    server.send(&open_page(&page, KIT_PAGE));
    server.send(&definition(&page, 2, position_of(KIT_PAGE, "ability", 0)));
    let binding = definition_locations(&mut server, 2);
    server.send(&definition(&page, 3, position_of(KIT_PAGE, "ability", 1)));
    let use_site = definition_locations(&mut server, 3);

    assert_eq!(
        binding,
        vec![expected.clone()],
        "the kit import binding enters the SDK declaration"
    );
    assert_eq!(
        use_site,
        vec![location_in(
            &arkts_lsp::text::path_to_uri(&page),
            KIT_PAGE,
            "ability",
            0
        )],
        "the use site enters the local import binding created by the kit barrel"
    );
    assert!(
        binding[0].uri.as_str() != arkts_lsp::text::path_to_uri(&page),
        "the answer is never the project import site"
    );

    let stderr = finish_cleanly(server, 4);
    println!("STDIO-SESSION kit-definition stderr: {stderr}");
}

/// The answer follows the client's text over the real stream, and a **second**
/// session over the same project and cache roots answers the same declaration:
/// a restart is not a different answer, and the cache root never shadows the
/// SDK.
#[test]
fn a_stdio_session_refreshes_and_a_second_process_answers_the_same_declaration() {
    let session = session_for(SdkFixture::kit_import());
    let page = session.page_path();
    let page_uri = arkts_lsp::text::path_to_uri(&page);
    let binding = location_in(&page_uri, KIT_PAGE, "ability", 0);
    let use_site = position_of(KIT_PAGE, "ability", 1);

    // First process: the import goes away and comes back, so the answer
    // follows the text and never goes stale.
    let mut server = StdioChild::start(&session, &session.project_root, &[]);
    handshake(&mut server);
    server.send(&open_page(&page, KIT_PAGE));
    server.send(&definition(&page, 2, use_site));
    assert_eq!(
        definition_locations(&mut server, 2),
        vec![binding.clone()],
        "the session opens on the local import binding created by the kit barrel"
    );

    server.send(&replace_page(&page, 2, "const total = 0;\n"));
    server.send(&definition(&page, 3, use_site));
    assert!(
        definition_locations(&mut server, 3).is_empty(),
        "the refreshed position names no symbol: no stale SDK location"
    );

    server.send(&replace_page(&page, 3, KIT_PAGE));
    server.send(&definition(&page, 4, use_site));
    assert_eq!(
        definition_locations(&mut server, 4),
        vec![binding.clone()],
        "changing the text back restores the navigation"
    );
    let stderr = finish_cleanly(server, 5);
    println!("STDIO-SESSION refresh stderr: {stderr}");

    // Second process, same roots: the same answer, so the restart (and the
    // cache the first session wrote) is not a different language service.
    let mut server = StdioChild::start(&session, &session.project_root, &[]);
    handshake(&mut server);
    server.send(&open_page(&page, KIT_PAGE));
    server.send(&definition(&page, 2, use_site));
    assert_eq!(
        definition_locations(&mut server, 2),
        vec![binding],
        "a second session answers the same local import binding"
    );
    let stderr = finish_cleanly(server, 3);
    println!("STDIO-SESSION restart stderr: {stderr}");
}

/// A kit that does not exist never fabricates an SDK location over the real
/// stream, and the session keeps serving afterwards.
///
/// The production contract for an unresolved module is the documented in-file
/// fallback to the import binding (`crossfile_navigation.rs`,
/// `unresolved_import_falls_back_to_the_import_binding`): the assertion here is
/// the one the server owes — the answer is `null` or the page's own binding
/// token, never a file the import does not name.
#[test]
fn a_stdio_session_never_fabricates_a_declaration_for_a_missing_kit() {
    let session = session_for(
        SdkFixture::new()
            .declaration("@ohos.ability", ABILITY_DECLARATION)
            .project_file(
                arkts_lsp_test_support::sdk_fixture::PAGE_REL,
                MISSING_KIT_PAGE,
            ),
    );
    let page = session.page_path();
    let sdk_prefix = arkts_lsp::text::path_to_uri(&session.sdk_root);

    let mut server = StdioChild::start(&session, &session.project_root, &[]);
    handshake(&mut server);
    server.send(&open_page(&page, MISSING_KIT_PAGE));
    for location in definition_after_input_changes(
        &mut server,
        &page,
        2,
        position_of(MISSING_KIT_PAGE, "ability", 1),
    ) {
        assert!(
            !location.uri.as_str().starts_with(&sdk_prefix),
            "the missing kit never answers an SDK file: {location:?}"
        );
        assert_eq!(
            location.uri.as_str(),
            arkts_lsp::text::path_to_uri(&page),
            "the only location the server may name is the in-file binding"
        );
    }

    // The session keeps serving: a same-file declaration still resolves.
    assert_eq!(
        definition_after_input_changes(
            &mut server,
            &page,
            20,
            position_of(MISSING_KIT_PAGE, "local", 1),
        ),
        vec![location_in(
            &arkts_lsp::text::path_to_uri(&page),
            MISSING_KIT_PAGE,
            "local",
            0,
        )],
        "the failure did not end the session's useful answers"
    );

    let stderr = finish_cleanly(server, 30);
    println!("STDIO-SESSION missing-kit stderr: {stderr}");
}

// ------------------------------------------------- auto-import over stdio

/// `textDocument/completion` at `position` of `path`.
fn completion(path: &Path, id: i32, position: lsp_types::Position) -> Message {
    Message::Request(Request::new(
        RequestId::from(id),
        "textDocument/completion".to_string(),
        lsp_types::CompletionParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: arkts_lsp::text::path_to_uri(path)
                        .parse()
                        .expect("fixture uri"),
                },
                position,
            },
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            partial_result_params: lsp_types::PartialResultParams::default(),
            context: None,
        },
    ))
}

/// The `textDocument/completion` answer at `id`, as the protocol's list.
fn completion_list(server: &mut StdioChild, id: i32) -> lsp_types::CompletionList {
    let message = server.next_frame_matching("the completion answer", |message| {
        matches!(message, Message::Response(response) if response.id == RequestId::from(id))
    });
    let Message::Response(response) = message else {
        panic!("the completion is answered with a response");
    };
    serde_json::from_value(response.response_result.expect("a completion result"))
        .expect("a completion list")
}

/// **Auto-import, end to end over the real binary's pipes**: the client asks for
/// completion on an unbound SDK name, takes the item's `textEdit` and
/// `additionalTextEdits`, applies them, sends the result back as a `didChange`,
/// and the inserted import resolves with `textDocument/definition` into the SDK
/// declaration. The acceptance criterion is the *definition*, not a label.
///
/// This is the process-level twin of
/// `protocol_import_completion.rs::the_three_import_completions_round_trip_and_their_edits_apply`:
/// both drive the shared `SdkFixture`, so the two levels cannot test different
/// trees.
#[test]
fn a_stdio_session_applies_an_auto_import_and_navigates_it() {
    const PAGE: &str = "const probe = abi";
    let session = session_for(
        SdkFixture::new()
            .declaration(ABILITY_DECLARATION_NAME, ABILITY_DECLARATION)
            .kit(EXAMPLE_KIT_NAME, EXAMPLE_KIT)
            .project_file(PAGE_REL, PAGE),
    );
    let page = session.page_path();
    let declaration = session.sdk_path(ABILITY_DECLARATION_REL);
    let expected = location_in(
        &arkts_lsp::text::path_to_uri(&declaration),
        ABILITY_DECLARATION,
        "ability",
        0,
    );
    let mut server = StdioChild::start(&session, &session.project_root, &[]);
    handshake(&mut server);
    // The project page is the only document the client ever opens.
    server.send(&open_page(&page, PAGE));

    server.send(&completion(&page, 2, position_at(PAGE, PAGE.len())));
    let list = completion_list(&mut server, 2);
    let item = list
        .items
        .iter()
        .find(|item| item.filter_text.as_deref() == Some("ability"))
        .expect("the unbound SDK name is offered");
    assert_eq!(
        item.label_details
            .as_ref()
            .and_then(|details| details.description.as_deref()),
        Some("from '@kit.ExampleKit'")
    );
    let lsp_types::CompletionTextEdit::Edit(replacement) = item
        .text_edit
        .as_ref()
        .expect("the item replaces the identifier")
    else {
        panic!("a plain text edit is expected");
    };
    let import = item
        .additional_text_edits
        .as_ref()
        .expect("the import edit is in the initial answer")[0]
        .clone();

    // Apply the two edits the way a client does (last first), then feed the
    // result back as the document's new text.
    let mut edits = vec![replacement.clone(), import];
    edits
        .sort_by_key(|edit| std::cmp::Reverse((edit.range.start.line, edit.range.start.character)));
    let mut applied = PAGE.to_string();
    for edit in &edits {
        let start = offset_at(PAGE, edit.range.start);
        let end = offset_at(PAGE, edit.range.end);
        applied.replace_range(start..end, &edit.new_text);
    }
    assert_eq!(
        applied,
        "import { ability } from '@kit.ExampleKit';\nconst probe = ability"
    );
    let binding = location_in(&arkts_lsp::text::path_to_uri(&page), &applied, "ability", 0);

    server.send(&replace_page(&page, 2, &applied));
    server.send(&definition(&page, 3, position_of(&applied, "ability", 1)));
    assert_eq!(
        definition_locations(&mut server, 3),
        vec![binding],
        "the use site enters the local import binding created by the kit barrel"
    );
    server.send(&definition(&page, 4, position_of(&applied, "ability", 0)));
    assert_eq!(
        definition_locations(&mut server, 4),
        vec![expected],
        "the applied import binding navigates into the SDK declaration"
    );

    let stderr = finish_cleanly(server, 5);
    println!("STDIO-SESSION auto-import stderr: {stderr}");
}

/// A real stdio session names an object literal's **property symbol**
/// (`R0-OBJECT-PROPERTY-SYMBOL`): definition at the access names the key,
/// references at the key include the access, and rename rewrites exactly the
/// two — over real pipes, so the in-memory protocol answer and the process
/// answer cannot drift apart.
#[test]
fn a_stdio_session_navigates_an_object_property_symbol() {
    let session = HapxSession::new();
    let fixture = fixture_path();
    let mut server = StdioChild::start(&session, &fixture_project(), &[]);
    handshake(&mut server);

    const SOURCE: &str = "const o = { pick: 1 };\nconst v = o.pick;\n";
    let position = |line: u32, character: u32| lsp_types::Position { line, character };
    let range = |start: (u32, u32), end: (u32, u32)| lsp_types::Range {
        start: lsp_types::Position {
            line: start.0,
            character: start.1,
        },
        end: lsp_types::Position {
            line: end.0,
            character: end.1,
        },
    };
    let key = range((0, 12), (0, 16));
    let access = range((1, 12), (1, 16));

    server.send(&open_page(&fixture, SOURCE));

    // `definition` at the access names the literal's key.
    server.send(&definition(&fixture, 40, position(1, 12)));
    let locations = definition_locations(&mut server, 40);
    assert_eq!(
        locations.len(),
        1,
        "one property declaration: {locations:?}"
    );
    assert_eq!(
        locations[0].uri.as_str(),
        arkts_lsp::text::path_to_uri(&fixture)
    );
    assert_eq!(locations[0].range, key);

    // `references` at the key answer the key and the access.
    server.send(&references(&fixture, 41, position(0, 12)));
    assert_eq!(reference_ranges(&mut server, 41), vec![key, access]);

    // `rename` from the access rewrites exactly those two tokens.
    server.send(&rename(&fixture, 42, position(1, 12), "chosen"));
    assert_eq!(
        rename_edits(&mut server, 42),
        vec![(key, "chosen".to_string()), (access, "chosen".to_string())]
    );

    let stderr = finish_cleanly(server, 43);
    println!("STDIO-SESSION object-property stderr: {stderr}");
}

// ------------------------------------------------- workspace diagnostics

/// One `workspace/diagnostic` request, with the previous ids the client holds.
fn workspace_diagnostic(id: i32, previous: Vec<lsp_types::PreviousResultId>) -> Message {
    Message::Request(Request::new(
        RequestId::from(id),
        "workspace/diagnostic".to_string(),
        lsp_types::WorkspaceDiagnosticParams {
            identifier: None,
            previous_result_ids: previous,
            work_done_progress_params: lsp_types::WorkDoneProgressParams {
                work_done_token: Some(lsp_types::NumberOrString::Number(1000 + id)),
            },
            partial_result_params: lsp_types::PartialResultParams::default(),
        },
    ))
}

/// The document reports the answer to `id` carries.
fn workspace_reports(
    server: &mut StdioChild,
    id: i32,
) -> Vec<lsp_types::WorkspaceDocumentDiagnosticReport> {
    let Message::Response(response) =
        server.next_frame_matching("the workspace pull answer", |message| {
            matches!(message, Message::Response(response) if response.id == RequestId::from(id))
        })
    else {
        panic!("the workspace pull is answered with a response");
    };
    let report: lsp_types::WorkspaceDiagnosticReportResult = serde_json::from_value(
        response
            .response_result
            .expect("the workspace pull succeeds"),
    )
    .expect("a workspace report");
    match report {
        lsp_types::WorkspaceDiagnosticReportResult::Report(report) => report.items,
        other => panic!("expected a full workspace report, got {other:?}"),
    }
}

/// Over a **real process**, `workspace/diagnostic` reports the project's
/// closed check targets (not only the open buffers), the closed report says
/// `version: null`, its result id round-trips as `Unchanged`, and the session
/// exits zero with a framed stream.
///
/// This is the process-level twin of
/// `protocol_m1.rs::incremental_changes_and_workspace_diagnostics_follow_document_lifecycle`:
/// the same contract, driven over real pipes instead of an in-memory channel,
/// with the client having opened **nothing**.
#[test]
fn a_stdio_workspace_pull_reports_the_projects_closed_targets() {
    let session = HapxSession::new();
    let mut server = StdioChild::start(&session, &fixture_project(), &[]);
    handshake(&mut server);

    // Nothing is open: every report is a closed-file report.
    server.send(&workspace_diagnostic(10, Vec::new()));
    let reports = workspace_reports(&mut server, 10);
    let expected_uri = arkts_lsp::text::path_to_uri(&fixture_path());
    let (result_id, items) = match reports.as_slice() {
        [lsp_types::WorkspaceDocumentDiagnosticReport::Full(report)] => {
            assert_eq!(report.uri.as_str(), expected_uri);
            assert_eq!(
                report.version, None,
                "a closed target is reported without a version"
            );
            (
                report
                    .full_document_diagnostic_report
                    .result_id
                    .clone()
                    .expect("a workspace result id"),
                report.full_document_diagnostic_report.items.clone(),
            )
        }
        other => panic!("expected one full report for the closed target, got {other:?}"),
    };
    assert!(
        items.iter().any(|diagnostic| {
            diagnostic.code == Some(lsp_types::NumberOrString::Number(DUPLICATE_NAME))
        }),
        "the closed project target keeps its diagnostic over the real stream: {items:?}"
    );

    // The id round-trips: a repeat pull with it is the protocol's `Unchanged`.
    server.send(&workspace_diagnostic(
        11,
        vec![lsp_types::PreviousResultId {
            uri: expected_uri.parse().expect("a URI"),
            value: result_id,
        }],
    ));
    let reports = workspace_reports(&mut server, 11);
    match reports.as_slice() {
        [lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(report)] => {
            assert_eq!(report.version, None);
        }
        other => panic!("expected one unchanged report, got {other:?}"),
    }

    let stderr = finish_cleanly(server, 12);
    println!("STDIO-SESSION workspace-diagnostics stderr: {stderr}");
}

/// A configured session logs its memory summary through the client's own log
/// channel, and its counted-heap reading proves the binary itself registered
/// the accounting allocator.
///
/// The channel matters as much as the content: `window/logMessage` is the one
/// log a real client receives, and the summary is bounded rather than the
/// ~33 KiB structured document. stderr carries none of it here, because this
/// session is not verbose — stdout is the protocol, stderr is the structured
/// channel, and neither is used for the other's job.
#[test]
fn a_configured_session_logs_memory_summaries_through_the_clients_own_log() {
    let session = HapxSession::new();
    let mut server = StdioChild::start(
        &session,
        &fixture_project(),
        &["--memory-stats=detailed", "--memory-stats-interval=200ms"],
    );
    handshake(&mut server);

    let frame = server.next_frame_matching("a memory summary", |message| {
        memory_summary(message).is_some()
    });
    let line = memory_summary(&frame).expect("the frame is a memory summary");

    for needle in [
        "level=detailed",
        "revision=",
        "pid=",
        "rss_bytes=",
        "heap_tracked_live_bytes=",
        "heap_tracked_peak_bytes=",
        "parse_cache_entries=",
        "samples_written=",
        "samples_dropped=",
        "not one request's peak",
    ] {
        assert!(line.contains(needle), "{needle} missing from {line}");
    }
    // The counted reading is a number, not `unavailable`: this real binary
    // registered the counting allocator, and only an unregistered process may
    // report it unavailable.
    assert!(
        !line.contains("heap_tracked_live_bytes=unavailable"),
        "the shipped binary registers the counting allocator: {line}"
    );
    assert!(
        !line.contains("heap_tracked_peak_bytes=unavailable"),
        "the shipped binary registers the counting allocator: {line}"
    );
    let process = line
        .split_whitespace()
        .find_map(|field| field.strip_prefix("pid="))
        .and_then(|pid| pid.parse::<u32>().ok())
        .expect("the summary names the process");
    assert_ne!(process, 0, "the summary names this process: {line}");
    assert!(
        line.len() <= 512,
        "a rate-limited log is bounded in bytes too: {} bytes: {line}",
        line.len()
    );

    let stderr = finish_cleanly(server, 2);
    assert!(
        !stderr.contains("hapx-lsp memory"),
        "a non-verbose session logs the summary on the protocol channel only: {stderr}"
    );
}

/// A session that did not ask for memory statistics logs none at all, over
/// several intervals of the level the test above enables.
///
/// The absence is *measured*: the test watches the client's frame stream for
/// longer than two intervals of the configured case, so "nothing arrived" is a
/// negative result rather than a race the test won.
#[test]
fn an_off_session_logs_no_memory_summary() {
    let session = HapxSession::new();
    let mut server = StdioChild::start(&session, &fixture_project(), &[]);
    handshake(&mut server);

    let deadline = Instant::now() + Duration::from_millis(700);
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        match server.frames.recv_timeout(remaining) {
            Ok(frame) => assert!(
                memory_summary(&frame).is_none(),
                "an off session builds no sampler, so it logs no summary: {frame:?}"
            ),
            Err(_) => break,
        }
    }

    let stderr = finish_cleanly(server, 2);
    assert!(
        !stderr.contains("hapx-lsp memory"),
        "an off session writes no summary anywhere: {stderr}"
    );
}

/// The summary line a frame carries, when the frame is a memory log.
fn memory_summary(message: &Message) -> Option<String> {
    let Message::Notification(notification) = message else {
        return None;
    };
    if notification.method != "window/logMessage" {
        return None;
    }
    let params: lsp_types::LogMessageParams =
        serde_json::from_value(notification.params.clone()).ok()?;
    params
        .message
        .starts_with("hapx-lsp memory")
        .then_some(params.message)
}

// ------------------------------------------------ file rename over stdio

/// The file-rename fixture from the language server's own test tree: a small
/// ArkTS project whose static relative imports and re-exports resolve.
fn file_rename_fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../arkts/lsp/tests/fixtures/lsp/file-rename/project")
        .canonicalize()
        .expect("the file-rename fixture is in the arkts-lsp crate")
}

/// `initialize` with a client that opted into `workspace.fileOperations.willRename`.
fn initialize_with_will_rename(id: i32) -> Message {
    Message::Request(Request::new(
        RequestId::from(id),
        "initialize".to_string(),
        lsp_types::InitializeParams {
            capabilities: lsp_types::ClientCapabilities {
                workspace: Some(lsp_types::WorkspaceClientCapabilities {
                    file_operations: Some(lsp_types::WorkspaceFileOperationsClientCapabilities {
                        will_rename: Some(true),
                        ..lsp_types::WorkspaceFileOperationsClientCapabilities::default()
                    }),
                    ..lsp_types::WorkspaceClientCapabilities::default()
                }),
                ..lsp_types::ClientCapabilities::default()
            },
            ..lsp_types::InitializeParams::default()
        },
    ))
}

/// A real stdio process advertises the negotiated static filter and answers
/// `workspace/willRenameFiles` with the same relative-import edit the
/// in-memory protocol suite applies. This is the stdio half of the file-operation
/// coverage; the shared `hapx lsp-host` technical preview does not serve file
/// operations and advertises no file-operation capability.
#[test]
fn a_stdio_session_negotiates_and_answers_file_rename() {
    let temp = tempfile::tempdir().expect("tempdir");
    let project = temp.path().join("project");
    arkts_lsp_test_support::fixtures::copy_dir(&file_rename_fixture(), &project);
    let session = HapxSession::new();
    let mut server = StdioChild::start(&session, &project, &[]);

    server.send(&initialize_with_will_rename(1));
    let Message::Response(response) =
        server.next_frame_matching("the initialize answer", |message| {
            matches!(message, Message::Response(response) if response.id == RequestId::from(1))
        })
    else {
        panic!("the initialize is answered with a response");
    };
    let result: serde_json::Value = response.response_result.expect("initialize succeeds");
    assert_eq!(
        result["capabilities"]["workspace"]["fileOperations"]["willRename"]["filters"][0]["pattern"]
            ["glob"],
        serde_json::json!("**/*.{ets,ts,js}"),
        "the stdio initialize result advertises the negotiated file-rename filter"
    );
    server.send(&Message::Notification(Notification::new(
        "initialized".to_string(),
        lsp_types::InitializedParams {},
    )));

    let old = project.join("entry/src/main/ets/common/Util.ets");
    let new = project.join("entry/src/main/ets/common/Core.ets");
    server.send(&Message::Request(Request::new(
        RequestId::from(40),
        "workspace/willRenameFiles".to_string(),
        lsp_types::RenameFilesParams {
            files: vec![lsp_types::FileRename {
                old_uri: arkts_lsp::text::path_to_uri(&old),
                new_uri: arkts_lsp::text::path_to_uri(&new),
            }],
        },
    )));
    let Message::Response(response) = server.next_frame_matching("the file-rename answer", |message| {
        matches!(message, Message::Response(response) if response.id == RequestId::from(40))
    }) else {
        panic!("the file rename is answered with a response");
    };
    let edit: lsp_types::WorkspaceEdit =
        serde_json::from_value(response.response_result.expect("the file rename succeeds"))
            .expect("a WorkspaceEdit");
    let edits: Vec<(lsp_types::Range, String)> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flatten()
        .map(|edit| (edit.range, edit.new_text))
        .collect();
    assert!(
        edits
            .iter()
            .any(|(_, text)| text == "../common/Core" || text == "../common/Core.ets"),
        "the stdio answer rewrites the import specifiers: {edits:?}"
    );

    let stderr = finish_cleanly(server, 41);
    println!("STDIO-SESSION file-rename stderr: {stderr}");
}
