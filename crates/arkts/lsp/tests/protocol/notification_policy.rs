//! The notification policy: one bad message is not a failed session (design
//! §8.4, §14; the W5 round's Part 1).
//!
//! The defect this file pins: every document-synchronisation notification ended
//! the session when its payload did not parse or when the edit could not be
//! applied — `handle_message`'s `?` propagated out of the message loop — while
//! the watcher arm directly below it dropped a malformed payload on purpose ("a
//! notification has no id, so there is nobody to answer, and the same events
//! can be re-sent"). A notification has no id, so there is nobody to answer and
//! the protocol has no error channel for it; ending the session is strictly
//! worse than dropping the event, because it costs every *other* document's
//! service and the client's next request is the one that fails.
//!
//! The policy, and what these tests measure:
//!
//! * **A payload that does not parse is dropped, and the session answers the
//!   next request.** Four notifications and the watcher arm, one test each —
//!   the same claim for all five, because it is one decision.
//! * **A change the server cannot apply is not the same class as a payload that
//!   does not parse.** The params parsed, so the client's intent is known and a
//!   document is named; the three rejections are answered differently and the
//!   difference is measured here:
//!   - a version the server has moved past is a *re-delivery*: nothing is
//!     diverged (the open text is ahead of it), nothing is marked, and the next
//!     change applies;
//!   - a change for a document the server does not have open names no text to
//!     apply it to, so it is dropped with a trace that says what opens it;
//!   - a range that is inverted against the server's text means the client's
//!     text is not the server's. The batch is refused **whole** (the document
//!     keeps the last text the server could vouch for), the URI is marked
//!     *desynchronised*, and the mark refuses later incremental changes and
//!     saves until the client sends the document whole again.
//! * **Every drop and every degradation is observable**: a `window/logMessage`
//!   naming the method, the document and what restores it. Nothing here reads a
//!   log file or a stderr stream — the trace is a protocol message, so it is
//!   read exactly as the responses are, and a trace that could not be sent as a
//!   message would fail these tests.
//!
//! Every claim is measured on an in-memory `lsp_server::Connection`: one message
//! in, the exact messages out, no sleeps and no scheduler timing (the one wait
//! in the file is a failure detector for a message that never arrives). The
//! session's health after each drop is measured the way a client measures it —
//! by asking for something and getting an answer — never by assuming it.

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::Duration;

use arkts_lsp::ServerConfig;
use arkts_lsp::base_db::MAX_INPUT_FILE_BYTES;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::protocol::definition_request;
use arkts_lsp_test_support::protocol::did_change;
use arkts_lsp_test_support::protocol::document_diagnostic_request;
use arkts_lsp_test_support::protocol::initialized;
use arkts_lsp_test_support::protocol::notify;
use arkts_lsp_test_support::protocol::receive_response;
use arkts_lsp_test_support::protocol::request;
use arkts_lsp_test_support::protocol::uri;
use lsp_server::{Connection, ErrorCode, Message, Notification};

/// The fixture project every session here serves: a file with one diagnostic
/// (`DeclarationDuplicateName`, code 3005) on the second `const x`.
fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/diagnostics/binder-duplicate-const/project")
}

fn fixture_path() -> PathBuf {
    fixture_project().join("entry/src/main/ets/pages/Index.ets")
}

fn fixture_text() -> String {
    std::fs::read_to_string(fixture_path()).expect("fixture source")
}

/// The two-file project a save's *consequence* is measured on: an importer and
/// the dependency it imports, so a closed dependency's published text is visible
/// through navigation from the importer.
fn desync_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lsp/desync-save/project")
}

/// A second source path inside the project that no session opens: the document
/// a `didChange` names when the server has nothing open for it.
fn unopened_path() -> PathBuf {
    fixture_project().join("entry/src/main/ets/pages/Other.ets")
}

/// The duplicate-name diagnostic, as the fixture's case declares it
/// (`tests/fixtures/diagnostics/binder-duplicate-const/case.json`).
const DUPLICATE_NAME: i32 = 3005;

/// How long one expected message is waited for. A failure detector, not a
/// synchronisation delay: a live server answers as soon as it has an answer,
/// and only a server that answered nothing waits at all.
const MESSAGE_WAIT: Duration = Duration::from_secs(30);

fn start_session() -> (
    tempfile::TempDir,
    Connection,
    JoinHandle<anyhow::Result<()>>,
) {
    start_session_on(&fixture_project())
}

/// A session over `root`: the project the server discovers and preloads.
fn start_session_on(
    root: &Path,
) -> (
    tempfile::TempDir,
    Connection,
    JoinHandle<anyhow::Result<()>>,
) {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = ServerConfig::new(
        root.to_path_buf(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let (server, client) = Connection::memory();
    let handle = std::thread::spawn(move || arkts_lsp::server::run_connection(server, config));
    (temp, client, handle)
}

/// The handshake on `root`, then each `(path, version, text)` opened.
fn initialize_at(connection: &Connection, root: &Path, open: &[(&Path, i32, &str)]) {
    let params = lsp_types::InitializeParams {
        capabilities: lsp_types::ClientCapabilities::default(),
        workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
            uri: uri(&path_to_uri(root)),
            name: "notification-policy".to_string(),
        }]),
        ..lsp_types::InitializeParams::default()
    };
    connection
        .sender
        .send(request(1, "initialize", params))
        .expect("send initialize");
    assert!(
        receive_response(connection, 1).response_result.is_ok(),
        "the session starts"
    );
    connection
        .sender
        .send(initialized())
        .expect("send initialized");
    // this fixture's SDK root does not exist, so
    // the session's one handshake trace is that it indexed no SDK package. It is
    // consumed here because every test below reads the **next** trace as its own
    // observation; the notice itself is pinned by
    // `detached_workspace.rs::an_attached_project_without_a_discoverable_sdk_accuses_no_ambient_names`.
    let notice = next_trace(connection);
    assert!(
        notice.contains("indexed no SDK package"),
        "the fixture's only handshake trace is the SDK context it never read: {notice}"
    );
    for (path, version, text) in open {
        connection
            .sender
            .send(notify(
                "textDocument/didOpen",
                lsp_types::DidOpenTextDocumentParams {
                    text_document: lsp_types::TextDocumentItem {
                        uri: uri(&path_to_uri(path)),
                        language_id: "arkts".to_string(),
                        version: *version,
                        text: (*text).to_string(),
                    },
                },
            ))
            .expect("send didOpen");
    }
}

/// [`initialize_at`] on the fixture project, with the fixture document open.
fn initialize(connection: &Connection, text: &str, version: i32) {
    initialize_at(
        connection,
        &fixture_project(),
        &[(&fixture_path(), version, text)],
    );
}

