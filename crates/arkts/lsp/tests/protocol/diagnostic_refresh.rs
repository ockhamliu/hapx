//! One coalesced `workspace/diagnostic/refresh` per input commit.
//!
//! Workspace diagnostics are pulled. Until an input commit — a
//! document edit, a watched-file batch, a reload — moved the published snapshot
//! and told nobody, so a client re-pulled on its own cadence and kept showing a
//! report it had already been told to distrust. The standard answer is the
//! server-to-client request `workspace/diagnostic/refresh`, and this file pins
//! what "ask" means for a server whose commits arrive in storms:
//!
//! * **One revision-moving commit, one request** — `textDocument/didOpen`, an
//!   applied `didChange`, a `didSave`, one `workspace/didChangeWatchedFiles`
//!   batch (one atomic transaction, so one commit however many files it names),
//!   `arkts/reloadProject` and `didClose` each earn one, with the null params
//!   LSP 3.17 defines. A publication that moved **no** revision asks for
//!   nothing: the terminal publication of a reload whose build found nothing
//!   further, and — after — the rediscovery itself when
//!   it re-discovers equal project/SDK models. An unchanged reload therefore
//!   commits twice and asks zero times: the client already holds the snapshot
//!   it would be asked to re-pull.
//! * **A storm coalesces.** While one request is unanswered, every later commit
//!   sets a single mark, and the answer releases exactly one follow-up — never
//!   one request per edit, and never a second request for a snapshot already
//!   asked about.
//! * **The capability gates the whole route.** A client that did not declare
//!   `workspace.diagnostic.refreshSupport` is never sent the request: an
//!   unsolicited server→client request is a `MethodNotFound` the client never
//!   asked for.
//! * **Failure is recorded, never service-damaging.** An error answer is folded
//!   into one bounded `window/logMessage` naming the method and the client's own
//!   message, the slot is freed like any answer, and the next commit is still
//!   asked. A `$/cancelRequest` naming the pending request is the client
//!   abstaining on purpose: it settles the slot and owes no failure record.
//! * **The refresh follows the snapshot, never precedes it.** Every counted
//!   request arrives in the same round as the commit that earned it, and a commit
//!   the server *refused* (a payload that does not parse, a change for a document
//!   nobody has open, a save with no overlay) asks for nothing.
//! * **Shutdown asks for nothing.** The events a client reported before asking
//!   to stop are still applied, but a session that is ending starts no refresh
//!   request, and the one in flight is dropped rather than left unanswered behind
//!   the exit.
//!
//! The timeout arm of the same state machine cannot live here: the response
//! budget is a production 30 seconds and a hermetic test may not sleep through
//! it. `server::refresh`'s unit tests pin the state machine over a hand-advanced
//! clock, and `server::dispatch`'s own session tests drive the loop with a
//! test-armed millisecond budget (`test/setRefreshBudget`) — the wiring this
//! file cannot reach, because an integration test links the library without
//! `cfg(test)`.
//!
//! Timing is structural, never wall-clock: the sessions here inject a debounce
//! far longer than any test, so a watched-file batch is released only by the
//! barrier the recording client's own synchronisation request is. The one wait in
//! the file is a failure detector for a message that never arrives.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use arkts_lsp::base_db::{FsLoaderIo, LoaderIo};
use arkts_lsp::server::WatchPolicy;
use arkts_lsp::text::path_to_uri;
use arkts_lsp::{Level, ServerConfig};
use arkts_lsp_test_support::protocol::SHUTDOWN_ID;
use arkts_lsp_test_support::protocol::definition_request;
use arkts_lsp_test_support::protocol::did_change;
use arkts_lsp_test_support::protocol::did_close;
use arkts_lsp_test_support::protocol::did_open;
use arkts_lsp_test_support::protocol::initialize_request_with_capabilities;
use arkts_lsp_test_support::protocol::initialized;
use arkts_lsp_test_support::protocol::notify;
use arkts_lsp_test_support::protocol::receive_result;
use arkts_lsp_test_support::protocol::request;
use arkts_lsp_test_support::protocol::shutdown_request;
use arkts_lsp_test_support::protocol::uri;
use lsp_server::{Connection, ErrorCode, Message, Request, RequestId, Response};

/// The method under test.
const REFRESH_METHOD: &str = "workspace/diagnostic/refresh";

/// How long the recording client waits for a message that should arrive. A
/// failure detector, not a scheduling device: every assertion below is decided
/// by message order, so a message that comes at all comes immediately.
const MESSAGE_WAIT: Duration = Duration::from_secs(30);

/// A debounce no test can outwait, so a watched-file batch is released only by
/// a barrier. Production's own debounce is the batcher's unit tests' subject.
const NEVER_DEBOUNCE: u64 = 60_000;

/// The fixture project the sessions here serve: one source document with a
/// duplicate-`const` diagnostic, so an edit moves a report the client could
/// re-pull.
fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/diagnostics/binder-duplicate-const/project")
}

fn document_path() -> PathBuf {
    fixture_project().join("entry/src/main/ets/pages/Index.ets")
}

fn document_uri() -> String {
    path_to_uri(&document_path())
}

fn fixture_text() -> String {
    std::fs::read_to_string(document_path()).expect("the fixture document")
}

/// A page under the project's source root, named by a watched-file batch.
fn page(name: &str) -> PathBuf {
    fixture_project()
        .join("entry/src/main/ets/pages")
        .join(name)
}

