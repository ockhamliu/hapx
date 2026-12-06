//! The standard `$/setTrace` policy.
//!
//! The server has one session-level trace policy. Before the client speaks, it
//! keeps the historical `window/logMessage` channel; `off` silences trace
//! output; `messages` and `verbose` move it to `$/logTrace`, with `verbose`
//! adding the bounded companion. Protocol error **responses** are not trace and
//! must survive `off`.
//!
//! Every claim is measured on an in-memory `lsp_server::Connection`: one
//! message in, exact frames out, no sleeps except the failure detector for a
//! message that must arrive (or must not). The trace trigger is a malformed
//! document notification: the notification policy drops it with exactly one
//! trace line, so the channel under test is observed without any language work.

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::Duration;

use arkts_lsp::ServerConfig;
use arkts_lsp::base_db::MAX_INPUT_FILE_BYTES;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::protocol::{
    did_change, did_close, did_open, initialize_request, initialized, receive_response, request,
    shutdown_session, uri,
};
use lsp_server::{Connection, ErrorCode, Message};
use serde_json::json;

/// How long one expected message is waited for. A failure detector, not a
/// synchronisation delay.
const MESSAGE_WAIT: Duration = Duration::from_secs(30);

fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/diagnostics/binder-duplicate-const/project")
}

fn start_session() -> (
    tempfile::TempDir,
    Connection,
    JoinHandle<anyhow::Result<()>>,
) {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = ServerConfig::new(
        fixture_project(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let (server, client) = Connection::memory();
    let handle = std::thread::spawn(move || arkts_lsp::server::run_connection(server, config));
    (temp, client, handle)
}

/// Handshake, then consume the fixture's one SDK warning.
///
/// The fixture's SDK root does not exist, so the attached session announces
/// "indexed no SDK package" once after `initialize`. Every test below reads the
/// **next** trace as its own observation, so this must be consumed first.
fn initialize(connection: &Connection) {
    connection
        .sender
        .send(initialize_request(&fixture_project()))
        .expect("send initialize");
    assert!(
        receive_response(connection, 1).response_result.is_ok(),
        "the session starts"
    );
    connection
        .sender
        .send(initialized())
        .expect("send initialized");
    let notice = next_log_message(connection);
    assert!(
        notice.contains("indexed no SDK package"),
        "the fixture's only handshake trace is the SDK context it never read: {notice}"
    );
}

/// Send one `$/setTrace` notification with a raw value.
fn set_trace(connection: &Connection, value: serde_json::Value) {
    connection
        .sender
        .send(lsp_server::Message::Notification(
            lsp_server::Notification::new("$/setTrace".to_owned(), json!({ "value": value })),
        ))
        .expect("send $/setTrace");
}

/// The next frame, bounded by the failure detector.
fn next(connection: &Connection) -> Message {
    connection
        .receiver
        .recv_timeout(MESSAGE_WAIT)
        .unwrap_or_else(|error| panic!("no message arrived within {MESSAGE_WAIT:?}: {error}"))
}

/// Whether `message` is one of the asynchronous background traces a live
/// session may emit at any point. These are not the channel under test, so a
/// wait for a specific notice ignores them instead of treating them as an
/// ordering failure.
fn is_background_trace(message: &Message) -> bool {
    let Message::Notification(notification) = message else {
        return false;
    };
    let text = match notification.method.as_str() {
        "window/logMessage" => {
            serde_json::from_value::<lsp_types::LogMessageParams>(notification.params.clone())
                .ok()
                .map(|params| params.message)
        }
        "$/logTrace" => {
            serde_json::from_value::<lsp_types::LogTraceParams>(notification.params.clone())
                .ok()
                .map(|params| params.message)
        }
        _ => None,
    };
    text.is_some_and(|text| {
        text.starts_with("SDK completion warmup finished")
            || text.starts_with("background preparation published")
            || text.starts_with("the background preparation was discarded")
    })
}

/// The next `window/logMessage`, decoded.
fn next_log_message(connection: &Connection) -> String {
    let deadline = std::time::Instant::now() + MESSAGE_WAIT;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let message = connection
            .receiver
            .recv_timeout(remaining)
            .unwrap_or_else(|error| panic!("no message arrived within {MESSAGE_WAIT:?}: {error}"));
        if is_background_trace(&message) {
            continue;
        }
        match message {
            Message::Notification(notification) if notification.method == "window/logMessage" => {
                let params: lsp_types::LogMessageParams =
                    serde_json::from_value(notification.params).expect("logMessage params");
                return params.message;
            }
            Message::Notification(notification) if notification.method == "$/logTrace" => {
                panic!("expected window/logMessage, got $/logTrace")
            }
            Message::Response(response) => {
                panic!("expected window/logMessage, got response {response:?}")
            }
            other => panic!("expected window/logMessage, got {other:?}"),
        }
    }
}

/// The next `$/logTrace`, decoded.
fn next_log_trace(connection: &Connection) -> lsp_types::LogTraceParams {
    let deadline = std::time::Instant::now() + MESSAGE_WAIT;
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let message = connection
            .receiver
            .recv_timeout(remaining)
            .unwrap_or_else(|error| panic!("no message arrived within {MESSAGE_WAIT:?}: {error}"));
        if is_background_trace(&message) {
            continue;
        }
        match message {
            Message::Notification(notification) if notification.method == "$/logTrace" => {
                return serde_json::from_value(notification.params).expect("logTrace params");
            }
            Message::Notification(notification) if notification.method == "window/logMessage" => {
                let params: lsp_types::LogMessageParams =
                    serde_json::from_value(notification.params).expect("logMessage params");
                panic!(
                    "expected $/logTrace, got window/logMessage `{}`",
                    params.message
                );
            }
            Message::Response(response) => {
                panic!("expected $/logTrace, got response {response:?}")
            }
            other => panic!("expected $/logTrace, got {other:?}"),
        }
    }
}