/// The next `window/logMessage` the server sends, decoded.
///
/// Bounded, so a server that *silently* drops a notification fails this test
/// instead of hanging it: the trace is the observable, and a drop without one
/// is the defect the policy exists to prevent.
fn next_trace(connection: &Connection) -> String {
    let message = recv_until_or_timeout(
        connection,
        |message| matches!(message, Message::Notification(n) if n.method == "window/logMessage"),
    );
    let Message::Notification(notification) = message else {
        unreachable!("the predicate selected a notification");
    };
    let params: lsp_types::LogMessageParams =
        serde_json::from_value(notification.params).expect("logMessage params");
    assert_eq!(
        params.typ,
        lsp_types::MessageType::WARNING,
        "a dropped notification is a warning, not a note in the log"
    );
    params.message
}

/// [`recv_until`] with the wait this file's failure detector applies.
fn recv_until_or_timeout(connection: &Connection, predicate: impl Fn(&Message) -> bool) -> Message {
    let deadline = std::time::Instant::now() + MESSAGE_WAIT;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let message = connection
            .receiver
            .recv_timeout(remaining)
            .unwrap_or_else(|error| {
                panic!("no matching message arrived within {MESSAGE_WAIT:?}: {error}")
            });
        if predicate(&message) {
            return message;
        }
    }
}

/// The diagnostic codes the server reports for the fixture document.
fn diagnostic_codes(connection: &Connection, id: i32) -> Vec<i32> {
    connection
        .sender
        .send(document_diagnostic_request(
            id,
            &path_to_uri(&fixture_path()),
            None,
        ))
        .expect("send diagnostic");
    let response = receive_response(connection, id);
    let result: lsp_types::DocumentDiagnosticReportResult = serde_json::from_value(
        response
            .response_result
            .expect("a diagnostic request is answered"),
    )
    .expect("a document diagnostic report");
    let lsp_types::DocumentDiagnosticReportResult::Report(
        lsp_types::DocumentDiagnosticReport::Full(full),
    ) = result
    else {
        panic!("the fixture document is answered with a full report: {result:?}");
    };
    full.full_document_diagnostic_report
        .items
        .iter()
        .filter_map(|item| match item.code.as_ref() {
            Some(lsp_types::NumberOrString::Number(code)) => Some(*code),
            _ => None,
        })
        .collect()
}

/// A document-scoped request for a **desynchronised** URI is refused, not
/// answered from the server's last vouched text (W5-F7).
///
/// The divergence is *known* (the notification policy recorded it), so an
/// answer computed from that text would present a document the client did not
/// send as its own. The refusal reuses the server's existing stale-content
/// code (`ContentModified`, the one a pooled request already answers when the
/// snapshot moved under it) and names the method, the URI and the recovery.
fn assert_diagnostic_refused(connection: &Connection, id: i32) {
    connection
        .sender
        .send(document_diagnostic_request(
            id,
            &path_to_uri(&fixture_path()),
            None,
        ))
        .expect("send diagnostic");
    let response = receive_response(connection, id);
    let error = response
        .response_result
        .expect_err("a document-scoped request during a divergence is refused, not answered");
    assert_eq!(
        error.code,
        ErrorCode::ContentModified as i32,
        "the refusal reuses the stale-content code the pooled path already answers with: {error:?}"
    );
    assert!(
        error.message.contains("textDocument/diagnostic")
            && error.message.contains("desynchronised"),
        "the refusal names the method and the state: {error:?}"
    );
    assert!(
        error.message.contains("textDocument/didClose")
            || error.message.contains("textDocument/didOpen"),
        "the refusal names the recovery the client can send: {error:?}"
    );
}

/// The line a `textDocument/definition` request for the importer's `helper`
/// reference lands on.
fn definition_line(connection: &Connection, id: i32, importer: &Path) -> u32 {
    connection
        .sender
        .send(definition_request(
            id,
            &path_to_uri(importer),
            lsp_types::Position {
                line: 1,
                character: 14,
            },
        ))
        .expect("send definition");
    let response = receive_response(connection, id);
    let result: lsp_types::GotoDefinitionResponse = serde_json::from_value(
        response
            .response_result
            .expect("a definition request is answered"),
    )
    .expect("a definition response");
    let location = match result {
        lsp_types::GotoDefinitionResponse::Scalar(location) => location,
        lsp_types::GotoDefinitionResponse::Array(mut locations) => locations.pop().expect("one"),
        lsp_types::GotoDefinitionResponse::Link(mut links) => {
            let link = links.pop().expect("one");
            lsp_types::Location {
                uri: link.target_uri,
                range: link.target_selection_range,
            }
        }
    };
    assert!(
        location.uri.as_str().ends_with("helper.ets"),
        "the definition resolves to the dependency: {location:?}"
    );
    location.range.start.line
}

/// One content change: a range replacement, or a whole-document replacement.
fn change(
    range: Option<lsp_types::Range>,
    text: &str,
) -> lsp_types::TextDocumentContentChangeEvent {
    lsp_types::TextDocumentContentChangeEvent {
        range,
        range_length: None,
        text: text.to_string(),
    }
}

fn range(start: (u32, u32), end: (u32, u32)) -> lsp_types::Range {
    lsp_types::Range {
        start: lsp_types::Position {
            line: start.0,
            character: start.1,
        },
        end: lsp_types::Position {
            line: end.0,
            character: end.1,
        },
    }
}

/// An inverted range: `start` is after `end`, which no change computed from the
/// document can be. This is what a client sends when its text is not the
/// server's.
fn inverted() -> lsp_types::Range {
    range((1, 9), (1, 0))
}

fn shutdown(connection: &Connection, handle: JoinHandle<anyhow::Result<()>>) {
    connection
        .sender
        .send(request(90, "shutdown", serde_json::Value::Null))
        .expect("send shutdown");
    assert!(receive_response(connection, 90).response_result.is_ok());
    connection
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .expect("send exit");
    handle
        .join()
        .expect("server thread")
        .expect("clean exit: no notification ended the session");
}

// ------------------------------------------------------- malformed payloads