/// A whole-document change: the server always has the overlay it compares
/// against, so the edit applies instead of being refused as divergent.
fn whole_document(text: &str) -> lsp_types::TextDocumentContentChangeEvent {
    lsp_types::TextDocumentContentChangeEvent {
        range: None,
        range_length: None,
        text: text.to_string(),
    }
}

/// `workspace.diagnostic.refreshSupport`, the only capability this route reads.
fn refresh_capabilities() -> lsp_types::ClientCapabilities {
    lsp_types::ClientCapabilities {
        workspace: Some(lsp_types::WorkspaceClientCapabilities {
            diagnostic: Some(lsp_types::DiagnosticWorkspaceClientCapabilities {
                refresh_support: Some(true),
            }),
            ..lsp_types::WorkspaceClientCapabilities::default()
        }),
        ..lsp_types::ClientCapabilities::default()
    }
}

/// The same shape with the declaration **absent** — what a client that never
/// heard of the request sends.
fn silent_capabilities() -> lsp_types::ClientCapabilities {
    lsp_types::ClientCapabilities::default()
}

/// A session over the fixture project, brought to the post-handshake state a
/// client can commit against, and checked for the first claim: the handshake and
/// the startup preload's first publication are not input commits, so they earn no
/// request. A client that is about to pull for the first time does not need to
/// be told to refresh.
fn start_session(capabilities: lsp_types::ClientCapabilities) -> (tempfile::TempDir, Client) {
    start_session_with(capabilities, None)
}

/// [`start_session`], with the session's runtime-observability mode when a test
/// wants the refresh-reason observation reported (–, ).
///
/// `None` is the default session, which builds no sampler and therefore reports
/// nothing; `Some((level, interval))` is the explicit opt-in the observation
/// rides.
fn start_session_with(
    capabilities: lsp_types::ClientCapabilities,
    memory_stats: Option<(Level, Duration)>,
) -> (tempfile::TempDir, Client) {
    start_session_over(&fixture_project(), capabilities, memory_stats)
}

/// [`start_session_with`] over an explicit project root.
///
/// A test that must make the **project on disk** change — rather than the
/// overlay — copies the fixture into a temporary directory first and starts its
/// session over the copy, so no test writes into the checked-in fixture tree.
fn start_session_over(
    project: &Path,
    capabilities: lsp_types::ClientCapabilities,
    memory_stats: Option<(Level, Duration)>,
) -> (tempfile::TempDir, Client) {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = ServerConfig::new(
        project.to_path_buf(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let config = match memory_stats {
        Some((level, interval)) => {
            config.with_memory_stats(arkts_lsp::MemoryStats::new(level, interval))
        }
        None => config,
    };
    let (server, client) = Connection::memory();
    let io: Arc<dyn LoaderIo> = Arc::new(FsLoaderIo);
    let policy = WatchPolicy {
        debounce_ms: NEVER_DEBOUNCE,
        ..WatchPolicy::default()
    };
    std::thread::spawn(move || {
        arkts_lsp::server::run_connection_with_io_and_policy(server, config, io, policy)
    });
    let mut client = Client::new(client);
    client
        .send(initialize_request_with_capabilities(project, capabilities))
        .send(initialized());
    assert!(
        client.refreshes(vec![]).is_empty(),
        "the handshake and the startup preload's publication ask for no refresh"
    );
    (temp, client)
}

/// Copy the fixture project's tree into `into`, recursively.
fn copy_fixture_project(into: &Path) {
    fn copy(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).expect("create a directory");
        for entry in std::fs::read_dir(from).expect("read a fixture directory") {
            let entry = entry.expect("read a fixture entry");
            let target = to.join(entry.file_name());
            if entry.file_type().expect("the entry's type").is_dir() {
                copy(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), &target).expect("copy a fixture file");
            }
        }
    }
    copy(&fixture_project(), into);
}

/// A file event for `path`.
fn file_event(path: &Path) -> lsp_types::FileEvent {
    lsp_types::FileEvent {
        uri: uri(&path_to_uri(path)),
        typ: lsp_types::FileChangeType::CHANGED,
    }
}

/// One `workspace/didChangeWatchedFiles` batch naming `paths`.
fn watched_batch(paths: &[PathBuf]) -> Message {
    notify(
        "workspace/didChangeWatchedFiles",
        lsp_types::DidChangeWatchedFilesParams {
            changes: paths.iter().map(|path| file_event(path)).collect(),
        },
    )
}

/// The response a client sends to a refresh request that finished the job.
fn ok_response(request: &Request) -> Message {
    Message::Response(Response::new_ok(
        request.id.clone(),
        serde_json::Value::Null,
    ))
}

/// The response a client sends when it refuses the request.
fn error_response(request: &Request, message: &str) -> Message {
    Message::Response(Response::new_err(
        request.id.clone(),
        ErrorCode::InternalError as i32,
        message.to_string(),
    ))
}

/// `$/cancelRequest` naming a server request. The refresh requests carry reserved
/// **string** ids (`arkts-diagnostic-refresh-<n>`), so the id is sent in the
/// string form the server issued it in.
///
/// The id is converted through the two types' shared JSON representation rather
/// than `RequestId::to_string()`: the latter renders a string id with `Debug`,
/// so it embeds quotes and would name a request the server never issued, making
/// the cancellation `Ignored` instead of a deliberate abstention.
fn cancel_refresh(request: &Request) -> Message {
    let id: lsp_types::NumberOrString =
        serde_json::from_value(serde_json::to_value(&request.id).expect("a request id serialises"))
            .expect("the request id is a JSON-RPC id");
    notify("$/cancelRequest", lsp_types::CancelParams { id })
}

