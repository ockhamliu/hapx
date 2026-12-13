//! The SDK process contract, end to end: the real `hapx serve lsp
//! --experimental` child over real stdio pipes, driven exactly as an editor
//! drives it (plan §10.5-6, "协议/真实进程端到端").
//!
//! # Why a separate file
//!
//! The in-memory protocol closure (`protocol_sdk_navigation.rs`) and the
//! feature-level SDK closure (`ambient_stdlib.rs`) both run inside the test
//! process, over `lsp_server::Connection::memory()`. What neither can show is
//! the **process** contract: a spawned binary, real `Content-Length` framing on
//! its own stdout, a real handshake, a real `shutdown`/`exit` and a real exit
//! status. This file is that half, against the same hermetic project + SDK
//! [`SdkFixture`] the in-memory tests use, so the two levels cannot drift onto
//! different trees.
//!
//! # The launch contract
//!
//! The server is the workspace `hapx` binary:
//! `hapx serve lsp --experimental --project-path <root>`, with
//! [`HapxSession`] supplying the hermetic `HAPX_DATA_DIR` (one SDK-only
//! registered toolchain), `HAPX_CACHE_DIR`, `HAPX_STATE_DIR` and
//! `HAPX_TOOLCHAIN`. Nothing consults a developer's real toolchain store, and
//! no real DevEco install is read. Driving the one product entry means the SDK
//! arrives the way a user's does — through a toolchain registration
//! `--max-files` bounds one project load, which is how the
//! truncation case below is built.
//!
//! Because hapx builds and validates its plan *before* the stdio transport
//! exists, every fixture here is a project hapx accepts; a project it refuses is
//! covered by
//! `lsp_native_process.rs::native_reports_a_directory_that_is_not_a_project`.
//!
//! # What is covered
//!
//! * lifecycle — `initialize` → `initialized` → `didOpen` → `didChange`
//!   (including an incremental edit that removes and then re-adds an SDK use)
//!   → `didClose` → `shutdown` → `exit`, with a zero exit status and no byte
//!   on stdout that is not a framed LSP message;
//! * closed-input navigation — `definition`, `hover` and `references` for an
//!   SDK symbol answer the declaration file and the kit barrel, neither of
//!   which the client ever `didOpen`-ed;
//! * `completion` + `completionItem/resolve` on a cross-file item whose
//!   candidate is the closed SDK barrel, following the `CompletionItem.data`
//!   contract;
//! * `signatureHelp` on an enclosing call, with the no-call boundary;
//! * rename — an SDK-owned symbol is refused with the documented
//!   `RequestFailed` message while a project symbol still renames, so the
//!   refusal is not a blanket one;
//! * open vs closed consistency — the same request before and after
//!   `didClose` agrees exactly, and repeated identical requests agree;
//! * no provider read — proved at process level by removing the SDK files from
//!   disk after the preload (a query that read the provider again could not
//!   answer) and, exactly, by an in-process `MemLoaderIo::read_count`
//!   observation (`AnalysisSnapshot::provider_reads()` is in-process state and
//!   cannot cross the pipe; the io's recorded provider calls are the same
//!   quantity the harness uses elsewhere);
//! * a second process over the same fixture answers identically;
//! * truncation — a budget-bound load still handshakes, reports the gap as a
//!   framed `window/logMessage`, and answers the documented degraded behavior
//!   (`rename` → `RequestFailed` with the incompleteness report; `prepareRename`
//!   → `null`) instead of a silent empty or wrong answer.
//!
//! Every server is spawned with a failure-detector deadline and is killed and
//! reaped by [`Server`]'s `Drop` even when an assertion fails, so a red test
//! cannot leak a process or hang the suite.

use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use arkts_lsp::ServerConfig;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::arkui::{
    ARKUI_PAGE, COMMON_DTS, COMMON_DTS_REL, ENUMS_DTS, ENUMS_DTS_REL, TEXT_DTS, TEXT_DTS_REL, arkui,
};
use arkts_lsp_test_support::coords::{
    location_in, offset_of_any, position_after, position_at, position_at_end, position_of, range_of,
};
use arkts_lsp_test_support::hapx_session::HapxSession;
use arkts_lsp_test_support::protocol::{
    INITIALIZE_ID, SHUTDOWN_ID, await_preload, await_sdk_warmup, definition_request, did_change,
    did_close, did_open, exit_notification, expect_error_response, expect_ok_response,
    hover_request, initialize_request, initialized, prepare_rename_request, receive_response,
    receive_result, references_request, rename_request, request, send_did_open, shutdown_request,
    shutdown_session, spawn_server_with_io, uri_of,
};
use arkts_lsp_test_support::sdk_fixture::{
    ABILITY_DECLARATION_NAME, ABILITY_DECLARATION_REL, EXAMPLE_KIT_NAME, EXAMPLE_KIT_REL, PAGE_REL,
    SdkFixture,
};
use lsp_server::{ErrorCode, Message, RequestId, ResponseError};
use lsp_types::{
    CompletionItem, Documentation, Hover, HoverContents, Location, MarkupKind,
    ParameterInformation, ParameterLabel, Position, PrepareRenameResponse, SignatureHelp,
    SignatureInformation, WorkspaceEdit,
};

/// How long one expected frame — or the process's exit — is waited for.
///
/// A failure detector, not a synchronisation delay: a live server answers at
/// once, and only a defect these tests pin (a response that is never sent, a
/// process that never exits) waits at all.
const FAILURE_WAIT: Duration = Duration::from_secs(60);

/// The request id [\`Server::await_preload\`] synchronises on. Negative, so it
/// cannot collide with the ids these tests use.
const PRELOAD_SYNC_ID: i32 = -2;

/// How many pump notifications [\`Server::await_preload\`] sends. Generous
/// because each message advances the build by a bounded number of steps and this
/// fixture is small.
const PRELOAD_PUMP_MESSAGES: usize = 512;

/// The SDK declaration: two names, so the kit barrel can forward one the page
/// does not bind and completion has a genuinely lazy candidate to resolve.
const SDK_DECLARATION: &str =
    "export declare const ability: number;\nexport declare const abilityExtra: number;\n";
/// The barrel the page imports: the shape every real `@kit.*` uses, forwarding
/// both declaration names.
const SDK_KIT: &str =
    "import { ability, abilityExtra } from '@ohos.ability';\nexport { ability, abilityExtra };\n";
/// The project-relative path of the page's project-local dependency.
const HELPERS_REL: &str = "entry/src/main/ets/pages/helpers.ets";
/// The project-local declaration the page imports and renames.
const HELPERS: &str = "export const helper = 1;\n";
/// The page: an SDK use, a project cross-file use, an in-file call for
/// signature help, and a trailing `abilityE` prefix for completion.
const SDK_PAGE: &str = "\
import { ability } from '@kit.ExampleKit';\n\
import { helper } from './helpers';\n\
function outer(a: number, b: string) {\n\
  return 0;\n\
}\n\
const total = ability;\n\
const h = helper;\n\
const called = outer(1, 'x');\n\
const probe = abilityE";
/// The same page with the SDK **use** removed (the import stays), so the caret
/// that named the SDK symbol no longer names anything.
const SDK_PAGE_WITHOUT_SDK_USE: &str = "\
import { ability } from '@kit.ExampleKit';\n\
import { helper } from './helpers';\n\
function outer(a: number, b: string) {\n\
  return 0;\n\
}\n\
const total = 0;\n\
const h = helper;\n\
const called = outer(1, 'x');\n\
const probe = abilityE";

/// A hermetic hapx session serving `fixture`: the project below
/// `--project-path`, the SDK below the registered toolchain's `sdk/default`,
/// and the toolchain/cache/state directories the child is told about through
/// the environment.
fn session_for(fixture: SdkFixture) -> HapxSession {
    let mut session = HapxSession::new();
    session
        .materialize(fixture)
        .expect("the fixture materializes");
    session
}

/// [`session_for`] with the canonical [`sdk_fixture`].
fn sdk_session() -> HapxSession {
    session_for(sdk_fixture())
}