/// Every document-synchronisation notification with a payload that does not
/// parse is dropped, the client is told, and the session keeps serving.
///
/// Mutation evidence: restoring the `?` on any of the four arms makes the trace
/// wait fail for that method (no trace is sent; the session is gone) and the
/// diagnostic request after it is never answered — the connection closes and
/// `receive_response` panics.
#[test]
fn a_malformed_document_notification_is_dropped_and_the_session_answers() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);

    let malformed: [&str; 4] = [
        "textDocument/didOpen",
        "textDocument/didChange",
        "textDocument/didSave",
        "textDocument/didClose",
    ];
    for (offset, method) in malformed.iter().enumerate() {
        connection
            .sender
            .send(notify(method, serde_json::Value::Null))
            .expect("send malformed notification");
        let trace = next_trace(&connection);
        println!("NOTIFICATION-POLICY malformed {method}: {trace}");
        assert!(
            trace.contains(method),
            "the trace names the notification that was dropped: {trace}"
        );
        assert!(
            trace.contains("did not parse"),
            "the trace says why it was dropped: {trace}"
        );
        assert!(
            trace.contains("re-send"),
            "the trace says what the client can do about it: {trace}"
        );

        // The session is alive: the document the malformed notification named
        // is still there, and its diagnostics are unchanged.
        let codes = diagnostic_codes(&connection, 10 + offset as i32);
        assert_eq!(
            codes,
            vec![DUPLICATE_NAME],
            "the session still answers after a malformed {method}: {codes:?}"
        );
    }
    shutdown(&connection, handle);
}

/// The watcher arm's malformed payload is the case the policy was first
/// written for; it is dropped with the same trace as the rest.
#[test]
fn a_malformed_watcher_notification_is_dropped_and_the_session_answers() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);

    connection
        .sender
        .send(notify(
            "workspace/didChangeWatchedFiles",
            serde_json::Value::Null,
        ))
        .expect("send malformed watcher notification");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY malformed watcher: {trace}");
    assert!(
        trace.contains("workspace/didChangeWatchedFiles") && trace.contains("did not parse"),
        "the watcher's malformed payload is dropped with the shared trace: {trace}"
    );
    assert_eq!(
        diagnostic_codes(&connection, 10),
        vec![DUPLICATE_NAME],
        "the session answers after the drop"
    );
    shutdown(&connection, handle);
}

/// A watcher event that names no workspace path is dropped too, and the drop is
/// counted in a trace instead of being silent.
#[test]
fn a_watcher_event_outside_the_workspace_is_reported_as_dropped() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);

    connection
        .sender
        .send(notify(
            "workspace/didChangeWatchedFiles",
            lsp_types::DidChangeWatchedFilesParams {
                changes: vec![
                    lsp_types::FileEvent {
                        uri: uri("untitled:Untitled-1"),
                        typ: lsp_types::FileChangeType::CHANGED,
                    },
                    lsp_types::FileEvent {
                        uri: uri(&path_to_uri(&unopened_path())),
                        typ: lsp_types::FileChangeType::CREATED,
                    },
                ],
            },
        ))
        .expect("send watcher notification");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY watcher drop: {trace}");
    assert!(
        trace.contains("dropped 1 of 2 workspace/didChangeWatchedFiles events"),
        "the trace counts the events that named no workspace path: {trace}"
    );
    assert_eq!(
        diagnostic_codes(&connection, 10),
        vec![DUPLICATE_NAME],
        "the session answers after the drop"
    );
    shutdown(&connection, handle);
}

// --------------------------------------------------- edits that do not apply

/// A change for a document the server does not have open is dropped with a
/// trace that says what opens it — the client and the server do not agree on
/// which documents are open, and a newer version is not the answer to that.
#[test]
fn a_change_for_an_unopened_document_is_dropped_with_a_trace() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);

    connection
        .sender
        .send(did_change(
            &path_to_uri(&unopened_path()),
            1,
            vec![change(None, "const x = 1;\n")],
        ))
        .expect("send didChange");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY unopened document: {trace}");
    assert!(
        trace.contains("no open document") && trace.contains("didOpen"),
        "the trace names the state and the message that fixes it: {trace}"
    );
    assert_eq!(
        diagnostic_codes(&connection, 10),
        vec![DUPLICATE_NAME],
        "the session answers after the drop"
    );
    shutdown(&connection, handle);
}

/// A change the server has already moved past is a re-delivery: it is dropped,
/// the client is told, and **nothing is marked** — the open document is ahead
/// of the notification, so the next change still applies.
///
/// Mutation evidence: marking the document here (the blanket "any rejected
/// change desynchronises") makes the third change below be refused instead of
/// applied, and the duplicate disappears from the diagnostics while the test
/// expects it — the same red a silent divergence would produce.
#[test]
fn a_change_the_server_has_moved_past_is_dropped_without_marking_the_document() {
    let (_temp, connection, handle) = start_session();
    // The overlay starts at version 1; the first change moves the document to
    // version 2, so a second notification at version 2 is stale.
    initialize(&connection, "const x = 1;\nconst x = 2;\n", 1);

    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            2,
            // `const x = 1;` -> `const x = 9;`: the digit, not the name.
            vec![change(Some(range((0, 10), (0, 11))), "9")],
        ))
        .expect("send didChange");
    // A version the server has moved past.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            2,
            vec![change(Some(range((0, 10), (0, 11))), "8")],
        ))
        .expect("send stale didChange");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY stale change: {trace}");
    assert!(
        trace.contains("already at version 2") && trace.contains("re-delivery"),
        "the trace says the change arrived too late and changed nothing: {trace}"
    );
    assert!(
        !trace.contains("desynchronised"),
        "a re-delivery is not a divergence: {trace}"
    );

    // The document was not marked: the next change applies, and it is the
    // change that removes the duplicate, so the answer proves it applied.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            3,
            vec![change(Some(range((1, 0), (1, 12))), "const y = 2;")],
        ))
        .expect("send didChange");
    assert_eq!(
        diagnostic_codes(&connection, 10),
        Vec::<i32>::new(),
        "the stale notification did not cost the client its next edit"
    );
    shutdown(&connection, handle);
}

/// The `VersionTooOld` trace distinguishes a whole-document resynchronisation
/// attempt from a re-delivered incremental change, and states the version rule
/// (W5-F3).
///
/// A whole-document batch at the server's version is not a "re-delivery": it is
/// a client trying to resync, and the message must say the version has to be
/// strictly greater for the batch to apply.
#[test]
fn a_whole_document_batch_at_the_server_version_is_reported_as_a_resync_attempt() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);

    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            1,
            vec![change(None, "const x = 1;\nconst y = 2;\n")],
        ))
        .expect("send the whole document at the server version");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY whole document at the server version: {trace}");
    assert!(
        trace.contains("already at version 1")
            && trace.contains("strictly greater")
            && trace.contains("whole document")
            && trace.contains("resynchronisation attempt"),
        "the trace says the version gate refused a resync attempt and how to make it apply: \
         {trace}"
    );
    assert!(
        !trace.contains("re-delivery"),
        "a whole-document batch at the server version is not a re-delivery: {trace}"
    );
    assert!(
        !trace.contains("desynchronised"),
        "a version the server has moved past is a drop, not a divergence: {trace}"
    );
    // The document is untouched and unmarked: a request still answers.
    assert_eq!(diagnostic_codes(&connection, 10), vec![DUPLICATE_NAME]);
    shutdown(&connection, handle);
}