/// The refresh requests among frames, in arrival order.
fn refreshes_in(frames: &[Message]) -> Vec<Request> {
    frames
        .iter()
        .filter_map(|message| match message {
            Message::Request(request) if request.method == REFRESH_METHOD => Some(request.clone()),
            _ => None,
        })
        .collect()
}

/// The `window/logMessage` texts among frames.
fn trace_texts(frames: &[Message]) -> Vec<String> {
    frames
        .iter()
        .filter_map(|message| match message {
            Message::Notification(notification) if notification.method == "window/logMessage" => {
                Some(
                    serde_json::from_value::<lsp_types::LogMessageParams>(
                        notification.params.clone(),
                    )
                    .expect("logMessage params")
                    .message,
                )
            }
            _ => None,
        })
        .collect()
}

/// The refresh-reason observation line a frame carries, if it carries one
fn observation_line(message: &Message) -> Option<String> {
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
        .contains("workspace/diagnostic/refresh observation")
        .then_some(params.message)
}

/// The observation lines among frames.
fn observations_in(frames: &[Message]) -> Vec<String> {
    frames.iter().filter_map(observation_line).collect()
}

// ------------------------------------------------------------- recording client

/// The client these tests drive the session with.
///
/// Every observation is one **round**: the messages a test wants committed, then
/// one query whose response is the synchronisation point, and the frames that
/// arrived before that response. The ordering is what makes the counts exact
/// rather than eventual: the state owner handles messages in arrival order, and
/// a refresh request is sent while the commit that earned it is handled — so a
/// round that earned a request cannot deliver it later than its own response, and
/// a round that earned none leaves nothing to wait for.
///
/// Ids start at 100 so a round's synchronisation response can never be confused
/// with the handshake's (`initialize` is id 1, `shutdown` id 2).
struct Client {
    connection: Connection,
    next_id: i32,
}

impl Client {
    fn new(connection: Connection) -> Client {
        Client {
            connection,
            next_id: 100,
        }
    }

    /// Send one message, chaining so a test reads as a sequence of sends.
    fn send(&mut self, message: Message) -> &mut Client {
        self.connection
            .sender
            .send(message)
            .expect("send a message to the session");
        self
    }

    /// A fresh id for a request the test names itself (the reload).
    fn take_id(&mut self) -> i32 {
        self.next_id += 1;
        self.next_id
    }

    /// One round: commit `messages`, synchronise on a query response, and return
    /// every frame the server sent before that response.
    fn round(&mut self, messages: Vec<Message>) -> Vec<Message> {
        for message in messages {
            self.send(message);
        }
        let id = self.take_id();
        self.send(definition_request(
            id,
            &document_uri(),
            lsp_types::Position {
                line: 0,
                character: 0,
            },
        ));
        self.read_until(id)
    }

    /// Read frames until the response to `id` arrives, and return everything
    /// before it. The failure detector is [`MESSAGE_WAIT`].
    fn read_until(&mut self, id: i32) -> Vec<Message> {
        let deadline = Instant::now() + MESSAGE_WAIT;
        let mut frames = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = self
                .connection
                .receiver
                .recv_timeout(remaining)
                .unwrap_or_else(|error| {
                    panic!("no response to request {id} within {MESSAGE_WAIT:?}: {error}")
                });
            match message {
                Message::Response(response) if response.id == RequestId::from(id) => {
                    if let Err(error) = &response.response_result {
                        assert_ne!(
                            error.code,
                            ErrorCode::MethodNotFound as i32,
                            "the session serves its own requests: {}",
                            error.message
                        );
                    }
                    return frames;
                }
                other => frames.push(other),
            }
        }
    }

    /// The refresh requests one round delivered.
    fn refreshes(&mut self, messages: Vec<Message>) -> Vec<Request> {
        refreshes_in(&self.round(messages))
    }

    /// The one refresh request a commit earns — with the count pinned, because
    /// "exactly one" is the issue: a silent commit and a chatty one are the same
    /// defect seen from opposite sides.
    fn one_refresh(&mut self, messages: Vec<Message>) -> Request {
        let found = self.refreshes(messages);
        assert_eq!(
            found.len(),
            1,
            "expected exactly one refresh request, got {} (ids: {:?})",
            found.len(),
            found
                .iter()
                .map(|request| request.id.to_string())
                .collect::<Vec<_>>()
        );
        found.into_iter().next().expect("the count is one")
    }

    /// Answer refreshes until a round delivers none, and return everything seen.
    /// A session that kept sending trips the bound rather than a quiet assertion,
    /// so the coalescing invariant is measured and not assumed.
    fn settle_refreshes(&mut self) -> Vec<Request> {
        let mut seen = Vec::new();
        for _ in 0..6 {
            let found = self.refreshes(vec![]);
            if found.is_empty() {
                return seen;
            }
            for request in &found {
                assert_eq!(request.method, REFRESH_METHOD);
                self.send(ok_response(request));
            }
            seen.extend(found);
        }
        panic!("the session did not stop sending refresh requests");
    }

    /// Send `shutdown` and return every frame that arrived before its response.
    /// Used instead of [`round`] because a request sent after `shutdown` is not
    /// something the session is obliged to answer.
    fn drain_until_shutdown(&mut self) -> Vec<Message> {
        self.send(shutdown_request());
        self.read_until(SHUTDOWN_ID)
    }

    /// Whether the session has sent anything not yet read.
    fn is_quiet(&mut self) -> bool {
        self.connection.receiver.try_recv().is_err()
    }

    /// One `workspace/diagnostic` pull with nothing cached, answered before the
    /// next pull is sent. A legal pull is exactly what an idle client sends.
    fn pull_workspace(&mut self) {
        let id = self.take_id();
        self.send(request(
            id,
            "workspace/diagnostic",
            lsp_types::WorkspaceDiagnosticParams {
                identifier: None,
                previous_result_ids: Vec::new(),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ));
        let _ = self.read_until(id);
    }

    /// Read frames until an observation line satisfying `wanted` arrives,
    /// answering every refresh request met on the way: a session with an
    /// unanswered request coalesces later commits behind it, and this is not a
    /// test about the slot. Returns the frames seen before the line and the line
    /// itself.
    fn read_until_observation(
        &mut self,
        mut wanted: impl FnMut(&str) -> bool,
    ) -> (Vec<Message>, String) {
        let deadline = Instant::now() + MESSAGE_WAIT;
        let mut frames = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let message = self
                .connection
                .receiver
                .recv_timeout(remaining)
                .unwrap_or_else(|error| {
                    panic!("no refresh observation within {MESSAGE_WAIT:?}: {error}")
                });
            if let Message::Request(request) = &message
                && request.method == REFRESH_METHOD
            {
                self.send(ok_response(request));
            }
            if let Some(line) = observation_line(&message) {
                frames.push(message);
                if wanted(&line) {
                    return (frames, line);
                }
                continue;
            }
            frames.push(message);
        }
    }
}