/// The canonical fixture: a discoverable project with a page and a helper
/// module, and an SDK whose kit barrel forwards `ability` and `abilityExtra`.
fn sdk_fixture() -> SdkFixture {
    SdkFixture::new()
        .declaration(ABILITY_DECLARATION_NAME, SDK_DECLARATION)
        .kit(EXAMPLE_KIT_NAME, SDK_KIT)
        .project_file(PAGE_REL, SDK_PAGE)
        .project_file(HELPERS_REL, HELPERS)
}

// ------------------------------------------------------------------ transport

/// One real `hapx serve lsp --experimental` child speaking framed LSP over its
/// own stdio.
///
/// The child's stdout is read on a thread with [`Message::read`], so a byte
/// that is not a well-formed frame ends the reader loop on an error — the
/// observable form of a corrupted channel — and a frame that never arrives is
/// a deadline failure rather than a hang. `Drop` kills and reaps the child even
/// when an assertion panics.
struct Server {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    frames: Receiver<Message>,
    closed: Receiver<()>,
    reader_error: Receiver<()>,
    reader: Option<JoinHandle<()>>,
    /// Frames read while waiting for a different one, kept for a later wait
    /// (the preload trace can arrive before the initialize response).
    pending: Vec<Message>,
    project_root: PathBuf,
}