/// Trigger exactly one trace line: a malformed document notification is
/// dropped with one bounded warning.
fn trigger_trace(connection: &Connection) {
    connection
        .sender
        .send(lsp_server::Message::Notification(
            lsp_server::Notification::new(
                "textDocument/didChange".to_owned(),
                serde_json::Value::Null,
            ),
        ))
        .expect("send the trace trigger");
}

/// A request whose answer proves every earlier message was handled, returning
/// every frame that arrived before the answer.
///
/// The returned frames are what an earlier message emitted (a trace, a
/// notification); a test that expects none asserts the slice is empty. The
/// shared `receive_response` helper drops those frames, so this boundary is
/// written here instead of borrowing it.
fn synchronise(connection: &Connection, id: i32) -> Vec<Message> {
    connection
        .sender
        .send(request(
            id,
            "textDocument/doesNotExist",
            json!({ "textDocument": { "uri": uri("file:///tmp/a.ets") } }),
        ))
        .expect("send the synchronisation request");
    let mut before = Vec::new();
    loop {
        match next(connection) {
            Message::Response(response) if response.id == lsp_server::RequestId::from(id) => {
                assert_eq!(
                    response.response_result.expect_err("unknown method").code,
                    ErrorCode::MethodNotFound as i32,
                    "an unknown method is answered with MethodNotFound"
                );
                return before;
            }
            other if !is_background_trace(&other) => before.push(other),
            _ => {}
        }
    }
}

/// Nothing is queued after the synchronisation point.
fn assert_no_further_messages(connection: &Connection) {
    while let Ok(message) = connection.receiver.try_recv() {
        if is_background_trace(&message) {
            continue;
        }
        panic!("an unexpected message was emitted: {message:?}");
    }
}

fn shutdown(connection: &Connection, handle: JoinHandle<anyhow::Result<()>>) {
    shutdown_session(connection);
    handle
        .join()
        .expect("the server thread")
        .expect("clean exit");
}