// --------------------------------------------------------------------- claims

/// Every commit kind, one request each, in one session — so the ids are read as
/// a series: each request carries its own id, which is what lets a late or
/// duplicate answer be ignored instead of settling a newer request.
#[test]
fn every_input_commit_earns_exactly_one_refresh_request() {
    let (_temp, client) = start_session(refresh_capabilities());
    let mut client = client;
    let document = document_uri();
    let text = fixture_text();

    let opened = client.one_refresh(vec![did_open(&document, 1, &text)]);
    assert_eq!(opened.method, REFRESH_METHOD);
    assert_eq!(
        opened.params,
        serde_json::Value::Null,
        "LSP 3.17 gives this request no params"
    );
    client.send(ok_response(&opened));

    // An applied edit: the report the client holds is the one this asks about.
    let edited = client.one_refresh(vec![did_change(
        &document,
        2,
        vec![whole_document(&format!("{text}\nconst third = 3;\n"))],
    )]);
    assert_ne!(edited.id, opened.id, "each request carries its own id");
    client.send(ok_response(&edited));

    let saved = client.one_refresh(vec![notify(
        "textDocument/didSave",
        lsp_types::DidSaveTextDocumentParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri(&document),
            },
            text: None,
        },
    )]);
    assert_ne!(saved.id, edited.id);
    client.send(ok_response(&saved));

    // One batch naming three files is one atomic transaction, so it is one
    // commit — the storm case a per-event sender would turn into three requests.
    let batch = client.one_refresh(vec![watched_batch(&[
        document_path(),
        page("Later.ets"),
        page("Helper.ets"),
    ])]);
    assert_eq!(batch.method, REFRESH_METHOD);
    client.send(ok_response(&batch));

    // A reload of an unchanged project publishes nothing: the re-discovered
    // project and SDK are equal models, so the rediscovery moves no revision and
    // asks for nothing, and the terminal publication of the same
    // inputs asks for nothing either. The reload's own response is
    // the synchronisation point — read directly, because a reload answered
    // inside its handler would be swallowed by a query round that races past it.
    let reload_id = client.take_id();
    client.send(request(
        reload_id,
        "arkts/reloadProject",
        serde_json::Value::Null,
    ));
    let reload_frames = client.read_until(reload_id);
    assert!(
        refreshes_in(&reload_frames).is_empty(),
        "an unchanged reload's rediscovery moves no revision and asks for nothing"
    );
    assert!(
        client.settle_refreshes().is_empty(),
        "the unchanged reload's terminal publication owes no follow-up"
    );

    let closed = client.one_refresh(vec![did_close(&document)]);
    client.send(ok_response(&closed));
    assert!(
        client.refreshes(vec![]).is_empty(),
        "the session goes quiet once every commit has been answered"
    );
}