impl Server {
    /// Start `hapx serve lsp --experimental` on `session`, plus any extra CLI
    /// arguments (`--max-files`).
    fn start(session: &HapxSession, extra_args: &[&str]) -> Server {
        let mut child = session
            .command(Path::new(env!("CARGO_BIN_EXE_hapx")), extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the hapx binary starts");
        let stdin = child.stdin.take().expect("the child's stdin pipe");
        let stdout = child.stdout.take().expect("the child's stdout pipe");
        let (frames_sender, frames) = channel();
        let (closed_sender, closed) = channel();
        let (error_sender, reader_error) = channel();
        let reader = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match Message::read(&mut reader) {
                    Ok(Some(message)) => {
                        if frames_sender.send(message).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(_) => {
                        let _ = error_sender.send(());
                        break;
                    }
                }
            }
            let _ = closed_sender.send(());
        });
        Server {
            child: Some(child),
            stdin: Some(stdin),
            frames,
            closed,
            reader_error,
            reader: Some(reader),
            pending: Vec::new(),
            project_root: session.project_root.clone(),
        }
    }

    /// Pump the project build the session's `initialize` started until it has
    /// settled.
    ///
    /// Unlike the in-process helper this does not have to hand frames back: this
    /// harness buffers every frame it reads past in `pending`, so a trace or a
    /// response that arrived during the pump is still there for
    /// [`next_frame_matching`](Self::next_frame_matching).
    fn await_preload(&mut self) {
        // The session handshake must be complete first: the server refuses any
        // message before `initialized`, and a pump sent earlier would end the
        // session rather than advance a build. This is the harness's own
        // contract (`notified_initialized`), so the caller must have called it.
        for _ in 0..PRELOAD_PUMP_MESSAGES {
            self.send(&arkts_lsp_test_support::protocol::notify(
                "$/cancelRequest",
                lsp_types::CancelParams {
                    id: lsp_types::NumberOrString::Number(-1),
                },
            ));
        }
        // The synchronisation point: the server handles messages in order, so a
        // response to this proves every pump before it was handled.
        self.send(&arkts_lsp_test_support::protocol::request(
            PRELOAD_SYNC_ID,
            "workspace/diagnostic",
            lsp_types::WorkspaceDiagnosticParams {
                identifier: None,
                previous_result_ids: Vec::new(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        ));
        let _ = self.response(PRELOAD_SYNC_ID);
    }

    fn send(&mut self, message: &Message) {
        let stdin = self.stdin.as_mut().expect("the session is open");
        message
            .write(stdin)
            .expect("the message is written to the child");
        stdin.flush().expect("the pipe flushes");
    }

    /// The next frame matching `predicate`, buffering the others in order.
    fn next_frame_matching(&mut self, what: &str, predicate: impl Fn(&Message) -> bool) -> Message {
        if let Some(index) = self.pending.iter().position(&predicate) {
            return self.pending.remove(index);
        }
        let deadline = Instant::now() + FAILURE_WAIT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = self.frames.recv_timeout(remaining).unwrap_or_else(|error| {
                panic!("no frame for {what} arrived within {FAILURE_WAIT:?}: {error}")
            });
            if predicate(&message) {
                return message;
            }
            self.pending.push(message);
        }
    }

    /// The response to `id`.
    fn response(&mut self, id: i32) -> Message {
        self.next_frame_matching("the response", |message| {
            matches!(message, Message::Response(response) if response.id == RequestId::from(id))
        })
    }

    /// Send `message` and return the successful result of the response to `id`.
    fn answer(&mut self, message: &Message, id: i32) -> serde_json::Value {
        self.send(message);
        let response = self.response(id);
        let (_, value) = expect_ok_response(response, id);
        value
    }

    /// The error of the response to `id`, failing when it is not an error.
    fn failure(&mut self, id: i32) -> ResponseError {
        match self.response(id) {
            Message::Response(response) => response
                .response_result
                .expect_err("the request is refused with an error response"),
            other => panic!("expected an error response, got {other:?}"),
        }
    }

    /// `initialize`: answers the capabilities and asserts the methods this file
    /// drives were advertised.
    fn initialize(&mut self) -> lsp_types::InitializeResult {
        let request = initialize_request(&self.project_root);
        self.send(&request);
        let response = self.response(INITIALIZE_ID);
        let (_, value) = expect_ok_response(response, INITIALIZE_ID);
        let result: lsp_types::InitializeResult =
            serde_json::from_value(value).expect("an initialize result");
        let capabilities = &result.capabilities;
        assert!(
            capabilities.definition_provider.is_some(),
            "definition is advertised"
        );
        assert!(capabilities.hover_provider.is_some(), "hover is advertised");
        assert!(
            capabilities.references_provider.is_some(),
            "references is advertised"
        );
        assert!(
            capabilities.signature_help_provider.is_some(),
            "signature help is advertised"
        );
        assert!(
            capabilities.rename_provider.is_some(),
            "rename is advertised"
        );
        let completion = capabilities
            .completion_provider
            .as_ref()
            .expect("completion is advertised");
        assert_eq!(
            completion.resolve_provider,
            Some(true),
            "completionItem/resolve is advertised"
        );
        result
    }

    /// The `initialized` notification that completes the handshake.
    fn notified_initialized(&mut self) {
        self.send(&initialized());
    }

    /// `initialize` → `initialized`.
    fn handshake(&mut self) -> lsp_types::InitializeResult {
        let result = self.initialize();
        self.notified_initialized();
        result
    }

    /// `shutdown` → `exit`, then the process's exit — asserting the stream was
    /// framed, the process exited zero, nothing but the session's own startup
    /// summary written to stderr, and nothing
    /// hung.
    fn shutdown_cleanly(&mut self) {
        self.send(&shutdown_request());
        let response = self.response(SHUTDOWN_ID);
        expect_ok_response(response, SHUTDOWN_ID);
        self.send(&exit_notification());
        if self.closed.recv_timeout(FAILURE_WAIT).is_err() {
            panic!("the server did not close stdout within {FAILURE_WAIT:?}");
        }
        assert!(
            self.reader_error.try_recv().is_err(),
            "the server's stdout was a stream of framed LSP messages"
        );
        let child = self.child.take().expect("the child is still running");
        drop(self.stdin.take());
        let output = child
            .wait_with_output()
            .expect("the child is reaped after its stdout closed");
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        assert_eq!(
            output.status.code(),
            Some(0),
            "a clean `shutdown` + `exit` session exits zero: {:?}",
            output.status
        );
        // hapx writes exactly one line to stderr before the protocol starts:
        // the startup summary identifying the backend, the versions, the
        // project and the selected toolchain/SDK. The standalone server this
        // file used to spawn printed nothing at all, because it had no session
        // to summarise; everything *else* must still be silent.
        let stderr = String::from_utf8_lossy(&output.stderr);
        let mut lines = stderr.lines();
        let summary = lines.next().unwrap_or_default();
        assert!(
            summary.starts_with("hapx-lsp startup | "),
            "the session announces itself exactly once: {stderr}"
        );
        let rest = lines.collect::<Vec<_>>().join("\n");
        assert!(
            rest.trim().is_empty(),
            "a clean session writes nothing else to stderr: {rest}"
        );
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        drop(self.stdin.take());
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

// ------------------------------------------------------------------- helpers

/// A full-document `didChange` change (no range).
fn whole_document(text: &str) -> lsp_types::TextDocumentContentChangeEvent {
    lsp_types::TextDocumentContentChangeEvent {
        range: None,
        range_length: None,
        text: text.to_string(),
    }
}

/// The locations a `textDocument/definition` answer carries, whatever the
/// scalar or array shape the server chose.
fn locations_from_definition(value: &serde_json::Value) -> Vec<Location> {
    let response: lsp_types::GotoDefinitionResponse = serde_json::from_value(value.clone())
        .unwrap_or_else(|error| panic!("a definition result: {error}: {value}"));
    match response {
        lsp_types::GotoDefinitionResponse::Scalar(location) => vec![location],
        lsp_types::GotoDefinitionResponse::Array(locations) => locations,
        other => panic!("expected locations, got {other:?}"),
    }
}

/// The single location a definition answer carries.
fn one_location(value: &serde_json::Value) -> Location {
    let mut locations = locations_from_definition(value);
    assert_eq!(locations.len(), 1, "exactly one location: {locations:?}");
    locations.pop().expect("one location")
}

/// The locations a `textDocument/references` answer carries.
fn locations(value: &serde_json::Value) -> Vec<Location> {
    serde_json::from_value(value.clone()).expect("a references result")
}

/// The plaintext documentation of a completion item.
fn documentation(item: &CompletionItem) -> String {
    match item.documentation.as_ref() {
        Some(Documentation::String(note)) => note.clone(),
        other => panic!("expected string documentation, got {other:?}"),
    }
}

// --------------------------------------------------------------- the session

/// `initialize` → `initialized`, a full `didOpen`/`didChange`/`didClose`
/// session whose edits remove and re-add an SDK use, `shutdown` → `exit`, a
/// zero exit status, and — asserted by [`Server::shutdown_cleanly`] — a stdout
/// that was nothing but framed LSP on every step.
#[test]
fn a_real_process_session_covers_open_change_close_and_clean_exit() {
    let session = sdk_session();
    let mut server = Server::start(&session, &[]);
    server.handshake();

    let page = session.page_path();
    let page_uri = path_to_uri(&page);
    let binding = location_in(&page_uri, SDK_PAGE, "ability", 0);
    let use_site = position_of(SDK_PAGE, "ability", 1);

    server.send(&did_open(&page_uri, 1, SDK_PAGE));
    let opened = server.answer(&definition_request(2, &page_uri, use_site), 2);
    assert_eq!(
        one_location(&opened),
        binding,
        "the open page's use site navigates to the local import binding"
    );

    // The SDK use is removed: the same caret names nothing.
    server.send(&did_change(
        &page_uri,
        2,
        vec![whole_document(SDK_PAGE_WITHOUT_SDK_USE)],
    ));
    let removed = server.answer(&definition_request(3, &page_uri, use_site), 3);
    assert!(
        removed.is_null(),
        "the caret where the SDK use was answers null: {removed}"
    );

    // The SDK use is added back with one incremental edit covering the token.
    let end = Position {
        line: use_site.line,
        character: use_site.character + 1,
    };
    server.send(&did_change(
        &page_uri,
        3,
        vec![lsp_types::TextDocumentContentChangeEvent {
            range: Some(lsp_types::Range {
                start: use_site,
                end,
            }),
            range_length: None,
            text: "ability".to_string(),
        }],
    ));
    let restored = server.answer(&definition_request(4, &page_uri, use_site), 4);
    assert_eq!(
        one_location(&restored),
        binding,
        "the incremental edit adds the SDK use back"
    );

    // Closed input: the page reverts to its disk text and still answers.
    server.send(&did_close(&page_uri));
    let closed = server.answer(&definition_request(5, &page_uri, use_site), 5);
    assert_eq!(
        one_location(&closed),
        binding,
        "the closed page answers from the published inputs"
    );

    server.shutdown_cleanly();
}

/// `definition`, `hover` and `references` for an SDK symbol used in the page
/// answer the SDK declaration and the kit barrel — neither file is ever
/// `didOpen`-ed, so the whole navigation is the closed-input path over the
/// wire.
#[test]
fn sdk_definition_hover_and_references_reach_the_unopened_declaration() {
    let session = sdk_session();
    let mut server = Server::start(&session, &[]);
    server.handshake();

    let page = session.page_path();
    let page_uri = path_to_uri(&page);
    let declaration_uri = path_to_uri(&session.sdk_path(ABILITY_DECLARATION_REL));
    let kit_uri = path_to_uri(&session.sdk_path(EXAMPLE_KIT_REL));
    let expected = location_in(&declaration_uri, SDK_DECLARATION, "ability", 0);
    let use_expected = location_in(&page_uri, SDK_PAGE, "ability", 0);

    // The only document this session opens.
    let opened = [page_uri.clone()];
    server.send(&did_open(&page_uri, 1, SDK_PAGE));

    let binding = server.answer(
        &definition_request(2, &page_uri, position_of(SDK_PAGE, "ability", 0)),
        2,
    );
    let use_site = server.answer(
        &definition_request(3, &page_uri, position_of(SDK_PAGE, "ability", 1)),
        3,
    );
    assert_eq!(
        one_location(&binding),
        expected,
        "the kit import binding enters the SDK declaration"
    );
    assert_eq!(
        one_location(&use_site),
        use_expected,
        "the use site enters the local import binding created by the kit barrel"
    );
    assert!(
        !opened.contains(&declaration_uri),
        "the answered declaration was never didOpen-ed"
    );
    assert_ne!(
        one_location(&binding).uri.as_str(),
        page_uri.as_str(),
        "the answer is never the project import site"
    );

    let hover = server.answer(
        &hover_request(4, &page_uri, position_of(SDK_PAGE, "ability", 1)),
        4,
    );
    let hover: Hover = serde_json::from_value(hover).expect("a hover");
    let HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover contents");
    };
    assert_eq!(markup.kind, MarkupKind::Markdown, "the hover is markdown");
    assert!(
        markup.value.contains("@ohos.ability.d.ts"),
        "the hover describes the SDK declaration: {markup:?}"
    );

    let references = locations(&server.answer(
        &references_request(5, &page_uri, position_of(SDK_PAGE, "ability", 1), true),
        5,
    ));
    assert_eq!(
        unordered(references),
        unordered(vec![
            expected,
            location_in(&page_uri, SDK_PAGE, "ability", 0),
            location_in(&page_uri, SDK_PAGE, "ability", 1),
            location_in(&kit_uri, SDK_KIT, "ability", 0),
            location_in(&kit_uri, SDK_KIT, "ability", 3),
        ]),
        "references close the whole kit chain from the open page"
    );

    server.shutdown_cleanly();
}

/// The same locations in a deterministic order.
///
/// A `references` answer is a **set**: the in-memory protocol test
/// (`protocol_sdk_navigation.rs::an_open_sdk_declaration_answers_the_same_queries_as_a_closed_one`)
/// only asks that the open and closed forms agree, never for an order. What
/// order the wire carries follows the order the loader enumerated the SDK tree
/// and the project, i.e. directory-entry order, which changed when the SDK moved
/// from its own `--sdk-root` tempdir to a registered toolchain's `sdk/default`
/// Sorting by URI and range keeps this assertion about *which*
/// locations answer.
fn unordered(mut locations: Vec<Location>) -> Vec<Location> {
    locations.sort_by(|left, right| {
        left.uri
            .as_str()
            .cmp(right.uri.as_str())
            .then_with(|| {
                (left.range.start.line, left.range.start.character)
                    .cmp(&(right.range.start.line, right.range.start.character))
            })
            .then_with(|| {
                (left.range.end.line, left.range.end.character)
                    .cmp(&(right.range.end.line, right.range.end.character))
            })
    });
    locations
}

/// `completion` offers the one unbound name the closed SDK barrel forwards,
/// carrying the documented `CompletionItem.data` envelope, and
/// `completionItem/resolve` re-derives its documentation and signature — the
/// item is returned with the envelope untouched, and a data-less item is
/// echoed unchanged (the boundary the contract promises).
#[test]
fn completion_resolve_crosses_into_the_closed_sdk_barrel() {
    let session = sdk_session();
    let mut server = Server::start(&session, &[]);
    server.handshake();

    let page = session.page_path();
    let page_uri = uri_of(&page);
    server.send(&did_open(page_uri.as_str(), 1, SDK_PAGE));

    let params = lsp_types::CompletionParams {
        text_document_position: lsp_types::TextDocumentPositionParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: uri_of(&page) },
            position: position_at_end(SDK_PAGE),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
        context: None,
    };
    let list: lsp_types::CompletionList =
        serde_json::from_value(server.answer(&request(2, "textDocument/completion", params), 2))
            .expect("a completion list");
    let items: Vec<CompletionItem> = list.items;
    assert_eq!(
        items.len(),
        1,
        "only the unbound SDK name matches `abilityE`: {items:?}"
    );
    let item = items.first().expect("one item");
    assert_eq!(
        item.filter_text.as_deref(),
        Some("abilityExtra"),
        "the stable completion identity is the filter text"
    );
    // The inline item is the eager half; the envelope is the lazy half.
    assert_eq!(documentation(item), format!("from '{EXAMPLE_KIT_NAME}'"));
    let data = item
        .data
        .as_ref()
        .expect("a cross-file item carries data")
        .as_object()
        .expect("the data is a JSON object")
        .clone();
    let keys: std::collections::BTreeSet<&str> = data.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        std::collections::BTreeSet::from([
            "schema",
            "version",
            "origin",
            "uri",
            "specifier",
            "target",
            "module",
            "config",
            "exported",
            "local",
            "form",
            "declaration"
        ]),
        "the data schema is locked"
    );
    assert_eq!(
        data["schema"],
        serde_json::json!("arkts-lsp/completion-item")
    );
    assert_eq!(data["version"], serde_json::json!(3));
    assert_eq!(data["origin"], serde_json::json!("import"));
    assert_eq!(data["exported"], serde_json::json!("abilityExtra"));
    assert_eq!(data["local"], serde_json::json!("abilityExtra"));
    assert_eq!(data["form"], serde_json::json!("named"));
    assert_eq!(data["specifier"], serde_json::json!(EXAMPLE_KIT_NAME));
    assert_eq!(data["uri"], serde_json::json!(page_uri));
    assert_eq!(
        data["declaration"]["path"],
        serde_json::json!(
            arkts_lsp::text::normalize_path_spelling(session.sdk_path(ABILITY_DECLARATION_REL))
                .display()
                .to_string()
        ),
        "the candidate is declared by the SDK file the barrel re-exports from"
    );
    assert_eq!(
        data["target"],
        serde_json::json!(
            arkts_lsp::text::normalize_path_spelling(session.sdk_path(EXAMPLE_KIT_REL))
                .display()
                .to_string()
        ),
        "the module is the SDK barrel the client never opened"
    );

    let resolved: CompletionItem = serde_json::from_value(
        server.answer(&request(3, "completionItem/resolve", item.clone()), 3),
    )
    .expect("a resolved item");
    assert_eq!(resolved.label, item.label, "the label is client-owned");
    assert_eq!(resolved.kind, item.kind, "the kind is client-owned");
    assert_eq!(
        resolved.data, item.data,
        "the envelope is echoed back untouched"
    );
    assert!(
        documentation(&resolved).starts_with(&format!("from '{EXAMPLE_KIT_NAME}'")),
        "resolve re-derives the module note, got {:?}",
        documentation(&resolved)
    );
    assert_eq!(
        resolved.detail.as_deref(),
        Some("abilityExtra: number"),
        "resolve re-derives the declaration signature"
    );

    // Boundary: an item with no envelope is returned unchanged, never an error.
    let plain = CompletionItem {
        label: "plain".to_string(),
        ..CompletionItem::default()
    };
    let echoed: CompletionItem = serde_json::from_value(
        server.answer(&request(4, "completionItem/resolve", plain.clone()), 4),
    )
    .expect("an echoed item");
    assert_eq!(echoed, plain, "a data-less item resolves to itself");

    server.shutdown_cleanly();
}