/// The default (no `$/setTrace`) keeps the historical channel: a warning on
/// `window/logMessage`, and no `$/logTrace` at all.
#[test]
fn unset_keeps_the_historical_log_message_channel() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);

    trigger_trace(&connection);
    let message = next_log_message(&connection);
    assert!(message.contains("did not parse"), "{message}");

    let emitted = synchronise(&connection, 10);
    assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
    assert_no_further_messages(&connection);
    shutdown(&connection, handle);
}

/// `off` silences trace output but never a protocol error response.
#[test]
fn off_silences_trace_and_keeps_error_responses() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);
    set_trace(&connection, json!("off"));

    trigger_trace(&connection);
    // The answer to a request sent after the trigger is the ordering proof:
    // the trigger was handled, and it emitted nothing.
    let emitted = synchronise(&connection, 10);
    assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
    assert_no_further_messages(&connection);
    shutdown(&connection, handle);
}

/// `messages` moves the line to `$/logTrace` without a `verbose` companion.
#[test]
fn messages_moves_trace_to_log_trace() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);
    set_trace(&connection, json!("messages"));

    trigger_trace(&connection);
    let trace = next_log_trace(&connection);
    assert!(trace.message.contains("did not parse"), "{}", trace.message);
    assert_eq!(trace.verbose, None);

    let emitted = synchronise(&connection, 10);
    assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
    assert_no_further_messages(&connection);
    shutdown(&connection, handle);
}

/// `verbose` adds a bounded companion that names the severity and sequence, and
/// carries no source text or credentials.
#[test]
fn verbose_adds_a_bounded_companion_without_source_text() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);
    set_trace(&connection, json!("verbose"));

    trigger_trace(&connection);
    let trace = next_log_trace(&connection);
    assert!(trace.message.contains("did not parse"), "{}", trace.message);
    let verbose = trace.verbose.expect("verbose companion");
    assert!(verbose.contains("severity=warning"), "{verbose}");
    assert!(verbose.contains("sequence="), "{verbose}");
    assert!(
        !verbose.contains("const x = 2") && !verbose.contains("Index.ets"),
        "the companion adds no source text or path: {verbose}"
    );
    assert!(verbose.len() <= 200, "the companion is bounded: {verbose}");

    let emitted = synchronise(&connection, 10);
    assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
    assert_no_further_messages(&connection);
    shutdown(&connection, handle);
}

/// An unknown value is ignored with one bounded warning, and the current policy
/// stays in force.
#[test]
fn an_invalid_value_is_ignored_and_reported_once() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);

    set_trace(&connection, json!("all"));
    let warning = next_log_message(&connection);
    assert!(warning.contains("ignored $/setTrace"), "{warning}");
    assert!(warning.contains("unchanged"), "{warning}");

    // The policy is still unset, so the historical channel is still the one.
    trigger_trace(&connection);
    let message = next_log_message(&connection);
    assert!(message.contains("did not parse"), "{message}");

    // A later valid value still applies.
    set_trace(&connection, json!("messages"));
    trigger_trace(&connection);
    assert!(
        next_log_trace(&connection)
            .message
            .contains("did not parse")
    );

    let emitted = synchronise(&connection, 10);
    assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
    assert_no_further_messages(&connection);
    shutdown(&connection, handle);
}

/// Repeating a level changes nothing and emits nothing.
#[test]
fn repeated_settings_are_idempotent() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);
    set_trace(&connection, json!("messages"));
    set_trace(&connection, json!("messages"));

    // The two notifications themselves emit nothing: the first frame after
    // them is the one trace the trigger produces.
    trigger_trace(&connection);
    let trace = next_log_trace(&connection);
    assert!(trace.message.contains("did not parse"));
    assert_eq!(trace.verbose, None);

    let emitted = synchronise(&connection, 10);
    assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
    assert_no_further_messages(&connection);
    shutdown(&connection, handle);
}