/// The coalescing window itself: a storm behind one unanswered request is one
/// follow-up, and that follow-up is one request — not one per edit.
#[test]
fn a_storm_behind_one_unanswered_request_coalesces_into_one_follow_up() {
    let (_temp, client) = start_session(refresh_capabilities());
    let mut client = client;
    let document = document_uri();
    let text = fixture_text();

    let first = client.one_refresh(vec![did_open(&document, 1, &text)]);

    // Nine commits of three different kinds while `first` is unanswered: none of
    // them may put a request on the wire.
    let mut storm = vec![
        did_change(
            &document,
            2,
            vec![whole_document(&format!("{text}\nconst a = 1;\n"))],
        ),
        did_change(
            &document,
            3,
            vec![whole_document(&format!("{text}\nconst b = 2;\n"))],
        ),
        watched_batch(&[page("One.ets"), page("Two.ets")]),
    ];
    storm.extend((4..10).map(|version| {
        did_change(
            &document,
            version,
            vec![whole_document(&format!("{text}\nconst v = {version};\n"))],
        )
    }));
    assert!(
        client.refreshes(storm).is_empty(),
        "nine commits behind one unanswered request send nothing"
    );

    // Answering the request in flight releases exactly one follow-up.
    let follow_ups = client.refreshes(vec![ok_response(&first)]);
    assert_eq!(
        follow_ups.len(),
        1,
        "the storm is owed one coalesced refresh, not one per commit"
    );
    let follow_up = follow_ups.into_iter().next().expect("one follow-up");
    assert_ne!(follow_up.id, first.id);

    // …and answering *that* one owes nothing: the mark was one, not nine.
    assert!(
        client.refreshes(vec![ok_response(&follow_up)]).is_empty(),
        "one storm, one follow-up, then nothing"
    );
    assert!(
        client.refreshes(vec![]).is_empty(),
        "and the session stays quiet"
    );
}

/// A commit that did not happen asks for nothing.
///
/// The other half of "only after the new snapshot is visible": a refused or
/// dropped input publishes nothing, so a refresh on top of it would tell the
/// client to re-pull a report that cannot have changed.
#[test]
fn a_refused_or_unparsable_input_asks_for_nothing() {
    let (_temp, client) = start_session(refresh_capabilities());
    let mut client = client;

    // A change for a document nobody has open: named, refused, unapplied.
    assert!(
        client
            .refreshes(vec![did_change(
                "file:///nowhere/NotOpen.ets",
                1,
                vec![whole_document("const x = 1;\n")]
            )])
            .is_empty(),
        "a change the server cannot apply is not a commit"
    );
    // A notification whose payload does not parse is dropped on purpose.
    assert!(
        client
            .refreshes(vec![notify(
                "textDocument/didChange",
                serde_json::json!({ "not": "params" })
            )])
            .is_empty(),
        "a payload that does not parse is dropped, and a drop asks for nothing"
    );
    // A save for a document the server has nothing open for is a no-op.
    assert!(
        client
            .refreshes(vec![notify(
                "textDocument/didSave",
                lsp_types::DidSaveTextDocumentParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri()),
                    },
                    text: None,
                }
            )])
            .is_empty(),
        "a save with no overlay to republish commits nothing"
    );
    // A watched-file batch the server refuses to read at all (no file event named)
    // publishes nothing either: an empty batch is not an observation.
    assert!(
        client.refreshes(vec![watched_batch(&[])]).is_empty(),
        "an empty batch is no commit"
    );
}

/// The capability gate: a client that declared nothing hears nothing at all.
#[test]
fn a_client_that_declared_no_refresh_support_is_never_asked() {
    let (_temp, client) = start_session(silent_capabilities());
    let mut client = client;
    let document = document_uri();
    let text = fixture_text();

    for commit in [
        did_open(&document, 1, &text),
        did_change(
            &document,
            2,
            vec![whole_document(&format!("{text}\nconst a = 1;\n"))],
        ),
        watched_batch(&[page("One.ets")]),
        did_close(&document),
    ] {
        assert!(
            client.refreshes(vec![commit]).is_empty(),
            "an undeclared capability is never asked to refresh"
        );
    }
    let reload_id = client.take_id();
    client.send(request(
        reload_id,
        "arkts/reloadProject",
        serde_json::Value::Null,
    ));
    // The reload's own response is the synchronisation point; read it directly so
    // a reload answered inside its handler is not swallowed by a query round.
    client.read_until(reload_id);
    assert!(
        client.settle_refreshes().is_empty(),
        "the whole session, reload build included, is silent for this client"
    );
}

/// An error answer is recorded, and costs the session neither the route nor its
/// next answer.
#[test]
fn an_error_answer_is_recorded_and_later_commits_are_still_asked() {
    let (_temp, client) = start_session(refresh_capabilities());
    let mut client = client;
    let document = document_uri();
    let text = fixture_text();

    client.send(did_open(&document, 1, &text));
    let pending = client.one_refresh(vec![]);
    let error_frames = client.round(vec![error_response(&pending, "the client is busy")]);
    let records = trace_texts(&error_frames);
    assert!(
        records
            .iter()
            .any(|record| record.contains(REFRESH_METHOD) && record.contains("the client is busy")),
        "the failure is recorded with the method and the client's own message: {records:?}"
    );

    // The slot is free, so the next commit is asked again — the recorded failure
    // is a log line, not a closed route.
    let next = client.one_refresh(vec![did_change(
        &document,
        2,
        vec![whole_document(&format!("{text}\nconst a = 1;\n"))],
    )]);
    assert_ne!(next.id, pending.id, "a retry is a fresh request");
    client.send(ok_response(&next));
    client.settle_refreshes();

    // …and the session still serves queries.
    let alive = client.take_id();
    client.send(definition_request(
        alive,
        &document,
        lsp_types::Position {
            line: 0,
            character: 0,
        },
    ));
    client.read_until(alive);
    assert!(
        client.refreshes(vec![]).is_empty(),
        "a recorded failure leaves no request behind"
    );
}