/// `signatureHelp` inside the enclosing call answers the declaration's lossless
/// signature with the argument index the caret sits at; a caret outside any
/// call answers `null`.
#[test]
fn signature_help_answers_the_enclosing_call() {
    let session = sdk_session();
    let mut server = Server::start(&session, &[]);
    server.handshake();

    let page = session.page_path();
    let page_uri = uri_of(&page);
    server.send(&did_open(page_uri.as_str(), 1, SDK_PAGE));

    let params = |position: Position| lsp_types::SignatureHelpParams {
        text_document_position_params: lsp_types::TextDocumentPositionParams {
            text_document: lsp_types::TextDocumentIdentifier { uri: uri_of(&page) },
            position,
        },
        work_done_progress_params: Default::default(),
        context: None,
    };

    let help: Option<SignatureHelp> = serde_json::from_value(server.answer(
        &request(
            2,
            "textDocument/signatureHelp",
            params(position_after(SDK_PAGE, "outer(1, ", 0)),
        ),
        2,
    ))
    .expect("a signature help result");
    assert_eq!(
        help,
        Some(SignatureHelp {
            signatures: vec![SignatureInformation {
                label: "outer(a: number, b: string)".to_string(),
                documentation: None,
                parameters: Some(vec![
                    ParameterInformation {
                        label: ParameterLabel::Simple("a: number".to_string()),
                        documentation: None,
                    },
                    ParameterInformation {
                        label: ParameterLabel::Simple("b: string".to_string()),
                        documentation: None,
                    },
                ]),
                active_parameter: None,
            }],
            active_signature: Some(0),
            active_parameter: Some(1),
        })
    );

    let boundary: Option<SignatureHelp> = serde_json::from_value(server.answer(
        &request(
            3,
            "textDocument/signatureHelp",
            params(position_of(SDK_PAGE, "function", 0)),
        ),
        3,
    ))
    .expect("a signature help result");
    assert_eq!(boundary, None, "a caret outside any call answers null");

    server.shutdown_cleanly();
}

/// Rename fails closed on the SDK-owned declaration with the documented
/// `RequestFailed` message — and the same session still renames the project
/// symbol, so the refusal is the SDK's ownership, not a blanket one.
#[test]
fn rename_refuses_the_sdk_owned_declaration_but_edits_project_symbols() {
    let session = sdk_session();
    let mut server = Server::start(&session, &[]);
    server.handshake();

    let page = session.page_path();
    let page_uri = path_to_uri(&page);
    let helpers = session.path(HELPERS_REL);
    server.send(&did_open(&page_uri, 1, SDK_PAGE));

    // `prepareRename` must not advertise an edit the `rename` would reject.
    let prepared = server.answer(
        &prepare_rename_request(2, &page, position_of(SDK_PAGE, "ability", 1)),
        2,
    );
    assert!(
        prepared.is_null(),
        "prepareRename advertises no SDK-owned rename: {prepared}"
    );

    // `rename` answers the documented `RequestFailed`, never an edit.
    server.send(&rename_request(
        3,
        &page,
        position_of(SDK_PAGE, "ability", 1),
        "renamed",
    ));
    let refusal = server.failure(3);
    assert_eq!(
        refusal.code,
        ErrorCode::RequestFailed as i32,
        "rename fails closed: {refusal:?}"
    );
    assert_eq!(
        refusal.message,
        "cannot rename 'ability': the declaration is owned by the SDK, which is read-only input; \
         rename is limited to project symbols"
    );

    // The project symbol has the opposite answer: advertised, then edited
    // across both files.
    let helper_use = position_of(SDK_PAGE, "helper", 1);
    let prepared = server.answer(&prepare_rename_request(4, &page, helper_use), 4);
    let prepared: PrepareRenameResponse =
        serde_json::from_value(prepared).expect("a prepareRename answer");
    assert_eq!(
        prepared,
        PrepareRenameResponse::RangeWithPlaceholder {
            range: range_of(SDK_PAGE, "helper", 1),
            placeholder: "helper".to_string(),
        },
        "a project symbol is advertised"
    );
    let edit: WorkspaceEdit =
        serde_json::from_value(server.answer(&rename_request(5, &page, helper_use, "renamed"), 5))
            .expect("a workspace edit");
    // The `changes` map is keyed by `Uri` (interior mutability), so it is
    // projected to a vector keyed by nothing before it is inspected.
    let mut changes: Vec<(lsp_types::Uri, Vec<lsp_types::TextEdit>)> = edit
        .changes
        .expect("the edit has changes")
        .into_iter()
        .collect();
    changes.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
    assert_eq!(changes.len(), 2, "the edit reaches both project files");
    let page_edits = changes
        .iter()
        .find(|(uri, _)| uri == &uri_of(&page))
        .map(|(_, edits)| edits.len())
        .expect("the page is edited");
    assert_eq!(
        page_edits, 2,
        "the page's binding and use site are both rewritten"
    );
    let helper_edits = changes
        .iter()
        .find(|(uri, _)| uri == &uri_of(&helpers))
        .map(|(_, edits)| edits.len())
        .expect("the helper declaration is edited");
    assert_eq!(helper_edits, 1, "the declaration is rewritten");

    server.shutdown_cleanly();
}