/// A `didSave`/`didClose` for a URI the server has nothing open for changes
/// nothing, and is reported as the no-op it is (W5-F4): "every drop is
/// observable" is literal, not a claim about the drops that happen to name an
/// open document.
#[test]
fn a_save_or_close_of_an_unopened_document_is_reported_as_a_no_op() {
    let (_temp, connection, handle) = start_session();
    // No document is opened at all.
    initialize_at(&connection, &fixture_project(), &[]);

    connection
        .sender
        .send(notify(
            "textDocument/didSave",
            lsp_types::DidSaveTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&path_to_uri(&unopened_path())),
                },
                text: None,
            },
        ))
        .expect("send didSave for an unopened document");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY save no-op: {trace}");
    assert!(
        trace.contains("textDocument/didSave")
            && trace.contains("no open document")
            && trace.contains("nothing is changed"),
        "the save no-op is observable: {trace}"
    );

    connection
        .sender
        .send(notify(
            "textDocument/didClose",
            lsp_types::DidCloseTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&path_to_uri(&unopened_path())),
                },
            },
        ))
        .expect("send didClose for an unopened document");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY close no-op: {trace}");
    assert!(
        trace.contains("textDocument/didClose")
            && trace.contains("no open document")
            && trace.contains("no overlay to drop")
            && trace.contains("private-input accounting and synchronisation state are unchanged"),
        "the close no-op is observable: {trace}"
    );
    // The session still answers.
    assert_eq!(diagnostic_codes(&connection, 10), Vec::<i32>::new());
    shutdown(&connection, handle);
}

/// A range the server cannot apply means the client's text is not the
/// server's: the batch is refused **whole** (the document keeps the last text
/// the server could vouch for), the URI is marked desynchronised, and the
/// incremental change after it is refused rather than applied to a text known
/// to be different.
///
/// Three claims, each with its own observable:
///
/// 1. *None of the batch applied.* Its first change alone would remove the
///    duplicate, so a partially applied batch is a diagnostic-free document.
///    The session-level observable is the **mark**: a document-scoped request
///    for the URI is refused with `ContentModified` (W5-F7), which is only
///    true while the server still holds the pre-batch text; the all-or-nothing
///    property itself is pinned at the unit level
///    (`text::edit::tests::a_rejected_batch_leaves_the_document_untouched`).
/// 2. *The mark refuses the next delta.* The refusal is traced, and the delta
///    still does not clear the mark — a later request is refused too.
/// 3. *The refusal is visible.* The trace names the document, the failure and
///    the message that restores it.
#[test]
fn an_unapplicable_edit_keeps_the_last_good_text_and_refuses_the_next_delta() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);
    assert_eq!(
        diagnostic_codes(&connection, 10),
        vec![DUPLICATE_NAME],
        "the fixture starts with its one diagnostic"
    );

    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            2,
            vec![
                // Applies cleanly on its own, and removes the duplicate.
                change(Some(range((1, 0), (1, 12))), "const y = 2;"),
                // The range is inverted against this text: nothing applies.
                change(Some(inverted()), "z"),
            ],
        ))
        .expect("send the rejected batch");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY rejected batch: {trace}");
    assert!(
        trace.contains("textDocument/didChange")
            && trace.contains("invalid UTF-16 position")
            && trace.contains("desynchronised"),
        "the trace names the method, the failure and the state: {trace}"
    );
    assert!(
        trace.contains("none of the batch was applied"),
        "the trace says the batch is all-or-nothing: {trace}"
    );
    // The URI is marked: a document-scoped request is refused instead of being
    // answered from the text the server kept.
    assert_diagnostic_refused(&connection, 11);

    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            3,
            vec![change(Some(range((1, 0), (1, 12))), "const y = 2;")],
        ))
        .expect("send the delta that would remove the duplicate");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY refused delta: {trace}");
    assert!(
        trace.contains("desynchronised") && trace.contains("refused"),
        "the incremental change is refused while the document is desynchronised: {trace}"
    );
    assert!(
        trace.contains("textDocument/didClose")
            && trace.contains("textDocument/didOpen")
            && trace.contains("full replacement"),
        "the advice names the recovery an incremental client actually has — `didClose` + \
         `didOpen` — as well as the full replacement a fully-syncing client could send: {trace}"
    );
    // The refused delta did not clear the mark: the URI is still desynchronised,
    // so the request is refused again.
    assert_diagnostic_refused(&connection, 12);
    shutdown(&connection, handle);
}

/// A change whose position names no byte of the server's text is refused the
/// way an inverted range is — one policy, one trace, one mark: none of the
/// batch is applied, the client is told which position failed, the URI is
/// marked desynchronised, and the next delta is refused until the document
/// arrives whole.
///
/// This is the shape the W5 review reproduced with zero traces and a clamped
/// application (`codes [3005] -> [3005,3005]`): a change computed against a
/// *longer* client buffer — the server's text is behind because it dropped a
/// change the client believes applied — used to be clamped to the last line
/// and applied. A clamp is the right answer for a *query* and the wrong one for
/// an edit, which is why the batch is refused instead: the insertion below is a
/// second `const x = 2;`, so a clamped application would corrupt the overlay.
/// The session-level observable is the mark — a document-scoped request is
/// refused with `ContentModified` (W5-F7) — and the unit test
/// (`text::edit::tests::an_out_of_range_position_refuses_the_whole_batch`)
/// pins that the text is untouched. The shape here is a **line the text does
/// not have**, which the specification says nothing about and which proves the
/// two texts' line counts differ; the one shape it *does* define as a clamp — a
/// `character` past its line's length — is applied and reported instead
/// ([`a_lenient_end_of_line_position_is_clamped_and_costs_no_synchronisation`]).
#[test]
fn an_out_of_range_position_is_refused_and_marks_the_document() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);
    assert_eq!(
        diagnostic_codes(&connection, 10),
        vec![DUPLICATE_NAME],
        "the fixture starts with its one diagnostic"
    );

    // The fixture has three lines; a client whose buffer is longer computes a
    // change on line 9.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            2,
            vec![change(Some(range((9, 0), (9, 1))), "const x = 2;\n")],
        ))
        .expect("send the past-end change");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY out-of-range position: {trace}");
    assert!(
        trace.contains("textDocument/didChange")
            && trace.contains("invalid UTF-16 position")
            && trace.contains("line 9")
            && trace.contains("none of the batch was applied")
            && trace.contains("desynchronised"),
        "the trace names the method, the position, the consequence and the state: {trace}"
    );
    // The mark is the observable: the URI is refused, so no answer is taken
    // from the text a clamped application would have corrupted.
    assert_diagnostic_refused(&connection, 11);

    // The mark refuses the next delta, exactly as an inverted range does.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            3,
            vec![change(Some(range((1, 0), (1, 12))), "const y = 2;")],
        ))
        .expect("send the delta that would remove the duplicate");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY refused delta: {trace}");
    assert!(
        trace.contains("desynchronised") && trace.contains("refused"),
        "the incremental change is refused while the document is desynchronised: {trace}"
    );
    assert_diagnostic_refused(&connection, 12);

    // The whole document restores it: the new refusal is the existing policy,
    // not a dead end.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            4,
            vec![change(None, "const x = 1;\nconst y = 2;\n")],
        ))
        .expect("send the whole document");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY re-synchronised: {trace}");
    assert!(
        trace.contains("synchronised again"),
        "the whole document is the recovery, and it is reported: {trace}"
    );
    assert_eq!(
        diagnostic_codes(&connection, 13),
        Vec::<i32>::new(),
        "the document holds the replacement, which has no duplicate"
    );
    shutdown(&connection, handle);
}