/// A cancellation is the client abstaining: the slot frees, and nothing failed.
#[test]
fn a_cancellation_settles_the_slot_and_owes_no_failure_record() {
    let (_temp, client) = start_session(refresh_capabilities());
    let mut client = client;
    let document = document_uri();
    let text = fixture_text();

    let pending = client.one_refresh(vec![did_open(&document, 1, &text)]);
    // One commit coalesces behind it, so the cancellation is also what releases
    // the follow-up that commit is owed.
    assert!(
        client
            .refreshes(vec![did_change(
                &document,
                2,
                vec![whole_document(&format!("{text}\nconst a = 1;\n"))]
            )])
            .is_empty(),
        "the commit behind an unanswered request still sends nothing"
    );

    let frames = client.round(vec![cancel_refresh(&pending)]);
    let released = refreshes_in(&frames);
    assert_eq!(
        released.len(),
        1,
        "the cancelled slot frees, and the coalesced commit is owed its one follow-up"
    );
    assert_ne!(released[0].id, pending.id);
    let records = trace_texts(&frames);
    assert!(
        !records
            .iter()
            .any(|record| record.contains(REFRESH_METHOD) && record.contains("error")),
        "a deliberate cancellation records no failure: {records:?}"
    );

    // A second cancel for the same id — the client abstaining twice — settles
    // nothing: the slot it named is already free, and the follow-up in flight is
    // a different request.
    let again = refreshes_in(&client.round(vec![cancel_refresh(&pending)]));
    assert!(
        again.is_empty(),
        "a repeat cancel of a settled id is not ours"
    );
    client.settle_refreshes();
    assert!(
        client.refreshes(vec![]).is_empty(),
        "then the session is quiet with nothing pending"
    );
}

/// Shutdown applies what the client reported, but asks for nothing.
///
/// Without the drain, the shutdown flush would put a refresh request on the wire
/// **before** the `shutdown` response: a request the client is not obliged to
/// answer while it ends the session.
#[test]
fn shutdown_applies_the_events_a_client_reported_but_asks_for_nothing() {
    let (_temp, mut client) = start_session(refresh_capabilities());
    let document = document_uri();
    let text = fixture_text();

    // A real commit first, so the session has an open document and the drain has
    // something to be about.
    let answered = client.one_refresh(vec![did_open(&document, 1, &text)]);
    client.send(ok_response(&answered));

    // Events the client reported before asking to stop: queued behind a debounce
    // no test outwaits, so the only flush left is the shutdown's own.
    client.send(watched_batch(&[page("Dropped.ets"), page("Kept.ets")]));
    let frames = client.drain_until_shutdown();
    assert!(
        refreshes_in(&frames).is_empty(),
        "the shutdown flush commits the batch, but a session that is ending sends no refresh"
    );
    client.send(notify("exit", serde_json::Value::Null));
    assert!(
        client.is_quiet(),
        "and nothing is left on the wire after `exit`"
    );
}

/// A refresh request in flight when the client asks to stop is dropped, not left
/// unanswered — and its owed follow-up is dropped with it.
#[test]
fn a_refresh_request_in_flight_at_shutdown_is_not_left_pending() {
    let (_temp, mut client) = start_session(refresh_capabilities());
    let document = document_uri();
    let text = fixture_text();

    let pending = client.one_refresh(vec![
        did_open(&document, 1, &text),
        did_change(
            &document,
            2,
            vec![whole_document(&format!("{text}\nconst a = 1;\n"))],
        ),
    ]);
    // `pending` is unanswered and a commit is coalesced behind it — the exact
    // state the drain has to clean up. The client reads the request, then asks
    // the session to stop.
    let frames = client.drain_until_shutdown();
    assert!(
        refreshes_in(&frames).is_empty(),
        "the in-flight request {pending:?} is dropped rather than followed up after `shutdown`"
    );
    client.send(notify("exit", serde_json::Value::Null));
    assert!(
        client.is_quiet(),
        "and the session retains no request of its own"
    );
}

// ------------------------------------------------- the refresh-reason account

/// A session that did not opt into runtime observation reports nothing about
/// why it refreshed, however much it commits.
#[test]
fn the_refresh_observation_is_logged_only_under_the_observability_opt_in() {
    let (_temp, mut client) = start_session(refresh_capabilities());
    let document = document_uri();
    let text = fixture_text();

    let request = client.one_refresh(vec![did_open(&document, 1, &text)]);
    client.send(ok_response(&request));
    // Ordinary traffic after the commit: a periodic line would have had every
    // chance to arrive, and the default session configures no period at all.
    let frames = client.round(vec![did_close(&document)]);
    assert!(
        observations_in(&frames).is_empty(),
        "a session that asked for no observability reports none: {:?}",
        observations_in(&frames)
    );
}