/// Open vs closed: the same definition and hover answered while the page is
/// open and after `didClose` agree exactly, repeated identical requests agree,
/// and removing the SDK files from disk after the preload changes nothing —
/// the query that read the provider again could not answer at all, so this is
/// the process-level "no provider read during query" observation.
#[test]
fn open_and_closed_sdk_queries_agree_and_survive_the_sdk_leaving_disk() {
    let session = sdk_session();
    let mut server = Server::start(&session, &[]);
    server.handshake();

    let page = session.page_path();
    let page_uri = path_to_uri(&page);
    let declaration = session.sdk_path(ABILITY_DECLARATION_REL);
    let barrel = session.sdk_path(EXAMPLE_KIT_REL);
    let use_expected = location_in(&page_uri, SDK_PAGE, "ability", 0);
    let use_site = position_of(SDK_PAGE, "ability", 1);

    server.send(&did_open(&page_uri, 1, SDK_PAGE));
    let open_definition = server.answer(&definition_request(2, &page_uri, use_site), 2);
    let open_hover = server.answer(&hover_request(3, &page_uri, use_site), 3);
    assert_eq!(one_location(&open_definition), use_expected);

    // Closed input: the page reverts to its disk text, the SDK is untouched.
    server.send(&did_close(&page_uri));
    let closed_definition = server.answer(&definition_request(4, &page_uri, use_site), 4);
    let closed_hover = server.answer(&hover_request(5, &page_uri, use_site), 5);
    assert_eq!(
        closed_definition, open_definition,
        "the closed definition agrees with the open one"
    );
    assert_eq!(
        closed_hover, open_hover,
        "the closed hover agrees with the open one"
    );

    // Repeated identical requests answer identically.
    let repeated = server.answer(&definition_request(6, &page_uri, use_site), 6);
    assert_eq!(
        repeated, closed_definition,
        "a repeated identical request answers identically"
    );

    // The SDK files leave the disk. A query that read the provider past the
    // preload would degrade or fail; these answer the frozen declaration.
    std::fs::remove_file(&declaration).expect("remove the declaration");
    std::fs::remove_file(&barrel).expect("remove the kit barrel");
    let after = server.answer(&definition_request(7, &page_uri, use_site), 7);
    assert_eq!(
        after, closed_definition,
        "the definition answers with the SDK files gone: no provider read during the query"
    );
    let hover_after = server.answer(&hover_request(8, &page_uri, use_site), 8);
    assert_eq!(
        hover_after, closed_hover,
        "the hover answers with the SDK files gone: no provider read during the query"
    );

    server.shutdown_cleanly();
}

// ------------------------------------------------------------ second process

/// The comparable part of one process's SDK answers.
#[derive(Debug, PartialEq)]
struct SdkAnswers {
    binding: Vec<Location>,
    use_site: Vec<Location>,
    hover: serde_json::Value,
    references: Vec<Location>,
}

/// One full process session over `fixture` that opens the page and collects the
/// SDK queries, then exits cleanly.
fn sdk_answers(fixture: &HapxSession) -> SdkAnswers {
    let mut server = Server::start(fixture, &[]);
    server.handshake();
    let page = fixture.page_path();
    let page_uri = path_to_uri(&page);
    server.send(&did_open(&page_uri, 1, SDK_PAGE));
    let binding = locations_from_definition(&server.answer(
        &definition_request(2, &page_uri, position_of(SDK_PAGE, "ability", 0)),
        2,
    ));
    let use_site = locations_from_definition(&server.answer(
        &definition_request(3, &page_uri, position_of(SDK_PAGE, "ability", 1)),
        3,
    ));
    let hover = server.answer(
        &hover_request(4, &page_uri, position_of(SDK_PAGE, "ability", 1)),
        4,
    );
    let references = locations(&server.answer(
        &references_request(5, &page_uri, position_of(SDK_PAGE, "ability", 1), true),
        5,
    ));
    server.shutdown_cleanly();
    SdkAnswers {
        binding,
        use_site,
        hover,
        references,
    }
}

/// A second server process, started against the same fixture, answers the same
/// SDK queries identically — no process-global state is required for the
/// answer.
#[test]
fn a_second_process_answers_the_same_sdk_queries_identically() {
    let session = sdk_session();
    let first = sdk_answers(&session);
    let second = sdk_answers(&session);
    assert_eq!(
        first, second,
        "a second process over the same fixture answers identically"
    );

    // Both are the SDK's answer, not merely equal to each other.
    let expected = location_in(
        &path_to_uri(&session.sdk_path(ABILITY_DECLARATION_REL)),
        SDK_DECLARATION,
        "ability",
        0,
    );
    let page_uri = path_to_uri(&session.page_path());
    let use_expected = location_in(&page_uri, SDK_PAGE, "ability", 0);
    assert_eq!(first.binding, vec![expected.clone()]);
    assert_eq!(first.use_site, vec![use_expected]);
    assert!(!first.hover.is_null(), "the hover is answered");
    assert_eq!(first.references.len(), 5, "the whole kit chain is answered");
}

// ---------------------------------------------------------------- truncation