/// A **document-scoped** request for a desynchronised URI is refused with
/// `ContentModified`; a request that names no document is still answered, and a
/// `didOpen` restores the document-scoped answer (W5-F7).
///
/// The gate lives on the handler table, not on the pooled path: the pooled
/// `textDocument/diagnostic` and the `Inline` `textDocument/documentSymbol` are
/// both refused, while `workspace/diagnostic` — which names no URI — is not.
#[test]
fn a_document_scoped_request_for_a_divergence_is_refused() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);

    // Mark the URI by refusing an inverted range.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            2,
            vec![change(Some(inverted()), "z")],
        ))
        .expect("send the rejected change");
    assert!(
        next_trace(&connection).contains("desynchronised"),
        "the divergence is traced when it is detected"
    );

    // The pooled document-scoped request is refused.
    assert_diagnostic_refused(&connection, 10);

    // The `Inline` document-scoped request is refused by the same gate.
    connection
        .sender
        .send(request(
            11,
            "textDocument/documentSymbol",
            lsp_types::DocumentSymbolParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&path_to_uri(&fixture_path())),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .expect("send documentSymbol");
    let response = receive_response(&connection, 11);
    let error = response
        .response_result
        .expect_err("an Inline document-scoped request is refused too");
    assert_eq!(
        error.code,
        ErrorCode::ContentModified as i32,
        "the Inline refusal uses the same code: {error:?}"
    );
    assert!(
        error.message.contains("textDocument/documentSymbol"),
        "the refusal names the method: {error:?}"
    );

    // A request that names no document is not gated.
    connection
        .sender
        .send(request(
            12,
            "workspace/diagnostic",
            lsp_types::WorkspaceDiagnosticParams {
                identifier: None,
                previous_result_ids: Vec::new(),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .expect("send workspace diagnostic");
    let response = receive_response(&connection, 12);
    assert!(
        response.response_result.is_ok(),
        "a request that names no document is answered, not gated: {response:?}"
    );

    // The recovery restores the document-scoped answer.
    connection
        .sender
        .send(notify(
            "textDocument/didOpen",
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: uri(&path_to_uri(&fixture_path())),
                    language_id: "arkts".to_string(),
                    version: 3,
                    text: fixture_text(),
                },
            },
        ))
        .expect("send the recovery didOpen");
    assert!(
        next_trace(&connection).contains("synchronised again"),
        "the recovery is reported"
    );
    assert_eq!(
        diagnostic_codes(&connection, 13),
        vec![DUPLICATE_NAME],
        "the document-scoped request answers again once the divergence is over"
    );
    shutdown(&connection, handle);
}

/// A position LSP 3.17 **defines** as a clamp — a `character` past the end of a
/// line the server's text has ("If the character value is greater than the line
/// length it defaults back to the line length") — is applied at the line's end,
/// reported as a clamp, and costs the document nothing. The contrast with the
/// refusal above is the point of the W23-F1 rework: refusing this shape loses
/// the edit *and* freezes the document's synchronisation, for a position the
/// specification blesses and a same-text client can compute.
///
/// Four claims, each with a **positive** observable rather than the absence of
/// a trace:
///
/// 1. *The edit applied, at the line's end.* The overlay declares `helper` on
///    line 1 (24 UTF-16 units); the change spells that line's end as character
///    25 and replaces the line with a comment plus the declaration, so the
///    definition moves to line 2.
/// 2. *The clamp is reported.* One trace names the method, the position the
///    client sent, the line's length, and that the document is synchronised.
/// 3. *Nothing was marked.* The next incremental change (an insertion at the
///    start of line 2) applies and moves the definition to line 3.
/// 4. *The save is not refused either.* After a `didClose`, navigation answers
///    from the text the save published: line 3, where the file on disk declares
///    `helper` on line 0.
#[test]
fn a_lenient_end_of_line_position_is_clamped_and_costs_no_synchronisation() {
    let root = desync_project();
    let (_temp, connection, handle) = start_session_on(&root);
    let importer = root.join("entry/src/main/ets/pages/Index.ets");
    let dependency = root.join("entry/src/main/ets/helper.ets");
    let importer_text = std::fs::read_to_string(&importer).expect("importer source");
    // `helper` is declared on line 1 of the overlay (line 0 on disk).
    let overlay = "const pad = 1;\nexport const helper = 1;\n";
    initialize_at(
        &connection,
        &root,
        &[(&importer, 1, &importer_text), (&dependency, 1, overlay)],
    );
    assert_eq!(
        definition_line(&connection, 10, &importer),
        1,
        "while the dependency is open, its overlay is what navigation answers from"
    );

    // Line 1 is `export const helper = 1;` — 24 UTF-16 units — and the change
    // spells its end as character 25: the lenient spelling this rework exists
    // for.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&dependency),
            2,
            vec![change(
                Some(range((1, 0), (1, 25))),
                "// moved\nexport const helper = 1;",
            )],
        ))
        .expect("send the lenient change");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY clamped change: {trace}");
    assert!(
        trace.contains("clamped textDocument/didChange")
            && trace.contains("line 1, character 25")
            && trace.contains("24 UTF-16 code units"),
        "the trace names the method, the position the client sent and the line's length: {trace}"
    );
    assert!(
        !trace.contains("desynchronised"),
        "the specification's clamp is not a client/server disagreement: {trace}"
    );
    assert_eq!(
        definition_line(&connection, 11, &importer),
        2,
        "the clamped change applied at the line's end — the declaration moved one line down"
    );

    // No mark was set: an incremental change applies.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&dependency),
            3,
            vec![change(Some(range((2, 0), (2, 0))), "// x\n")],
        ))
        .expect("send the delta after the clamp");
    assert_eq!(
        definition_line(&connection, 12, &importer),
        3,
        "an incremental change still applies after a clamped one — nothing was marked"
    );

    // And the save is not refused: after the close, navigation answers from the
    // text the save published. The file on disk declares `helper` on line 0, so
    // line 3 is the overlay's text, published by an accepted save.
    connection
        .sender
        .send(notify(
            "textDocument/didSave",
            lsp_types::DidSaveTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&path_to_uri(&dependency)),
                },
                text: None,
            },
        ))
        .expect("send didSave");
    connection
        .sender
        .send(notify(
            "textDocument/didClose",
            lsp_types::DidCloseTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&path_to_uri(&dependency)),
                },
            },
        ))
        .expect("send didClose");
    assert_eq!(
        definition_line(&connection, 13, &importer),
        3,
        "the clamped change cost the document neither its edits nor its save: the save \
         published the overlay, and the close falls back to it"
    );
    shutdown(&connection, handle);
}