/// Under the opt-in, one bounded line per interval relates what the client
/// pulled to what the server asked to refresh: idle pulls climb
/// while refresh requests stay at zero, and the document commit that follows is
/// named as the source of the one request.
#[test]
fn the_observation_relates_idle_pulls_to_no_refresh_requests() {
    let (_temp, mut client) = start_session_with(
        refresh_capabilities(),
        Some((Level::Basic, Duration::from_millis(50))),
    );

    // The client pulls three times with no commit behind any of them. Every
    // pull is legal and answered; none of them asks the server to refresh, and
    // the pulls are counted once each even when a preparation parks one.
    for _ in 0..3 {
        client.pull_workspace();
    }
    let (_, idle) = client.read_until_observation(|line| line.contains("workspace=3"));
    assert!(
        idle.contains("requests=0"),
        "idle pulls earn no refresh request: {idle}"
    );
    assert!(
        idle.contains("input commits=0"),
        "no input commit happened, so none is reported: {idle}"
    );
    assert!(
        idle.contains("document=0"),
        "only workspace pulls were sent: {idle}"
    );

    // One document commit: the request it earns is reported as such, with the
    // pulls still visible beside it.
    let document = document_uri();
    let text = fixture_text();
    let request = client.one_refresh(vec![did_open(&document, 1, &text)]);
    client.send(ok_response(&request));
    let (_, after) = client.read_until_observation(|line| line.contains("document_edit=1"));
    assert!(
        after.contains("requests=1") && after.contains("immediate=1"),
        "the commit is the one request the session took: {after}"
    );
    assert!(
        after.contains("last_commit=document_edit"),
        "the request names the route that earned it: {after}"
    );
    assert!(
        after.contains("workspace=3"),
        "the pulls the client sent are still readable beside it: {after}"
    );
}
/// Every commit route the observation names is counted, and the commit that
/// moved no published revision is identified **and asked for nothing**
///
/// A reload of an **unchanged** project commits twice and both commits are
/// no-ops: the rediscovery installs equal project/SDK models, and
/// the build's terminal publication finds nothing further. Both
/// reach the funnel with `no_revision_change` and neither asks for a request.
#[test]
fn the_observation_names_every_commit_route() {
    let (_temp, mut client) = start_session_with(
        refresh_capabilities(),
        Some((Level::Basic, Duration::from_millis(25))),
    );
    let document = document_uri();
    let text = fixture_text();

    let opened = client.one_refresh(vec![did_open(&document, 1, &text)]);
    client.send(ok_response(&opened));
    let edited = client.one_refresh(vec![did_change(
        &document,
        2,
        vec![whole_document(&format!("{text}\nconst third = 3;\n"))],
    )]);
    client.send(ok_response(&edited));
    let saved = client.one_refresh(vec![notify(
        "textDocument/didSave",
        lsp_types::DidSaveTextDocumentParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri(&document),
            },
            text: None,
        },
    )]);
    client.send(ok_response(&saved));
    let batch = client.one_refresh(vec![watched_batch(&[
        document_path(),
        page("Later.ets"),
        page("Helper.ets"),
    ])]);
    client.send(ok_response(&batch));

    // Neither the unchanged rediscovery nor its no-change terminal publication
    // asks for anything — not now, and not as a follow-up.
    let reload_id = client.take_id();
    client.send(request(
        reload_id,
        "arkts/reloadProject",
        serde_json::Value::Null,
    ));
    let reload_frames = client.read_until(reload_id);
    assert!(
        refreshes_in(&reload_frames).is_empty(),
        "the unchanged rediscovery earns no request"
    );
    let owed = client.settle_refreshes();
    assert_eq!(owed.len(), 0, "the unchanged reload owes no follow-up");

    let closed = client.one_refresh(vec![did_close(&document)]);
    client.send(ok_response(&closed));

    let (_, line) = client.read_until_observation(|line| {
        line.contains("document_edit=4") && line.contains("build_publication=1")
    });
    for named in [
        "document_edit=4",
        "watcher_batch=1",
        "watcher_degradation=0",
        "reload_rediscovery=1",
        "build_publication=1",
        // Five effective commits: open, edit, save, one watcher batch and the
        // close. Both reload commits are no-ops and add none of them.
        "requests=5",
        "immediate=5",
        "coalesced=0",
        "withheld=0",
    ] {
        assert!(line.contains(named), "{named} missing from {line}");
    }
    assert!(
        line.contains("no_revision_change=2"),
        "both reload commits are no-change commits: {line}"
    );
    // Every request it did send is settled and none is left abandoned: the
    // no-change commits left no unsettled account behind them.
    let (_, settled) = client.read_until_observation(|line| line.contains("settled=5"));
    assert!(
        settled.contains("requests=5") && settled.contains("abandoned=0"),
        "five requests, five settlements, nothing abandoned: {settled}"
    );
}

/// A reload that **did** change still asks for the change: the rediscovery of
/// unchanged manifests is a no-op, and the build that publishes the
/// new file earns exactly one request — the rule is the revision move, never a
/// blanket skip.
#[test]
fn a_reload_of_a_changed_project_still_asks_for_the_change() {
    // The session serves a **copy** of the fixture: this test makes the project
    // change on disk, and no test may write into the checked-in fixture tree.
    let project = tempfile::tempdir().expect("tempdir");
    copy_fixture_project(project.path());
    let (_temp, mut client) = start_session_over(
        project.path(),
        refresh_capabilities(),
        Some((Level::Basic, Duration::from_millis(25))),
    );

    // A manifest edit changes the project's model identity, so the reload's
    // rediscovery is a real commit; the build then publishes the edited
    // manifest. (A new source file alone would move no manifest and the
    // rediscovery would be a no-op.)
    let manifest = project.path().join("entry/src/main/module.json5");
    let text = std::fs::read_to_string(&manifest).expect("the module manifest");
    std::fs::write(&manifest, format!("{text}\n")).expect("rewrite the module manifest");

    let reload_id = client.take_id();
    client.send(request(
        reload_id,
        "arkts/reloadProject",
        serde_json::Value::Null,
    ));
    let reload_frames = client.read_until(reload_id);
    let reloaded = refreshes_in(&reload_frames);
    assert_eq!(
        reloaded.len(),
        1,
        "the changed rediscovery earns exactly one request"
    );
    client.send(ok_response(&reloaded[0]));
    let owed = client.settle_refreshes();
    assert_eq!(
        owed.len(),
        1,
        "the terminal build published the edited manifest, so it owes one more"
    );
    assert!(
        client.settle_refreshes().is_empty(),
        "the changed reload asks for nothing more"
    );

    let (_, line) = client.read_until_observation(|line| line.contains("reload_rediscovery=1"));
    assert!(
        line.contains("build_publication=1"),
        "the changed reload's terminal publication is a commit of its own: {line}"
    );
    assert!(
        line.contains("no_revision_change=0"),
        "both commits of a changed reload moved the published revision: {line}"
    );
}