/// Rapid switches settle on the last value; no earlier channel leaks a line.
#[test]
fn a_rapid_switch_uses_the_latest_level() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);
    set_trace(&connection, json!("off"));
    set_trace(&connection, json!("messages"));
    set_trace(&connection, json!("verbose"));
    set_trace(&connection, json!("off"));
    set_trace(&connection, json!("verbose"));

    trigger_trace(&connection);
    let trace = next_log_trace(&connection);
    assert!(trace.verbose.is_some(), "the latest value is verbose");

    let emitted = synchronise(&connection, 10);
    assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
    assert_no_further_messages(&connection);
    shutdown(&connection, handle);
}

/// A `$/setTrace` sent before `initialize` is consumed by the handshake (the
/// `lsp-server` transport drops pre-initialize notifications), so it does not
/// change the policy. An explicit value after the handshake does.
#[test]
fn a_before_initialize_set_trace_does_not_change_the_session_policy() {
    let (_temp, connection, handle) = start_session();
    set_trace(&connection, json!("verbose"));
    connection
        .sender
        .send(initialize_request(&fixture_project()))
        .expect("send initialize");
    assert!(
        receive_response(&connection, 1).response_result.is_ok(),
        "the session starts after the early notification"
    );
    connection
        .sender
        .send(initialized())
        .expect("send initialized");
    let notice = next_log_message(&connection);
    assert!(notice.contains("indexed no SDK package"), "{notice}");

    trigger_trace(&connection);
    let message = next_log_message(&connection);
    assert!(
        message.contains("did not parse"),
        "the early value did not take effect: {message}"
    );

    set_trace(&connection, json!("messages"));
    trigger_trace(&connection);
    assert!(
        next_log_trace(&connection)
            .message
            .contains("did not parse")
    );

    let emitted = synchronise(&connection, 10);
    assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
    assert_no_further_messages(&connection);
    shutdown(&connection, handle);
}

/// The policy ends with the session: after `shutdown`/`exit` nothing else is
/// emitted, and the server thread exits cleanly.
#[test]
fn the_policy_is_cleaned_up_with_the_session() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);
    set_trace(&connection, json!("verbose"));
    trigger_trace(&connection);
    assert!(next_log_trace(&connection).verbose.is_some());

    shutdown_session(&connection);
    connection
        .sender
        .send(lsp_server::Message::Notification(
            lsp_server::Notification::new("exit".to_owned(), json!(null)),
        ))
        .expect("send exit");
    handle
        .join()
        .expect("the server thread")
        .expect("clean exit");
    assert_no_further_messages(&connection);
}

/// One incremental change event for the desynchronisation test.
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

/// A range on `line`, one character wide.
fn range(line: u32) -> lsp_types::Range {
    lsp_types::Range {
        start: lsp_types::Position { line, character: 0 },
        end: lsp_types::Position { line, character: 1 },
    }
}

fn fixture_uri() -> String {
    path_to_uri(&fixture_project().join("entry/src/main/ets/pages/Index.ets"))
}

/// `off` silences trace but a refused oversized document still reaches the
/// client: the refused notification has no protocol error response, so its
/// `window/logMessage` is necessary user feedback.
#[test]
fn off_keeps_the_oversized_text_notice_and_silences_trace() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);
    set_trace(&connection, json!("off"));

    let oversized = "x".repeat(MAX_INPUT_FILE_BYTES as usize + 1);
    connection
        .sender
        .send(did_open(&fixture_uri(), 1, &oversized))
        .expect("send the oversized didOpen");
    let notice = next_log_message(&connection);
    assert!(
        notice.contains("textDocument/didOpen")
            && notice.contains(&MAX_INPUT_FILE_BYTES.to_string())
            && notice.contains("nothing was opened")
            && notice.contains("desynchronised"),
        "the necessary user error survives off: {notice}"
    );

    // The same level still drops pure trace: a malformed notification emits
    // nothing.
    trigger_trace(&connection);
    let emitted = synchronise(&connection, 10);
    assert!(
        emitted.is_empty(),
        "off must still silence pure trace: {emitted:?}"
    );
    assert_no_further_messages(&connection);
    shutdown(&connection, handle);
}