/// The **count** of clamp traces one notification emits is bounded (W27-F2):
/// the first four (`TRACED_CLAMPED_POSITIONS` in `server::dispatch`) are named
/// individually and the rest are summarised, so a batch of N clamped changes
/// cannot turn into N log lines.
///
/// Reading exactly five traces is discriminating in both directions: an
/// uncapped server emits a per-clamp trace as the fifth (the summary assertion
/// fails), and a server that silently dropped the extras never sends the
/// summary (the fifth read times out).
#[test]
fn a_batch_of_clamped_changes_is_reported_with_a_bounded_number_of_traces() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);

    // Six changes, each an insertion at a clamped line end (character 100 is
    // past every line): six clamps, one notification.
    let changes: Vec<_> = (0..6)
        .map(|_| change(Some(range((0, 100), (0, 100))), "x"))
        .collect();
    connection
        .sender
        .send(did_change(&path_to_uri(&fixture_path()), 2, changes))
        .expect("send the clamped batch");

    // The cap is 4 (the dispatch constant); read one past it.
    let mut traces = Vec::new();
    for _ in 0..5 {
        traces.push(next_trace(&connection));
    }
    for trace in &traces[..4] {
        assert!(
            trace.contains("clamped textDocument/didChange"),
            "the first four traces name individual clamps: {trace}"
        );
    }
    let summary = traces.last().expect("the summary trace");
    // The summary's **count** is pinned by the exact phrase, not by a bare
    // digit: the same line carries "at version 2", so a `contains('2')` would
    // stay green for any remaining count.
    assert!(
        summary.contains("clamped 2 further position(s) in textDocument/didChange"),
        "the fifth trace summarises the two clamps past the cap: {summary}"
    );
    assert_eq!(
        diagnostic_codes(&connection, 10),
        vec![DUPLICATE_NAME],
        "the clamped batch applied and did not desynchronise the document"
    );
    shutdown(&connection, handle);
}

/// A save of a desynchronised document is refused too: publishing the server's
/// text as the file's would write a text the server knows is not the client's
/// into the input database, where it outlives the overlay.
///
/// The consequence is measured, not argued. The fixture project has an importer
/// (`pages/Index.ets`) and a dependency (`helper.ets`), and the session opens
/// the dependency with an overlay that declares `helper` on a **different
/// line** than the file on disk. Navigation answers from the overlay while the
/// document is open; after a close it answers from the file's published input,
/// which is the text a save publishes. So the line the definition lands on after
/// the close says which text the save wrote: the disk's line with the refusal,
/// the overlay's line without it.
#[test]
fn a_save_of_a_desynchronised_document_is_refused() {
    let root = desync_project();
    let (_temp, connection, handle) = start_session_on(&root);
    let importer = root.join("entry/src/main/ets/pages/Index.ets");
    let dependency = root.join("entry/src/main/ets/helper.ets");
    // The overlay declares `helper` on line 1; the file on disk declares it on
    // line 0.
    let importer_text = std::fs::read_to_string(&importer).expect("importer source");
    let overlay = "const pad = 1;\nexport const helper = 1;\n";
    initialize_at(
        &connection,
        &root,
        &[(&importer, 1, &importer_text), (&dependency, 1, overlay)],
    );
    assert_eq!(
        definition_line(&connection, 10, &importer),
        1,
        "while the dependency is open, its overlay is what navigation answers from"
    );

    // A change the server cannot apply marks the dependency desynchronised.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&dependency),
            2,
            vec![change(Some(inverted()), "z")],
        ))
        .expect("send the rejected change");
    assert!(next_trace(&connection).contains("desynchronised"));

    connection
        .sender
        .send(notify(
            "textDocument/didSave",
            lsp_types::DidSaveTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&path_to_uri(&dependency)),
                },
                text: None,
            },
        ))
        .expect("send didSave");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY refused save: {trace}");
    assert!(
        trace.contains("textDocument/didSave") && trace.contains("desynchronised"),
        "the save is refused with a trace naming the method and the state: {trace}"
    );

    // Close the dependency: navigation now reads its published input, so the
    // line answers what the save published.
    connection
        .sender
        .send(notify(
            "textDocument/didClose",
            lsp_types::DidCloseTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&path_to_uri(&dependency)),
                },
            },
        ))
        .expect("send didClose");
    assert_eq!(
        definition_line(&connection, 11, &importer),
        0,
        "the refused save did not publish the diverged overlay as the file: the \
         dependency's input is still the text on disk"
    );
    shutdown(&connection, handle);
}