/// Without a reload, every commit route moves the published revision: the
/// no-change commit above is the unchanged reload's terminal publication, not a
/// document edit or a watcher batch.
#[test]
fn document_and_watcher_commits_move_the_published_revision() {
    let (_temp, mut client) = start_session_with(
        refresh_capabilities(),
        Some((Level::Basic, Duration::from_millis(25))),
    );
    let document = document_uri();
    let text = fixture_text();

    let opened = client.one_refresh(vec![did_open(&document, 1, &text)]);
    client.send(ok_response(&opened));
    let edited = client.one_refresh(vec![did_change(
        &document,
        2,
        vec![whole_document(&format!("{text}\nconst third = 3;\n"))],
    )]);
    client.send(ok_response(&edited));
    let saved = client.one_refresh(vec![notify(
        "textDocument/didSave",
        lsp_types::DidSaveTextDocumentParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri(&document),
            },
            text: None,
        },
    )]);
    client.send(ok_response(&saved));
    let batch = client.one_refresh(vec![watched_batch(&[
        document_path(),
        page("Later.ets"),
        page("Helper.ets"),
    ])]);
    client.send(ok_response(&batch));
    let closed = client.one_refresh(vec![did_close(&document)]);
    client.send(ok_response(&closed));

    let (_, line) = client.read_until_observation(|line| line.contains("document_edit=4"));
    assert!(
        line.contains("watcher_batch=1") && line.contains("no_revision_change=0"),
        "every route here moved the published revision: {line}"
    );
}

/// An out-of-band configuration change asks for a refresh even though the
/// project and SDK models are equal. The toolchain schema adapter is re-driven
/// by a load, and its result is part of the snapshot's configuration surface;
/// a change there moves the revision without any published input moving, and
/// the refresh funnel must see that move.
#[test]
fn an_out_of_band_schema_change_asks_for_a_refresh() {
    let temp = tempfile::tempdir().expect("tempdir");
    let project = temp.path().join("project");
    copy_fixture_project(&project);
    // A version-stamped DevEco root with none of the adapter's files: every
    // configuration role starts Unavailable for "not found".
    let deveco = temp.path().join("deveco/api-1.0-ide-1.0.0");
    std::fs::create_dir_all(&deveco).expect("create the toolchain root");
    let config = ServerConfig::new(
        project.clone(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    )
    .with_deveco_root(Some(deveco.clone()));
    let (server, client) = Connection::memory();
    let io: Arc<dyn LoaderIo> = Arc::new(FsLoaderIo);
    let policy = WatchPolicy {
        debounce_ms: NEVER_DEBOUNCE,
        ..WatchPolicy::default()
    };
    std::thread::spawn(move || {
        arkts_lsp::server::run_connection_with_io_and_policy(server, config, io, policy)
    });
    let mut client = Client::new(client);
    client
        .send(initialize_request_with_capabilities(
            &project,
            refresh_capabilities(),
        ))
        .send(initialized());
    assert!(
        client.refreshes(vec![]).is_empty(),
        "the startup preload is not an input commit"
    );
    let revision_before = runtime_revision(&mut client, 900);

    // A schema file appears under the toolchain root; no project or SDK input
    // moves, and the file is not the verified bytes, so the role becomes
    // Unavailable for a different reason. That is still a configuration change.
    let schema = deveco
        .join("tools/hvigor/hvigor-ohos-plugin/res/schemas/ohos-project-build-profile-schema.json");
    std::fs::create_dir_all(schema.parent().expect("schema parent"))
        .expect("create the schema directory");
    std::fs::write(&schema, "{\"not\":\"the verified bytes\"}\n").expect("write the schema");

    let reload_id = client.take_id();
    client.send(request(
        reload_id,
        "arkts/reloadProject",
        serde_json::Value::Null,
    ));
    let frames = client.read_until(reload_id);
    let early = refreshes_in(&frames);
    for refresh in &early {
        client.send(ok_response(refresh));
    }
    let owed = client.settle_refreshes();
    assert_eq!(
        early.len() + owed.len(),
        1,
        "the out-of-band configuration change earns exactly one refresh"
    );

    let revision_after = runtime_revision(&mut client, 901);
    assert!(
        revision_after > revision_before,
        "the configuration change moves the published revision: {revision_before} -> {revision_after}"
    );
}

/// The session's published revision, read through the runtime-stats request.
fn runtime_revision(client: &mut Client, id: i32) -> u64 {
    client.send(request(
        id,
        "arkts/runtimeStats",
        serde_json::json!({"level":"detailed"}),
    ));
    let stats = receive_result(&client.connection, id);
    stats["revision"]
        .as_u64()
        .unwrap_or_else(|| panic!("runtime stats carry a revision: {stats}"))
}