/// `off` silences trace but a desynchronisation caused by an invalid edit still
/// reports the refusal; no request error response can substitute for feedback
/// on the notification that caused it.
#[test]
fn off_keeps_the_desynchronisation_notice_and_silences_trace() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);
    set_trace(&connection, json!("off"));

    connection
        .sender
        .send(did_open(&fixture_uri(), 1, "const x = 1;\n"))
        .expect("send didOpen");
    connection
        .sender
        .send(did_change(
            &fixture_uri(),
            2,
            vec![change(Some(range(9)), "const y = 2;\n")],
        ))
        .expect("send the out-of-range change");
    let notice = next_log_message(&connection);
    assert!(
        notice.contains("refused textDocument/didChange")
            && notice.contains("invalid UTF-16 position")
            && notice.contains("none of the batch was applied")
            && notice.contains("desynchronised"),
        "the necessary user error survives off: {notice}"
    );

    trigger_trace(&connection);
    let emitted = synchronise(&connection, 10);
    assert!(
        emitted.is_empty(),
        "off must still silence pure trace: {emitted:?}"
    );
    assert_no_further_messages(&connection);
    shutdown(&connection, handle);
}

/// The `$/logTrace.message` may contain a document URI the client already
/// holds: LSP defines `$/logTrace` as the client's trace channel and does not
/// restrict its message text. The deliberate contract is fixed here, and the
/// `verbose` companion adds no path or source detail of its own.
#[test]
fn log_trace_message_may_carry_the_client_uri_by_contract() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);
    set_trace(&connection, json!("messages"));

    let unopened = "file:///workspace/not-opened.ets";
    connection
        .sender
        .send(did_close(unopened))
        .expect("close a document the server does not have open");
    let trace = next_log_trace(&connection);
    assert!(
        trace.message.contains(unopened),
        "the trace identifies the document the client sent: {}",
        trace.message
    );
    assert_eq!(trace.verbose, None);

    set_trace(&connection, json!("verbose"));
    connection
        .sender
        .send(did_close(unopened))
        .expect("close it again");
    let trace = next_log_trace(&connection);
    assert!(
        trace.message.contains(unopened),
        "verbose keeps the same message contract: {}",
        trace.message
    );
    let verbose = trace.verbose.expect("verbose companion");
    assert!(
        !verbose.contains(unopened) && !verbose.contains("const x = 2"),
        "the companion adds no path or source text: {verbose}"
    );

    let emitted = synchronise(&connection, 10);
    assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
    assert_no_further_messages(&connection);
    shutdown(&connection, handle);
}

/// A trace emitted from the request pool's worker obeys the same session
/// policy as the state owner: the handle is shared, not copied at spawn.
#[test]
fn a_worker_trace_obeys_the_latest_session_level() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);
    connection
        .sender
        .send(did_open(&fixture_uri(), 1, "const x = 1;\n"))
        .expect("send didOpen");
    set_trace(&connection, json!("messages"));

    connection
        .sender
        .send(request(
            10,
            "textDocument/rangeFormatting",
            lsp_types::DocumentRangeFormattingParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&fixture_uri()),
                },
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 2,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 0,
                        character: 0,
                    },
                },
                options: lsp_types::FormattingOptions::default(),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            },
        ))
        .expect("send range formatting");

    // The worker's notice and the response share one channel; the notice is
    // framed before the answer.
    let trace = next_log_trace(&connection);
    assert!(
        trace.message.contains("range formatting") && trace.message.contains("inverted"),
        "the worker's trace is on the policy's channel: {}",
        trace.message
    );
    assert_eq!(trace.verbose, None);
    let response = receive_response(&connection, 10);
    assert!(
        response.response_result.is_ok(),
        "a refused format is an empty edit list, not an error response"
    );

    let emitted = synchronise(&connection, 11);
    assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
    assert_no_further_messages(&connection);
    shutdown(&connection, handle);
}