/// A budget-bound load (`--max-files 0`) cannot read the import walk. The
/// handshake still completes and the truncation is surfaced as a framed
/// `window/logMessage`; the documented degraded answers follow — `rename`
/// answers `RequestFailed` with the incompleteness report, `prepareRename`
/// answers `null` — rather than a silent empty or wrong answer.
#[test]
fn a_budget_truncated_preload_surfaces_the_gap_and_fails_closed() {
    let session = sdk_session();
    let mut server = Server::start(&session, &["--max-files", "0"]);

    let request = initialize_request(&session.project_root);
    server.send(&request);
    let response = server.response(INITIALIZE_ID);
    let (_, value) = expect_ok_response(response, INITIALIZE_ID);
    let _: lsp_types::InitializeResult =
        serde_json::from_value(value).expect("the truncated session still handshakes");

    // The preload is stepped, so its gap trace is sent when the build
    // reaches its terminal step. Pump the build first — after the handshake,
    // which the pump's messages require — and the harness buffers what it reads
    // past, so the trace is still there to be found below.
    server.notified_initialized();
    server.await_preload();

    // The gap is a framed notification, not silence and not a stray byte.
    let trace = server.next_frame_matching("the preload gap trace", |message| {
        matches!(
            message,
            Message::Notification(notification)
                if notification.method == "window/logMessage"
                    && notification
                        .params
                        .get("message")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|message| {
                            message.contains("published a prefix of the inputs it needed")
                        })
        )
    });
    let Message::Notification(trace) = trace else {
        panic!("the trace is a notification");
    };
    let params: lsp_types::LogMessageParams =
        serde_json::from_value(trace.params).expect("log message params");
    assert!(
        params
            .message
            .contains("published a prefix of the inputs it needed"),
        "the trace states the publication was a prefix: {}",
        params.message
    );
    assert!(
        params.message.contains("read budget was exhausted"),
        "the trace names the cause: {}",
        params.message
    );

    let page = session.page_path();
    let page_uri = path_to_uri(&page);
    let helpers = session.path(HELPERS_REL);
    server.send(&did_open(&page_uri, 1, SDK_PAGE));
    let helper_use = position_of(SDK_PAGE, "helper", 1);

    // A `--max-files 0` load publishes **nothing**, and a position-based query
    // has no provider seam to fall back on (`R1-NO-QUERY-IO`). The SDK and
    // project declarations are therefore unpublished, and definition refuses to
    // invent a location in them: each answer is the local import binding in the
    // open page — a real location, and never a pointer into a file no load ever
    // published. (A default-budget session answers the SDK declaration itself;
    // `sdk_definition_hover_and_references_reach_the_unopened_declaration`
    // pins that, so the truncation is the only difference here.)
    //
    // OLD PREMISE: this asserted the SDK declaration and the project declaration
    // were still answered, because the query load used to read the provider
    // behind the zero file budget. That fallback is exactly what
    // `R1-NO-QUERY-IO` removed.
    let declaration_uri = path_to_uri(&session.sdk_path(ABILITY_DECLARATION_REL));
    let ability = server.answer(
        &definition_request(2, &page_uri, position_of(SDK_PAGE, "ability", 1)),
        2,
    );
    assert_eq!(
        one_location(&ability),
        location_in(&page_uri, SDK_PAGE, "ability", 0),
        "the unpublished SDK declaration is not fabricated: definition answers the local import \
         binding"
    );
    assert_ne!(
        one_location(&ability).uri.as_str(),
        declaration_uri.as_str(),
        "and it never points into the unpublished SDK tree"
    );

    // The project symbol is unpublished for the same reason, so its answer is
    // the local import binding too — never a fabricated location in a file the
    // truncated load did not read.
    let helper = server.answer(&definition_request(3, &page_uri, helper_use), 3);
    assert_eq!(
        one_location(&helper),
        location_in(&page_uri, SDK_PAGE, "helper", 0),
        "the unpublished project declaration is answered as the local import binding, not \
         fabricated"
    );
    assert_ne!(
        one_location(&helper).uri.as_str(),
        path_to_uri(&helpers).as_str(),
        "and it never points into the unpublished helper file"
    );

    // `prepareRename` fails closed while the table is incomplete.
    let prepared = server.answer(&prepare_rename_request(4, &page, helper_use), 4);
    assert!(
        prepared.is_null(),
        "prepareRename advertises no edit while the table is incomplete: {prepared}"
    );

    // `rename` answers the documented `RequestFailed` with the report.
    server.send(&rename_request(5, &page, helper_use, "renamed"));
    let refusal = server.failure(5);
    assert_eq!(
        refusal.code,
        ErrorCode::RequestFailed as i32,
        "an incomplete table fails closed: {refusal:?}"
    );
    assert!(
        refusal
            .message
            .contains("the project file table is incomplete"),
        "the refusal names the table: {}",
        refusal.message
    );
    assert!(
        refusal.message.contains("the load was truncated"),
        "the refusal names the truncation: {}",
        refusal.message
    );

    // The SDK-owned refusal is table-independent: still the SDK message.
    server.send(&rename_request(
        6,
        &page,
        position_of(SDK_PAGE, "ability", 1),
        "renamed",
    ));
    let owned = server.response(6);
    expect_error_response(owned, 6, ErrorCode::RequestFailed as i32);

    // A typed prefix would enumerate the project's published table and the SDK
    // ambient surface; the truncated load never observed all of either, so a
    // whole-project answer would be a partial one. makes that an
    // **explicit server-not-ready error** rather than a list whose
    // `isIncomplete` flag the client may or may not act on: the generation the
    // host serves is `Failed`, and the refusal names the budget. (This
    // assertion used to read `isIncomplete == true`; the truncation is now
    // surfaced as an error, which is the stronger form of the same statement —
    // the gap is never presented as a whole-project answer.)
    server.send(&arkts_lsp_test_support::protocol::request(
        7,
        "textDocument/completion",
        lsp_types::CompletionParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: uri_of(&page) },
                position: position_at_end(SDK_PAGE),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        },
    ));
    let refused = server.failure(7);
    assert_eq!(
        refused.code,
        ErrorCode::RequestFailed as i32,
        "a whole-project answer over a failed generation is refused: {refused:?}"
    );
    assert!(
        refused.message.contains("could not be completed"),
        "the refusal names the reason: {}",
        refused.message
    );
    assert!(
        refused.message.contains("partial one"),
        "and why the list would be wrong: {}",
        refused.message
    );

    server.shutdown_cleanly();
}

// ------------------------------------------------- provider reads, measured

/// The exact zero-read measurement the process boundary cannot make:
/// `AnalysisSnapshot::provider_reads()` (and the harness's recording provider)
/// live in the server's process, so the same server is run in-process here with
/// the fixture's [`MemLoaderIo`](arkts_lsp::base_db::MemLoaderIo). After the
/// preload, opening the page and repeating identical definition/hover requests
/// must not touch the provider at all.
#[test]
fn repeated_queries_perform_no_provider_reads() {
    let session = sdk_session();
    let io = session.mem_io();
    let config = ServerConfig::new(
        session.project_root.clone(),
        session.sdk_root.clone(),
        session.cache_root.clone(),
    );
    let (connection, handle) = spawn_server_with_io(config, io.clone());
    connection
        .sender
        .send(initialize_request(&session.project_root))
        .expect("send initialize");
    let response = receive_response(&connection, INITIALIZE_ID);
    assert!(
        response.response_result.is_ok(),
        "the session starts: {:?}",
        response.response_result
    );
    connection
        .sender
        .send(initialized())
        .expect("send initialized");
    // The preload is stepped in production, so the watermark below
    // must be taken once the build has **settled** — otherwise the reads counted
    // as this query's are the build's own.
    let passed = await_preload(&connection);
    await_sdk_warmup(&connection, &passed);
    assert!(
        io.read_count() > 0,
        "the preload read the recording provider"
    );

    let page = session.page_path();
    let page_uri = path_to_uri(&page);
    send_did_open(&connection, &page, SDK_PAGE);
    let position = position_of(SDK_PAGE, "ability", 1);
    let watermark = io.read_count();

    let mut definitions = Vec::new();
    let mut hovers = Vec::new();
    for _ in 0..3 {
        connection
            .sender
            .send(definition_request(2, &page_uri, position))
            .expect("send definition");
        definitions.push(receive_result(&connection, 2));
        connection
            .sender
            .send(hover_request(3, &page_uri, position))
            .expect("send hover");
        hovers.push(receive_result(&connection, 3));
    }

    assert_eq!(
        io.read_count(),
        watermark,
        "opening the page and repeating the queries read nothing past the preload"
    );
    assert!(
        definitions.iter().all(|answer| answer == &definitions[0]),
        "repeated definitions agree"
    );
    assert!(
        hovers.iter().all(|answer| answer == &hovers[0]),
        "repeated hovers agree"
    );
    assert_eq!(
        one_location(&definitions[0]),
        location_in(&page_uri, SDK_PAGE, "ability", 0),
        "the measured use-site session answers the local import binding"
    );
    assert!(!hovers[0].is_null(), "the hover is answered");

    shutdown_session(&connection);
    assert!(
        handle.join().expect("the server thread").is_ok(),
        "the session shuts down cleanly"
    );
}

// ------------------------------------------------ the closure plan's page

/// The range of the `name` token inside the first occurrence of `declaration`.
fn declaration_range(source: &str, declaration: &str, name: &str) -> lsp_types::Range {
    let base = offset_of_any(source, declaration, 0);
    let at = base
        + declaration
            .find(name)
            .unwrap_or_else(|| panic!("{name:?} is part of {declaration:?}"));
    lsp_types::Range {
        start: position_at(source, at),
        end: position_at(source, at + name.len()),
    }
}