/// The whole document is what re-synchronises a desynchronised one: a change
/// whose batch carries a full replacement applies (a whole text has no base to
/// disagree about), the mark is lifted, and the next incremental change applies
/// again. The recovery is in the log beside the warning that opened it.
#[test]
fn the_whole_document_re_synchronises_a_desynchronised_document() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);

    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            2,
            vec![change(Some(inverted()), "z")],
        ))
        .expect("send the rejected change");
    assert!(next_trace(&connection).contains("desynchronised"));

    // The whole document, at the client's version.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            3,
            vec![change(None, "const x = 1;\nconst y = 2;\n")],
        ))
        .expect("send the whole document");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY re-synchronised: {trace}");
    assert!(
        trace.contains("synchronised again"),
        "the recovery is reported: {trace}"
    );
    assert_eq!(
        diagnostic_codes(&connection, 10),
        Vec::<i32>::new(),
        "the full replacement is what the server now holds"
    );

    // And incremental changes apply again: this one re-introduces the
    // duplicate.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            4,
            vec![change(Some(range((1, 0), (1, 12))), "const x = 2;")],
        ))
        .expect("send didChange");
    assert_eq!(
        diagnostic_codes(&connection, 11),
        vec![DUPLICATE_NAME],
        "the document is editable again after the whole text arrived"
    );
    shutdown(&connection, handle);
}

/// A `didOpen` re-synchronises as well — it is the other message that carries a
/// whole document — and it is the only one that can open a document the server
/// has nothing for.
#[test]
fn a_did_open_re_synchronises_a_desynchronised_document() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);

    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            2,
            vec![change(Some(inverted()), "z")],
        ))
        .expect("send the rejected change");
    assert!(next_trace(&connection).contains("desynchronised"));

    connection
        .sender
        .send(notify(
            "textDocument/didOpen",
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: uri(&path_to_uri(&fixture_path())),
                    language_id: "arkts".to_string(),
                    version: 7,
                    text: "const x = 1;\nconst y = 2;\n".to_string(),
                },
            },
        ))
        .expect("send didOpen");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY didOpen re-synchronised: {trace}");
    assert!(
        trace.contains("synchronised again") && trace.contains("didOpen"),
        "the didOpen is reported as the resynchronisation: {trace}"
    );
    assert_eq!(
        diagnostic_codes(&connection, 10),
        Vec::<i32>::new(),
        "the reopened text is what the server holds"
    );

    // The version the client stated is the version the server now has: a change
    // at 8 applies, and the document is served normally again.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            8,
            vec![change(Some(range((1, 0), (1, 12))), "const x = 2;")],
        ))
        .expect("send didChange");
    assert_eq!(
        diagnostic_codes(&connection, 11),
        vec![DUPLICATE_NAME],
        "the reopened document is editable again"
    );
    shutdown(&connection, handle);
}

// ------------------------------------------------- texts past the input limit

/// A text of exactly `len` bytes that starts with `prefix` and is padded with a
/// line comment, so a text that *were* held parses as `prefix` plus comment and
/// the padding produces no diagnostics of its own.
fn padded_to(len: usize, prefix: &str) -> String {
    assert!(prefix.len() + 3 <= len, "the prefix fits in {len} bytes");
    let mut text = String::with_capacity(len);
    text.push_str(prefix);
    text.push_str("// ");
    let chunk = "pad ".repeat(256);
    while text.len() + chunk.len() <= len {
        text.push_str(&chunk);
    }
    while text.len() < len {
        text.push(' ');
    }
    assert_eq!(text.len(), len);
    text
}

/// A whole-document text past the per-file input limit that **would** carry the
/// fixture's duplicate-const diagnostic if the server ever held it: so the
/// tests below can tell "the server refused to hold it" from "the server held
/// it" by what the document reports, not by counting traces alone.
fn oversized_text_with_a_duplicate() -> String {
    let mut text = String::with_capacity(MAX_INPUT_FILE_BYTES as usize + 512);
    while text.len() <= MAX_INPUT_FILE_BYTES as usize {
        text.push_str("const dup = 1;\nconst dup = 2;\n");
    }
    text
}

/// A `didOpen` past the per-file input limit opens nothing, the client is told
/// why, and the session keeps serving: the document is not open (it reports
/// nothing, where the text that was refused would have reported the duplicate),
/// the URI is desynchronised so the next delta is refused explicitly, and a
/// `didOpen` of a text within the limit opens it normally.
///
/// Mutation evidence: removing the boundary check makes the first trace wait
/// fail (the oversized text is opened instead of refused) and the diagnostics
/// after it report the duplicate the refused text carries.
#[test]
fn an_oversized_did_open_is_refused_and_opens_nothing() {
    let (_temp, connection, handle) = start_session();
    initialize_at(&connection, &fixture_project(), &[]);

    connection
        .sender
        .send(notify(
            "textDocument/didOpen",
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: uri(&path_to_uri(&fixture_path())),
                    language_id: "arkts".to_string(),
                    version: 1,
                    text: oversized_text_with_a_duplicate(),
                },
            },
        ))
        .expect("send the oversized didOpen");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY oversized didOpen: {trace}");
    assert!(
        trace.contains("textDocument/didOpen")
            && trace.contains(&MAX_INPUT_FILE_BYTES.to_string())
            && trace.contains("nothing was opened")
            && trace.contains("desynchronised"),
        "the trace names the method, the limit, the consequence and the state: {trace}"
    );

    // The refused text is not the open document, and the URI is marked: a
    // document-scoped request is refused (W5-F7) rather than answered from the
    // disk text the server still holds for the path.
    assert_diagnostic_refused(&connection, 10);
    // The mark is set: the next delta is refused as a desynchronised document,
    // not as one the server never had open.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            2,
            vec![change(Some(range((0, 0), (0, 0))), "x")],
        ))
        .expect("send the delta");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY after the refused open: {trace}");
    assert!(
        trace.contains("desynchronised") && !trace.contains("no open document"),
        "the document is desynchronised, and the client is told so: {trace}"
    );
    assert!(
        trace.contains("didOpen") && !trace.contains("full replacement"),
        "the advice names the message that can actually work here: nothing is open, so a \
         full-document change is refused as one the server has no document for: {trace}"
    );

    // ... and that is measured, not argued: the recovery the message does *not*
    // name — a full-document change — is dropped as `NotOpen`, so a client sent
    // to it would need a second round trip to learn what this trace says.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            2,
            vec![change(None, "const x = 1;\n")],
        ))
        .expect("send the whole document while nothing is open");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY whole document while nothing is open: {trace}");
    assert!(
        trace.contains("no open document"),
        "a full-document change cannot open a document the server has nothing for: {trace}"
    );

    // A save in the same state gets the same advice: the mark is about the
    // document, not about the method that hit it.
    connection
        .sender
        .send(notify(
            "textDocument/didSave",
            lsp_types::DidSaveTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&path_to_uri(&fixture_path())),
                },
                text: None,
            },
        ))
        .expect("send didSave while nothing is open");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY refused save while nothing is open: {trace}");
    assert!(
        trace.contains("textDocument/didSave")
            && trace.contains("didOpen")
            && !trace.contains("full replacement"),
        "the save refusal names the same recovery the change refusal does: {trace}"
    );

    // A text within the limit opens it, and the log says the disagreement is
    // over. The document is then editable.
    connection
        .sender
        .send(notify(
            "textDocument/didOpen",
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: uri(&path_to_uri(&fixture_path())),
                    language_id: "arkts".to_string(),
                    version: 3,
                    text: "const x = 1;\nconst y = 2;\n".to_string(),
                },
            },
        ))
        .expect("send the small didOpen");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY recovered: {trace}");
    assert!(
        trace.contains("synchronised again") && trace.contains("didOpen"),
        "the recovery sits in the log beside the warning that opened it: {trace}"
    );
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            4,
            vec![change(Some(range((1, 0), (1, 12))), "const x = 2;")],
        ))
        .expect("send the change that re-introduces the duplicate");
    assert_eq!(
        diagnostic_codes(&connection, 11),
        vec![DUPLICATE_NAME],
        "the document opened by the small didOpen is editable"
    );
    shutdown(&connection, handle);
}