/// A new session starts from "unset": trace policy is session state and does
/// not survive a reconnect.
#[test]
fn a_reconnected_session_starts_with_an_unset_policy() {
    let (_first_temp, first, first_handle) = start_session();
    initialize(&first);
    set_trace(&first, json!("verbose"));
    trigger_trace(&first);
    assert!(next_log_trace(&first).verbose.is_some());
    shutdown(&first, first_handle);

    let (_second_temp, second, second_handle) = start_session();
    initialize(&second);
    trigger_trace(&second);
    let notice = next_log_message(&second);
    assert!(notice.contains("did not parse"), "{notice}");
    let emitted = synchronise(&second, 10);
    assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
    assert_no_further_messages(&second);
    shutdown(&second, second_handle);
}

/// Necessary user errors keep their `window/logMessage` channel at every trace
/// level, including `messages`/`verbose`; ordinary trace still uses the level's
/// channel.
#[test]
fn necessary_notices_keep_window_log_message_at_messages_and_verbose() {
    for level in ["messages", "verbose"] {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);
        set_trace(&connection, json!(level));

        // Oversized didOpen on the fixture URI.
        let oversized = "x".repeat(MAX_INPUT_FILE_BYTES as usize + 1);
        connection
            .sender
            .send(did_open(&fixture_uri(), 1, &oversized))
            .expect("send the oversized didOpen");
        let notice = next_log_message(&connection);
        assert!(
            notice.contains("textDocument/didOpen") && notice.contains("desynchronised"),
            "oversized notice at {level}: {notice}"
        );

        // A valid document on another URI, then an invalid edit desynchronises
        // it. Both are user errors, so both stay on window/logMessage.
        let other = path_to_uri(&fixture_project().join("entry/src/main/ets/pages/Other.ets"));
        connection
            .sender
            .send(did_open(&other, 1, "const x = 1;\n"))
            .expect("send didOpen");
        connection
            .sender
            .send(did_change(
                &other,
                2,
                vec![change(Some(range(9)), "const y = 2;\n")],
            ))
            .expect("send the out-of-range change");
        let notice = next_log_message(&connection);
        assert!(
            notice.contains("refused textDocument/didChange") && notice.contains("desynchronised"),
            "desync notice at {level}: {notice}"
        );

        // Ordinary trace still follows the selected level.
        trigger_trace(&connection);
        let trace = next_log_trace(&connection);
        assert!(trace.message.contains("did not parse"), "{}", trace.message);

        let emitted = synchronise(&connection, 10);
        assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
        assert_no_further_messages(&connection);
        shutdown(&connection, handle);
    }
}

/// `NotOpen` and `VersionTooOld` drop an edit the client believed it sent; both
/// are necessary user errors on every level, not trace.
#[test]
fn not_open_and_version_too_old_keep_their_notices_at_every_level() {
    for level in ["off", "messages", "verbose"] {
        let (_temp, connection, handle) = start_session();
        initialize(&connection);
        set_trace(&connection, json!(level));

        let unopened = "file:///workspace/not-opened.ets";
        connection
            .sender
            .send(did_change(
                unopened,
                1,
                vec![change(None, "const x = 1;\n")],
            ))
            .expect("send the change for an unopened document");
        let notice = next_log_message(&connection);
        assert!(
            notice.contains("no open document") && notice.contains("didOpen"),
            "NotOpen notice at {level}: {notice}"
        );

        let uri = fixture_uri();
        connection
            .sender
            .send(did_open(&uri, 2, "const x = 1;\n"))
            .expect("send didOpen at version 2");
        connection
            .sender
            .send(did_change(&uri, 1, vec![change(None, "const x = 2;\n")]))
            .expect("send an old version");
        let notice = next_log_message(&connection);
        assert!(
            notice.contains("already at version 2") && notice.contains("nothing is changed"),
            "VersionTooOld notice at {level}: {notice}"
        );

        shutdown(&connection, handle);
    }
}