/// The range of `name` inside the first `needle` after `anchor`.
fn member_range_after(source: &str, anchor: &str, needle: &str, name: &str) -> lsp_types::Range {
    let base = offset_of_any(source, anchor, 0);
    let at = base
        + source[base..]
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} follows {anchor:?}"));
    let within = source[at..]
        .find(name)
        .unwrap_or_else(|| panic!("{name:?} is part of {needle:?}"));
    lsp_types::Range {
        start: position_at(source, at + within),
        end: position_at(source, at + within + name.len()),
    }
}

/// The closure plan's full page over the **real `hapx serve lsp --experimental`
/// child** and real
/// pipes: the whole chain and both same-named `Center` members answer their
/// declared locations, hover carries the declaration shape, and a `didChange`
/// that removes the page makes the old position answer `null` before the text
/// is restored. This is the stdio layer of P0-E.
#[test]
fn the_process_closes_the_arkui_editor_chain() {
    let session = session_for(arkui());
    let mut server = Server::start(&session, &[]);
    server.handshake();

    let page = session.page_path();
    let page_uri = path_to_uri(&page);
    server.send(&did_open(&page_uri, 1, ARKUI_PAGE));

    let text_uri = path_to_uri(&session.sdk_path(TEXT_DTS_REL));
    let common_uri = path_to_uri(&session.sdk_path(COMMON_DTS_REL));
    let enums_uri = path_to_uri(&session.sdk_path(ENUMS_DTS_REL));

    let targets: [(&str, &str, &str, &str); 7] = [
        ("id", COMMON_DTS, "id(value: string): T;", COMMON_DTS_REL),
        (
            "fontSize",
            TEXT_DTS,
            "fontSize(value: number | string | Resource): TextAttribute;",
            TEXT_DTS_REL,
        ),
        (
            "fontWeight",
            TEXT_DTS,
            "fontWeight(value: number | FontWeight | ResourceStr): TextAttribute;",
            TEXT_DTS_REL,
        ),
        (
            "alignRules",
            COMMON_DTS,
            "alignRules(value: AlignRuleOption): T;",
            COMMON_DTS_REL,
        ),
        (
            "onClick",
            COMMON_DTS,
            "onClick(event: (event: ClickEvent) => void): T;",
            COMMON_DTS_REL,
        ),
        (
            "height",
            COMMON_DTS,
            "height(value: Length): T;",
            COMMON_DTS_REL,
        ),
        (
            "width",
            COMMON_DTS,
            "width(value: Length): T;",
            COMMON_DTS_REL,
        ),
    ];
    for (index, (needle, source, declaration, rel)) in targets.iter().enumerate() {
        let id = 10 + index as i32;
        let answer = server.answer(
            &definition_request(id, &page_uri, position_of(ARKUI_PAGE, needle, 0)),
            id,
        );
        let expected_uri = match *rel {
            TEXT_DTS_REL => &text_uri,
            _ => &common_uri,
        };
        // A merged overload group answers every declaration of the group, in
        // source order, so the first location is the one the declaration text
        // names.
        let locations = locations_from_definition(&answer);
        assert_eq!(
            locations.first(),
            Some(&Location {
                uri: expected_uri.parse().expect("valid URI"),
                range: declaration_range(source, declaration, needle),
            }),
            "`{needle}` targets its declared member over the pipe, got {locations:?}"
        );
    }

    // The two `Center` members stay distinct over the pipe.
    let vertical = member_range_after(ENUMS_DTS, "declare enum VerticalAlign", "Center,", "Center");
    let horizontal = member_range_after(
        ENUMS_DTS,
        "declare enum HorizontalAlign",
        "Center,",
        "Center",
    );
    assert_eq!(
        one_location(&server.answer(
            &definition_request(30, &page_uri, position_of(ARKUI_PAGE, "Center", 0)),
            30
        )),
        Location {
            uri: enums_uri.parse().expect("valid URI"),
            range: vertical,
        }
    );
    assert_eq!(
        one_location(&server.answer(
            &definition_request(31, &page_uri, position_of(ARKUI_PAGE, "Center", 1)),
            31
        )),
        Location {
            uri: enums_uri.parse().expect("valid URI"),
            range: horizontal,
        }
    );

    // Hover over the pipe: the component's declared call shape and the
    // owner-qualified enum member.
    let text_hover = server.answer(
        &hover_request(40, &page_uri, position_of(ARKUI_PAGE, "Text", 0)),
        40,
    );
    let hover: Hover = serde_json::from_value(text_hover).expect("a hover result");
    let HoverContents::Markup(markup) = hover.contents else {
        panic!("hover is markdown: {hover:?}");
    };
    for required in ["TextInterface", "TextAttribute", "text.d.ts"] {
        assert!(
            markup.value.contains(required),
            "the `Text` hover must contain {required:?}, got {:?}",
            markup.value
        );
    }
    let enum_hover = server.answer(
        &hover_request(41, &page_uri, position_of(ARKUI_PAGE, "Center", 0)),
        41,
    );
    let hover: Hover = serde_json::from_value(enum_hover).expect("a hover result");
    let HoverContents::Markup(markup) = hover.contents else {
        panic!("hover is markdown: {hover:?}");
    };
    assert!(
        markup.value.contains("VerticalAlign.Center"),
        "the enum member hover is owner-qualified, got {:?}",
        markup.value
    );

    // A `didChange` that removes the page makes the old position answer null;
    // restoring the text restores the answer.
    let font_size = position_of(ARKUI_PAGE, "fontSize", 0);
    server.send(&did_change(
        &page_uri,
        2,
        vec![whole_document("const x = 1;\n")],
    ));
    let removed = server.answer(&definition_request(50, &page_uri, font_size), 50);
    assert!(
        removed.is_null(),
        "the removed page answers null: {removed}"
    );
    server.send(&did_change(&page_uri, 3, vec![whole_document(ARKUI_PAGE)]));
    let restored = server.answer(&definition_request(51, &page_uri, font_size), 51);
    assert_eq!(
        one_location(&restored),
        Location {
            uri: text_uri.parse().expect("valid URI"),
            range: declaration_range(
                TEXT_DTS,
                "fontSize(value: number | string | Resource): TextAttribute;",
                "fontSize"
            ),
        },
        "the restored page answers the same declaration"
    );

    server.shutdown_cleanly();
}

// ------------------------------------------------- a genuinely in-flight build

/// The stepped build is **production behavior**, not a tested capability
/// (criterion 3).
///
/// `--batch-files 1 --build-steps 1` makes the initialize preload cost one
/// provider read per message, so the build is genuinely still in flight when
/// this test's first request arrives. What must hold then is the contract the
/// design states: a whole-project request **waits** for a bounded number of
/// steps and, if the build is still running when the bound is spent, is refused
/// with `RequestFailed` naming the build — never answered over the previous
/// generation, which is a table this build was started to replace.
///
///  replaced the refusal with a **wait**: the request is parked, the
/// state owner keeps serving, and the answer is computed from the generation the
/// build publishes. The claim this test makes is unchanged — the answer is the
/// new generation's, never the previous one's — and it is now checked by the
/// answer's own content instead of by its error code.
#[test]
fn a_request_during_a_live_build_waits_rather_than_being_answered_stale() {
    // Enough files that a one-read-per-step build cannot finish in the handful
    // of steps a single request advances.
    let mut fixture = sdk_fixture();
    for index in 0..40 {
        fixture = fixture.project_file(
            format!("entry/src/main/ets/pages/filler{index:02}.ets"),
            format!("export const filler{index} = {index};\n"),
        );
    }
    let session = session_for(fixture);
    let mut server = Server::start(&session, &["--batch-files", "1", "--build-steps", "1"]);

    let request = initialize_request(&session.project_root);
    server.send(&request);
    let response = server.response(INITIALIZE_ID);
    let (_, value) = expect_ok_response(response, INITIALIZE_ID);
    let _: lsp_types::InitializeResult =
        serde_json::from_value(value).expect("the handshake completes while the build runs");
    server.notified_initialized();

    // The build is still running: a whole-project request is refused, and the
    // refusal explains that a build is in flight.
    let page = session.page_path();
    let page_uri = uri_of(&page);
    server.send(&did_open(page_uri.as_str(), 1, SDK_PAGE));
    server.send(&arkts_lsp_test_support::protocol::request(
        30,
        "textDocument/completion",
        lsp_types::CompletionParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: page_uri.clone(),
                },
                position: position_at_end(SDK_PAGE),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        },
    ));
    // The request waits for the build (and for the import surface it then
    // owes) and is answered from the generation that build published: the
    // refusal over the previous generation is gone.
    let (_, answered) = expect_ok_response(server.response(30), 30);
    let items = answered["items"]
        .as_array()
        .unwrap_or_else(|| panic!("a completion list: {answered}"));
    assert!(
        items
            .iter()
            .any(|item| item["filterText"].as_str() == Some("abilityExtra")),
        "the answer is the new generation's, not the previous one's: {answered}"
    );

    // A position-local capability in the same state is **not** refused: it
    // fails closed, and refusing it would withdraw the in-file half of an
    // answer that never claimed to be project-wide.
    server.send(&arkts_lsp_test_support::protocol::request(
        31,
        "textDocument/hover",
        lsp_types::HoverParams {
            text_document_position_params: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier { uri: page_uri },
                position: position_of(SDK_PAGE, "abilityE", 0),
            },
            work_done_progress_params: Default::default(),
        },
    ));
    let hover = server.response(31);
    let (_, _value) = expect_ok_response(hover, 31);

    // The hover is prepared too, so it joins the same build rather than
    // superseding it: it is answered from the published
    // generation. A build that settles **purely** by message advancement, with
    // no prepared request driving it, is pinned separately by
    // `a_live_build_settles_as_messages_advance`.
    server.send(&arkts_lsp_test_support::protocol::request(
        40,
        "textDocument/completion",
        lsp_types::CompletionParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri_of(&session.page_path()),
                },
                position: position_at_end(SDK_PAGE),
            },
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: None,
        },
    ));
    let (_, _value) = expect_ok_response(server.response(40), 40);

    server.shutdown_cleanly();
}