/// A change batch whose **result** would be past the per-file input limit —
/// every text in it small — is refused whole, the document keeps the text the
/// server could vouch for, the URI is desynchronised, and a full replacement
/// within the limit restores it.
///
/// Mutation evidence: removing the result check makes the refused batch apply
/// and the URI is **not** marked, so the `assert_diagnostic_refused` below
/// fails (the request is answered instead of refused); the trace wait before
/// that assertion also fails.
#[test]
fn an_oversized_change_batch_is_refused_and_keeps_the_last_text() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);
    assert_eq!(
        diagnostic_codes(&connection, 10),
        vec![DUPLICATE_NAME],
        "the fixture starts with its one diagnostic"
    );

    // The inserted text is exactly at the limit, so the per-change check passes
    // and only the *result* — the fixture text with the duplicate replaced —
    // can decide. The replacement removes the duplicate, so a batch that
    // applied is visible in the diagnostics.
    let replacement = padded_to(MAX_INPUT_FILE_BYTES as usize, "const y = 2;\n");
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            2,
            vec![change(Some(range((1, 0), (1, 12))), &replacement)],
        ))
        .expect("send the oversized batch");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY oversized didChange: {trace}");
    assert!(
        trace.contains("textDocument/didChange")
            && trace.contains("bytes, past the 67108864-byte per-file input limit")
            && trace.contains("none of the batch was applied")
            && trace.contains("desynchronised"),
        "the trace names the method, the result size, the limit, the consequence and the state: {trace}"
    );
    // The refused batch was not applied, and the URI is marked: a
    // document-scoped request is refused (W5-F7), which is only true while the
    // server still holds the pre-batch text.
    assert_diagnostic_refused(&connection, 11);

    // The whole document, within the limit, is what restores agreement.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            2,
            vec![change(None, "const x = 1;\nconst y = 2;\n")],
        ))
        .expect("send the whole document");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY recovered: {trace}");
    assert!(
        trace.contains("synchronised again") && trace.contains("whole document"),
        "the full replacement is the recovery, and it is reported: {trace}"
    );
    assert_eq!(
        diagnostic_codes(&connection, 12),
        Vec::<i32>::new(),
        "the document now holds the replacement, which has no duplicate"
    );

    // And incremental changes apply again: this one re-introduces the
    // duplicate.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            3,
            vec![change(Some(range((1, 0), (1, 12))), "const x = 2;")],
        ))
        .expect("send the change that re-introduces the duplicate");
    assert_eq!(
        diagnostic_codes(&connection, 13),
        vec![DUPLICATE_NAME],
        "the document is editable again after the whole text arrived"
    );
    shutdown(&connection, handle);
}

/// A closed document is not desynchronised: the divergence is about the
/// overlay, and the close is what ends it.
#[test]
fn closing_a_desynchronised_document_ends_the_divergence() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);

    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            2,
            vec![change(Some(inverted()), "z")],
        ))
        .expect("send the rejected change");
    assert!(next_trace(&connection).contains("desynchronised"));

    connection
        .sender
        .send(notify(
            "textDocument/didClose",
            lsp_types::DidCloseTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&path_to_uri(&fixture_path())),
                },
            },
        ))
        .expect("send didClose");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY closed: {trace}");
    assert!(
        trace.contains("synchronised again") && trace.contains("closed"),
        "the close is reported as the end of the divergence: {trace}"
    );

    // A later change for the same path is now the *unopened* case, not a
    // desynchronised one: the state is a document the server has nothing for,
    // which a didOpen opens.
    connection
        .sender
        .send(did_change(
            &path_to_uri(&fixture_path()),
            9,
            vec![change(None, "const x = 1;\n")],
        ))
        .expect("send didChange");
    let trace = next_trace(&connection);
    println!("NOTIFICATION-POLICY after close: {trace}");
    assert!(
        trace.contains("no open document"),
        "a closed document is not a desynchronised one: {trace}"
    );
    assert_eq!(
        diagnostic_codes(&connection, 10),
        Vec::<i32>::new(),
        "the session answers after the close — and a closed document has no \
         `textDocument/diagnostic` report (the workspace pull is the entry that reports \
         closed project files), which is why the state after a close is measured by the \
         trace and by the next change's rejection, not by a report"
    );
    shutdown(&connection, handle);
}

/// The client is never told a notification was dropped through anything but a
/// message: the trace is a `window/logMessage` notification on the same
/// connection every response travels, so a client that only reads framed
/// JSON-RPC sees it, and a stream that had been corrupted would fail every
/// request after it.
#[test]
fn the_trace_travels_as_a_protocol_message() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection, &fixture_text(), 1);

    connection
        .sender
        .send(notify("textDocument/didOpen", serde_json::Value::Null))
        .expect("send malformed notification");
    let message = recv_until_or_timeout(&connection, |message| {
        matches!(message, Message::Notification(Notification { method, .. })
            if method == "window/logMessage")
    });
    let Message::Notification(notification) = message else {
        unreachable!("the predicate selected a notification");
    };
    assert_eq!(
        notification.method, "window/logMessage",
        "the trace is a standard LSP notification, not a private method"
    );
    assert!(
        notification.params.is_object(),
        "the trace carries standard params: {:?}",
        notification.params
    );

    // Every request after the trace is answered, so the frame the client read
    // is the whole of what the server wrote.
    assert_eq!(
        diagnostic_codes(&connection, 10),
        vec![DUPLICATE_NAME],
        "the session answers after the trace"
    );
    shutdown(&connection, handle);
}