/// A `didSave` refused because the document is desynchronised is a necessary
/// user error, not trace.
#[test]
fn off_keeps_the_did_save_desynchronisation_notice() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);
    set_trace(&connection, json!("off"));

    let uri_string = fixture_uri();
    connection
        .sender
        .send(did_open(&uri_string, 1, "const x = 1;\n"))
        .expect("send didOpen");
    connection
        .sender
        .send(did_change(
            &uri_string,
            2,
            vec![change(Some(range(9)), "const y = 2;\n")],
        ))
        .expect("send the out-of-range change");
    assert!(next_log_message(&connection).contains("desynchronised"));

    connection
        .sender
        .send(lsp_server::Message::Notification(
            lsp_server::Notification::new(
                "textDocument/didSave".to_owned(),
                lsp_types::DidSaveTextDocumentParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&uri_string),
                    },
                    text: None,
                },
            ),
        ))
        .expect("send didSave");
    let notice = next_log_message(&connection);
    assert!(
        notice.contains("refused textDocument/didSave") && notice.contains("desynchronised"),
        "the didSave desync notice survives off: {notice}"
    );

    let emitted = synchronise(&connection, 10);
    assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
    shutdown(&connection, handle);
}

/// A `didChange` whose result is past the input limit is refused as a
/// necessary user error, not trace.
#[test]
fn off_keeps_the_oversized_change_notice() {
    let (_temp, connection, handle) = start_session();
    initialize(&connection);
    set_trace(&connection, json!("off"));

    let uri = fixture_uri();
    connection
        .sender
        .send(did_open(&uri, 1, "const x = 1;\n"))
        .expect("send didOpen");
    let oversized = "x".repeat(MAX_INPUT_FILE_BYTES as usize + 1);
    connection
        .sender
        .send(did_change(&uri, 2, vec![change(None, &oversized)]))
        .expect("send the oversized change");
    let notice = next_log_message(&connection);
    assert!(
        notice.contains("textDocument/didChange")
            && notice.contains("none of the batch was applied"),
        "the oversized didChange notice survives off: {notice}"
    );

    let emitted = synchronise(&connection, 10);
    assert!(emitted.is_empty(), "unexpected frames: {emitted:?}");
    shutdown(&connection, handle);
}

/// A root configured on the server (not sent by the client in `initialize`)
/// must not reach the client trace as an absolute path.
#[test]
fn a_server_configured_root_is_omitted_from_the_discovery_trace() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("configured-project");
    std::fs::create_dir_all(&root).expect("create the configured root");
    let config = ServerConfig::new(
        root.clone(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let (server, client) = Connection::memory();
    let handle = std::thread::spawn(move || arkts_lsp::server::run_connection(server, config));

    // No workspace folders/root: the client never sent this root.
    let params = lsp_types::InitializeParams {
        capabilities: lsp_types::ClientCapabilities::default(),
        workspace_folders: None,
        ..lsp_types::InitializeParams::default()
    };
    client
        .sender
        .send(request(1, "initialize", params))
        .expect("send initialize");
    assert!(
        receive_response(&client, 1).response_result.is_ok(),
        "the detached session starts"
    );
    client.sender.send(initialized()).expect("send initialized");
    let notice = next_log_message(&client);
    assert!(
        notice.contains("<session root (path omitted)>"),
        "the trace names the root category: {notice}"
    );
    assert!(
        !notice.contains(&root.display().to_string()),
        "the client-unheld absolute root is omitted: {notice}"
    );

    shutdown(&client, handle);
}