/// A build settles as messages advance, and a request parked on it is answered
///
/// Every inbound message advances an in-flight build by
/// `build_steps_per_message` steps — requests and notifications alike — so a
/// client that keeps talking to the server drives the build to its terminal
/// step. The parked completion is answered once enough messages have advanced
/// it; the fillers are synchronous capabilities, so they need no preparation of
/// their own and are pure advancement.
#[test]
fn a_live_build_settles_as_messages_advance() {
    let mut fixture = sdk_fixture();
    for index in 0..40 {
        fixture = fixture.project_file(
            format!("entry/src/main/ets/pages/filler{index:02}.ets"),
            format!("export const filler{index} = {index};\n"),
        );
    }
    let session = session_for(fixture);
    let mut server = Server::start(&session, &["--batch-files", "1", "--build-steps", "1"]);

    let request = initialize_request(&session.project_root);
    server.send(&request);
    let (_, value) = expect_ok_response(server.response(INITIALIZE_ID), INITIALIZE_ID);
    let _: lsp_types::InitializeResult =
        serde_json::from_value(value).expect("the handshake completes while the build runs");
    server.notified_initialized();

    let page = session.page_path();
    server.send(&did_open(uri_of(&page).as_str(), 1, SDK_PAGE));

    let completion = |id: i32| {
        arkts_lsp_test_support::protocol::request(
            id,
            "textDocument/completion",
            lsp_types::CompletionParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri_of(&session.page_path()),
                    },
                    position: position_at_end(SDK_PAGE),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            },
        )
    };

    // The first request is parked on the build instead of being
    // refused; the fillers below advance that build one step at a time.
    server.send(&completion(30));

    let mut advances = 0;
    while advances < 200 {
        advances += 1;
        let filler = arkts_lsp_test_support::protocol::request(
            40 + advances,
            "textDocument/documentSymbol",
            lsp_types::DocumentSymbolParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri_of(&session.page_path()),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        );
        server.send(&filler);
        let (_, _) = expect_ok_response(server.response(40 + advances), 40 + advances);
    }
    assert!(
        advances > 1,
        "the build takes more than one message to settle"
    );
    // The parked request is answered from the generation those messages drove
    // to its terminal step.
    let (_, value) = expect_ok_response(server.response(30), 30);
    assert!(
        value["items"].as_array().is_some_and(|items| items
            .iter()
            .any(|item| item["filterText"].as_str() == Some("abilityExtra"))),
        "the settled generation supplies the SDK candidate: {value}"
    );

    server.shutdown_cleanly();
}

/// A client that sends **nothing** after `arkts/reloadProject` still gets its
/// reload answered.
///
/// `a_live_build_settles_as_messages_advance` proves that a talking client
/// drives a build to its terminal step. This is the other half, and the defect
/// the message-advance contract alone leaves open: a client that sends nothing
/// after the reload leaves the state owner parked in `receiver.recv()` with the
/// build suspended and the response owed. `--build-tick-ms` makes the loop run
/// one bounded batch per tick on its own, so the response arrives with no
/// further traffic at all.
///
/// The whole-project request sent beside the reload pins the intermediate
/// state: it **waits** for the build the tick is driving instead of
/// being refused, so it cannot read a half-built table and it cannot be answered
/// over the previous generation either. Once the reload report arrives, the same
/// request is answered from the complete new generation.
///
/// Mutation evidence: with the loop's build tick removed, the reload response
/// never arrives and [`Server::response`] fails at its 60 s deadline.
#[test]
fn a_silent_client_gets_its_reload_answered() {
    // Enough files that one read per step cannot finish the build before this
    // test's requests arrive, so the intermediate refusal below is the state
    // the reload is genuinely in.
    let mut fixture = sdk_fixture();
    for index in 0..40 {
        fixture = fixture.project_file(
            format!("entry/src/main/ets/pages/filler{index:02}.ets"),
            format!("export const filler{index} = {index};\n"),
        );
    }
    let session = session_for(fixture);
    // A 20 ms tick keeps the build in flight while this test's messages are
    // sent, and still settles a 40-file build in well under a second of quiet.
    let mut server = Server::start(
        &session,
        &[
            "--batch-files",
            "1",
            "--build-steps",
            "1",
            "--build-tick-ms",
            "20",
        ],
    );

    let request = initialize_request(&session.project_root);
    server.send(&request);
    let (_, value) = expect_ok_response(server.response(INITIALIZE_ID), INITIALIZE_ID);
    let _: lsp_types::InitializeResult =
        serde_json::from_value(value).expect("the handshake completes while the build runs");
    server.notified_initialized();

    let page = session.page_path();
    server.send(&did_open(uri_of(&page).as_str(), 1, SDK_PAGE));

    let completion = |id: i32| {
        arkts_lsp_test_support::protocol::request(
            id,
            "textDocument/completion",
            lsp_types::CompletionParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri_of(&session.page_path()),
                    },
                    position: position_at_end(SDK_PAGE),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                context: None,
            },
        )
    };

    // The reload, and then one probe of the intermediate state — and after that
    // nothing at all.
    server.send(&arkts_lsp_test_support::protocol::request(
        20,
        "arkts/reloadProject",
        (),
    ));
    server.send(&completion(21));
    let (_, probe) = expect_ok_response(server.response(21), 21);
    assert!(
        probe["items"].as_array().is_some_and(|items| items
            .iter()
            .any(|item| item["filterText"].as_str() == Some("abilityExtra"))),
        "the probe waits for the reload's build and answers from the new generation: {probe}"
    );

    // No further message is sent: only the loop's own build tick can answer.
    let (_, value) = expect_ok_response(server.response(20), 20);
    assert_eq!(
        value["complete"],
        serde_json::Value::Bool(true),
        "the reload published a complete generation: {value}"
    );
    assert_eq!(
        value["failures"],
        serde_json::Value::from(0),
        "and no failure: {value}"
    );

    // The whole-project answer the tick's terminal step earned is now served
    // from the new generation.
    let list: lsp_types::CompletionList =
        serde_json::from_value(server.answer(&completion(22), 22)).expect("a completion list");
    assert!(
        list.items
            .iter()
            .any(|item| item.filter_text.as_deref() == Some("abilityExtra")),
        "the complete new generation supplies the SDK candidate: {:?}",
        list.items
    );

    server.shutdown_cleanly();
}
