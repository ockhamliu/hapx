//! R1-WATCHER-OBSERVATION: a client-reported filesystem event becomes one
//! atomic input transaction.
//!
//! A snapshot is not an observation (see the module docs of
//! `analysis::snapshot` and `analysis::host`): the preload's completeness claim
//! is a claim about the last *enumeration*, and nothing outside an explicit
//! transaction may move it. A file created, changed or deleted while the server
//! runs therefore stays invisible until a client reports it: without the event
//! route `workspace/didChangeWatchedFiles` would fall through the message
//! loop's catch-all, and only an explicit `arkts/reloadProject` would publish
//! the change.
//!
//! The claims measured here:
//!
//! * one notification batch is **one** `InputTransaction`: a created file, a
//!   changed file and a deleted file in the same notification publish in one
//!   step, in notification order (last write wins for a path named twice), and
//!   a snapshot captured before the batch keeps its old inputs, its old answers
//!   and its own completeness value;
//! * the event pays the reads it performs — the batch's load report counts
//!   every provider call — and a query on the resulting snapshot costs none;
//! * a created file below a source root withdraws the completeness claim (the
//!   enumeration never saw it); a deleted one is published as absent, which is
//!   what the resolution stage answers with 4002;
//! * created/removed **directories** publish `SetDir`/`SetAbsentDir` (a
//!   file-only watcher would leave every listing-based probe stale);
//! * a manifest change (`build-profile.json5`, `module.json5`,
//!   `oh-package.json5`) rediscovers the project through the same atomic path
//!   as `arkts/reloadProject`;
//! * an event for an **open** document never republishes that path's text: the
//!   editor overlay is the authority for a file's content while it is open;
//! * a storm is bounded: the injected [`WatchPolicy`] caps distinct pending
//!   paths, cap-sized flushes and the session's automatic windows, degrades
//!   exactly once with a bounded trace, marks the project incomplete (rename and
//!   the checker fail closed), and a successful `arkts/reloadProject` is the
//!   recovery — a failed reload keeps the mark;
//! * a client that paces small windows below the pending cap is bounded by the
//!   same session ledger: each window spends one unit, the window after the last
//!   one degrades, and a reload starts the next bounded session;
//! * negative control: with no event, nothing changes — a snapshot is still not
//!   an observation.
//!
//! Robustness (no panic, no fabricated input): a non-`file:` URI, a
//! percent-encoded and non-ASCII path, an event before `initialized`, an event
//! after `shutdown`, and a `client/registerCapability` the client answers with
//! an error or not at all. The bounded-policy tests inject a small policy and a
//! long debounce, so none of them waits on a wall clock.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use arkts_lsp::ServerConfig;
use arkts_lsp::analysis::host::{AnalysisHost, ProjectBuildStep, WatchedChange, WatchedChangeKind};
use arkts_lsp::analysis::loader::{BatchBudget, LoadBudget};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{LoaderIo, MemLoaderIo};
use arkts_lsp::check::cli::{EXIT_INTERNAL, FailOn, exit_code, warnings};
use arkts_lsp::check::{CheckProfile, CheckSession};
use arkts_lsp::features::diagnostics::internal_diagnostics;
use arkts_lsp::features::rename::{RenameError, rename};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::server::WatchPolicy;
use arkts_lsp::server::commands as lsp_commands;
use arkts_lsp::text::{LanguageKind, path_to_uri};
use arkts_lsp_test_support::answers::codes;
use arkts_lsp_test_support::protocol::await_preload;
use arkts_lsp_test_support::protocol::definition_request;
use arkts_lsp_test_support::protocol::did_open;
use arkts_lsp_test_support::protocol::initialized;
use arkts_lsp_test_support::protocol::notify;
use arkts_lsp_test_support::protocol::path_uri as uri;
use arkts_lsp_test_support::protocol::request;
use arkts_lsp_test_support::protocol::spawn_server_with_io;
use arkts_lsp_test_support::protocol::uri_of;
use arkts_lsp_test_support::snapshot::diagnostics_for_path;
use arkts_lsp_test_support::snapshot::document_for;
use arkts_lsp_test_support::snapshot::preloaded_host;
use lsp_server::{Connection, Message, Request, RequestId, Response};

// --------------------------------------------------------------- host fixture

const ROOT: &str = "/r1/watcher";
const ETS_ROOT: &str = "/r1/watcher/entry/src/main/ets";
const PAGE: &str = "/r1/watcher/entry/src/main/ets/page.ets";
const HELPER: &str = "/r1/watcher/entry/src/main/ets/helper.ets";
/// The directory [`UNUSED`] lives in: a directory the preload listed.
const PAGES_DIR: &str = "/r1/watcher/entry/src/main/ets/pages";
/// A source file the preload enumerates that no import reaches.
const UNUSED: &str = "/r1/watcher/entry/src/main/ets/pages/unused.ets";
/// A source file that does not exist when the preload runs: [`PAGE`] imports
/// it, so the preload publishes its candidate paths as absent.
const LATE: &str = "/r1/watcher/entry/src/main/ets/late.ets";
/// The package root the project's module declares.
const OH_MODULES: &str = "/r1/watcher/oh_modules";

/// [`PAGE`]'s text. Both bindings are **used** in the body on purpose: the
/// assertions below are about what the watch batch publishes (a 4002 that
/// disappears, the enumeration claim, the read accounting), and an unreferenced
/// `late` would also carry the declaration stage's unused-import warning (TS
/// 6133, ) into every one of them.
const PAGE_TEXT: &str = "import { helper } from './helper';\nimport { late } from './late';\nconst total = helper;\nconst other = late;\n";
/// A page whose single import resolves at preload: the deletion test needs a
/// project that starts out clean.
const HELPER_ONLY_PAGE_TEXT: &str =
    "import { helper } from './helper';\nexport const total = helper;\n";
const HELPER_TEXT: &str = "export const helper = 1;\n";
const UNUSED_TEXT: &str = "export const unused = 1;\n";
const LATE_TEXT: &str = "export const late = 1;\n";

/// [`PAGE`]'s text with a duplicate `const x`: one declaration diagnostic, so a
/// change in the published text is visible in the pipeline's answer.
const PAGE_DUPLICATE_TEXT: &str = "const x = 1;\nconst x = 2;\n";
/// Changed [`HELPER`] text: a syntax error, so the answer moves with the text.
const HELPER_BROKEN_TEXT: &str = "export const helper = ;\n";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS_ROOT),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: vec![PathBuf::from(ROOT).join("oh_modules")],
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "r1-watcher".to_string(),
    })
}

/// The preload's world: the importer, its resolvable dependency, one file no
/// import reaches and the directory that holds it. [`LATE`] is deliberately
/// absent.
fn fixture_io() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT)
        .add_file(HELPER, HELPER_TEXT)
        .add_file(UNUSED, UNUSED_TEXT);
    io
}

fn diagnostics_of(snapshot: &AnalysisSnapshot, path: &Path) -> Vec<u32> {
    codes(&diagnostics_for_path(snapshot, path))
}

fn created(path: &str) -> WatchedChange {
    WatchedChange::new(path, WatchedChangeKind::Created)
}

fn changed(path: &str) -> WatchedChange {
    WatchedChange::new(path, WatchedChangeKind::Changed)
}

fn deleted(path: &str) -> WatchedChange {
    WatchedChange::new(path, WatchedChangeKind::Deleted)
}

/// The [files, dirs, rounds] budget a batch of one created file does not fit
/// in: it cuts the batch short so the truncation path is reachable.
fn tight_budget() -> LoadBudget {
    LoadBudget {
        max_files: 1,
        max_dirs: 0,
        max_rounds: 1,
        ..LoadBudget::default()
    }
}

// ----------------------------------------------------------- protocol harness

/// The protocol fixture on disk: discovery reads these manifests, the paired
/// in-memory provider holds the same source text.
///
/// The server's loader reads through the provider, while project discovery
/// reads the manifests with `std::fs`, so the two must agree on the real
/// directory.
struct ProtocolFixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    ets: PathBuf,
    io: Arc<MemLoaderIo>,
}

/// `build-profile.json5` + one module whose source root is
/// `entry/src/main/ets`, with the same hermetic text the provider holds.
fn protocol_fixture_with(page_text: &str) -> ProtocolFixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(&ets).expect("source root");
    std::fs::write(
        root.join("build-profile.json5"),
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n",
    )
    .expect("build profile");
    std::fs::write(
        root.join("entry/src/main/module.json5"),
        "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n",
    )
    .expect("module manifest");
    std::fs::write(ets.join("page.ets"), page_text).expect("page");
    std::fs::write(ets.join("helper.ets"), PROTOCOL_HELPER_TEXT).expect("helper");

    let io = Arc::new(MemLoaderIo::new());
    io.add_file(ets.join("page.ets"), page_text)
        .add_file(ets.join("helper.ets"), PROTOCOL_HELPER_TEXT);
    ProtocolFixture {
        _temp: temp,
        root,
        ets,
        io,
    }
}

fn protocol_fixture() -> ProtocolFixture {
    protocol_fixture_with(PROTOCOL_PAGE_TEXT)
}

const PROTOCOL_PAGE_TEXT: &str = "import { late } from './later';\nexport const total = late;\n";
/// A page whose import resolves at preload: the deletion and manifest tests
/// need a project that starts out complete and clean.
const PROTOCOL_HELPER_PAGE_TEXT: &str =
    "import { helper } from './helper';\nexport const total = helper;\n";
const PROTOCOL_HELPER_TEXT: &str = "export const helper = 1;\n";
const PROTOCOL_LATE_TEXT: &str = "export const late = 1;\n";
/// The first identifier of the import binding in either page text.
const PROTOCOL_BINDING_USE: lsp_types::Position = lsp_types::Position {
    line: 0,
    character: 9,
};

fn server_for(fixture: &ProtocolFixture) -> (Connection, JoinHandle<anyhow::Result<()>>) {
    spawn_server_with_io(
        ServerConfig::new(
            fixture.root.clone(),
            fixture.root.join("sdk"),
            fixture.root.join("cache"),
        ),
        fixture.io.clone(),
    )
}

/// The client capabilities a session needs before the server may ask it to
/// watch files: LSP 3.17 dynamic registration for
/// `workspace/didChangeWatchedFiles`.
fn watched_files_client_capabilities() -> lsp_types::ClientCapabilities {
    lsp_types::ClientCapabilities {
        workspace: Some(lsp_types::WorkspaceClientCapabilities {
            did_change_watched_files: Some(lsp_types::DidChangeWatchedFilesClientCapabilities {
                dynamic_registration: Some(true),
                relative_pattern_support: None,
            }),
            ..lsp_types::WorkspaceClientCapabilities::default()
        }),
        ..lsp_types::ClientCapabilities::default()
    }
}

fn initialize_request(workspace: &Path) -> Message {
    initialize_request_with_capabilities(workspace, watched_files_client_capabilities())
}

fn initialize_request_with_capabilities(
    workspace: &Path,
    capabilities: lsp_types::ClientCapabilities,
) -> Message {
    request(
        1,
        "initialize",
        lsp_types::InitializeParams {
            process_id: None,
            capabilities,
            workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
                uri: uri_of(workspace),
                name: "r1-watcher-observation".to_string(),
            }]),
            ..lsp_types::InitializeParams::default()
        },
    )
}

/// A `workspace/didChangeWatchedFiles` notification carrying `events`.
fn watched_files(events: Vec<lsp_types::FileEvent>) -> Message {
    notify(
        "workspace/didChangeWatchedFiles",
        lsp_types::DidChangeWatchedFilesParams { changes: events },
    )
}

fn event(path: &Path, typ: lsp_types::FileChangeType) -> lsp_types::FileEvent {
    lsp_types::FileEvent {
        uri: uri_of(path),
        typ,
    }
}

/// Send `shutdown`, wait for its response, then `exit`: the server treats an
/// `exit` without a preceding `shutdown` as a protocol violation.
fn shutdown(connection: &Connection) {
    connection
        .sender
        .send(request(90, "shutdown", serde_json::Value::Null))
        .unwrap();
    receive_response(connection, 90);
    connection
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
}

/// How long a test waits for the message it is looking for. A server that
/// blocks (on the handshake, on a registration answer) fails the test instead of
/// hanging it.
const MESSAGE_TIMEOUT: Duration = Duration::from_secs(30);

/// Join the server thread with a **bounded** wait, like [`receive_message`]:
/// a thread that neither finishes nor panics fails the test with the reason
/// instead of hanging the harness, which has no timeout of its own.
fn join_server(handle: JoinHandle<anyhow::Result<()>>) -> anyhow::Result<()> {
    let deadline = std::time::Instant::now() + MESSAGE_TIMEOUT;
    while !handle.is_finished() {
        assert!(
            std::time::Instant::now() < deadline,
            "the server thread did not finish within {MESSAGE_TIMEOUT:?}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.join().expect("the server thread must not panic")
}

/// The next message the server sends, or a panic on timeout/disconnect.
fn receive_message(connection: &Connection) -> Message {
    match connection.receiver.recv_timeout(MESSAGE_TIMEOUT) {
        Ok(message) => message,
        Err(error) => panic!("no message from the server within {MESSAGE_TIMEOUT:?}: {error}"),
    }
}

// divergence: the signature differs from arkts_lsp_test_support::protocol::receive_response (arity or return type).
/// The response to request `id`; server-initiated requests (the watcher
/// registration) and unrelated notifications in between are skipped.
fn receive_response(connection: &Connection, id: i32) -> serde_json::Value {
    loop {
        if let Message::Response(response) = receive_message(connection)
            && response.id == RequestId::from(id)
        {
            return response.response_result.unwrap_or(serde_json::Value::Null);
        }
    }
}

/// The error response to request `id`.
fn receive_error(connection: &Connection, id: i32) -> lsp_server::ResponseError {
    loop {
        if let Message::Response(response) = receive_message(connection)
            && response.id == RequestId::from(id)
        {
            return response
                .response_result
                .expect_err("the request was rejected");
        }
    }
}

// Frames `await_preload` read past while synchronising, replayed in arrival
// order before the connection is read again.
//
// The preload wait must read the channel to know the build advanced, and the
// tests in this file then hunt for a specific frame — the watcher registration
// request or a trace notification. Dropping what the wait saw would lose them,
// so they are kept here and every reader in this file takes from the front of
// this queue first. One queue is enough because a test drives one server on one
// thread.
thread_local! {
    static PASSED_FRAMES: RefCell<Vec<Message>> = const { RefCell::new(Vec::new()) };
}

/// Stash the frames a preload wait read past, so the readers below see them.
fn keep_passed_frames(passed: Vec<Message>) {
    PASSED_FRAMES.with(|frames| frames.borrow_mut().extend(passed));
}

/// The oldest stashed frame, if any.
///
/// Drained from the **front**: [`keep_passed_frames`] extends in arrival order,
/// so taking from the back would replay a wait's frames backwards.
fn take_stashed_frame() -> Option<Message> {
    PASSED_FRAMES.with(|frames| {
        let mut frames = frames.borrow_mut();
        if frames.is_empty() {
            None
        } else {
            Some(frames.remove(0))
        }
    })
}

/// The next frame: a stashed one if any, else the connection's.
fn next_frame(connection: &Connection) -> Message {
    let stashed = take_stashed_frame();
    match stashed {
        Some(message) => message,
        None => receive_message(connection),
    }
}

/// The next server-initiated request with this method.
fn receive_request(connection: &Connection, method: &str) -> Request {
    loop {
        if let Message::Request(request) = next_frame(connection)
            && request.method == method
        {
            return request;
        }
    }
}

/// How long a test waits before concluding the server sent no request: long
/// enough to catch a premature one, short enough not to stall the suite.
const QUIET_PERIOD: Duration = Duration::from_millis(750);

/// The next server-initiated request with this method, or `None` when nothing
/// arrives during [`QUIET_PERIOD`]. Unlike [`receive_request`] this never
/// panics, which is what a "the server sent nothing" assertion needs.
fn try_receive_request(connection: &Connection, method: &str) -> Option<Request> {
    let deadline = std::time::Instant::now() + QUIET_PERIOD;
    loop {
        // A stashed frame is available *now*, so it never counts against the
        // quiet period; only a genuinely empty queue starts the wait.
        let stashed = take_stashed_frame();
        if let Some(message) = stashed {
            if let Message::Request(request) = message
                && request.method == method
            {
                return Some(request);
            }
            continue;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match connection.receiver.recv_timeout(remaining) {
            Ok(Message::Request(request)) if request.method == method => return Some(request),
            Ok(_) => {}
            Err(_) => return None,
        }
    }
}

/// The definition the server answers for `position` in `uri` (`None` for an
/// unresolved position).
fn definition_uri(connection: &Connection, id: i32, uri: &str) -> Option<String> {
    connection
        .sender
        .send(definition_request(id, uri, PROTOCOL_BINDING_USE))
        .unwrap();
    let result: Option<lsp_types::GotoDefinitionResponse> =
        serde_json::from_value(receive_response(connection, id)).unwrap();
    match result {
        Some(lsp_types::GotoDefinitionResponse::Array(mut locations)) => {
            assert_eq!(locations.len(), 1, "exactly one location: {locations:?}");
            Some(locations.pop().expect("one location").uri.to_string())
        }
        other => panic!("expected one location in the array shape, got {other:?}"),
    }
}

/// Bring a fresh server to the point where it answers requests: initialize,
/// acknowledge, open the importer with `page_text`.
fn start_initialized_server(
    fixture: &ProtocolFixture,
    page_text: &str,
) -> (Connection, JoinHandle<anyhow::Result<()>>) {
    let (client, handle) = server_for(fixture);
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();
    // The preload is stepped in production: `initialize` returns
    // while the build is still in flight, and every test here counts provider
    // reads from a watermark taken after this point — so the build must have
    // settled first, or those counts are the build's own. The frames the wait
    // read past are kept, because the tests below hunt for the watcher
    // registration request and its traces.
    keep_passed_frames(await_preload(&client));
    let page = fixture.ets.join("page.ets");
    client
        .sender
        .send(did_open(&path_to_uri(&page), 1, page_text))
        .unwrap();
    (client, handle)
}

// --------------------------------------------------------- the event mapping

/// A created source file: the batch reads it (and the closure it spells),
/// publishes `SetFile` plus the parent's refreshed listing, the import that had
/// no target resolves, and the enumeration claim is withdrawn — the file is a
/// check target the enumeration never saw.
#[test]
fn a_created_file_batch_publishes_the_file_and_withdraws_the_claim() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    assert!(before.project_inputs_complete());
    assert_eq!(
        diagnostics_of(&before, Path::new(PAGE)),
        vec![4002],
        "the import has no target before the event"
    );

    io.add_file(LATE, LATE_TEXT);
    let reads_before = io.read_count();
    let report = host.apply_watched_changes(&[created(LATE)]);

    assert_eq!(report.events, 1);
    assert_eq!(report.paths, 1);
    assert_eq!(report.open_documents, 0);
    assert!(!report.manifest);
    assert!(
        report.load.provider_reads() > 0,
        "the event is an observation: it pays the reads it performs: {report:?}"
    );
    assert_eq!(
        io.read_count() - reads_before,
        report.load.provider_reads(),
        "the report counts exactly the provider calls the batch made: {report:?}"
    );

    let after = host.snapshot();
    assert_eq!(
        after.text_for_path(Path::new(LATE)).as_deref(),
        Some(LATE_TEXT),
        "the created file is a published input"
    );
    assert_eq!(
        diagnostics_of(&after, Path::new(PAGE)),
        Vec::<u32>::new(),
        "the importer resolves the file the event published"
    );
    assert_eq!(
        after.provider_reads(),
        0,
        "and the query answered from the published inputs"
    );
    assert!(
        !host.project_inputs_complete(),
        "a source file the enumeration never saw withdraws the whole-project claim: {:#?}",
        host.input_completeness()
    );
    assert!(
        !after.project_inputs_complete(),
        "the new snapshot fails closed"
    );
    assert_eq!(after.provider_reads(), 0);

    // The snapshot captured before the batch keeps its own table, its own
    // answers and its own claim.
    assert!(before.project_inputs_complete());
    assert!(before.text_for_path(Path::new(LATE)).is_none());
    assert_eq!(diagnostics_of(&before, Path::new(PAGE)), vec![4002]);
    assert_eq!(before.provider_reads(), 0);
}

/// A created file's batch reads exactly the file and the import closure it now
/// spells — the created text and its dependency, nothing else — and the report's
/// read count is the provider's own delta. The batch publishes the file's text
/// plus the refreshed parent listing, so the enumeration claim is withdrawn
/// (`a_created_file_batch_publishes_the_file_and_withdraws_the_claim` pins the
/// claim itself).
#[test]
fn a_created_file_batch_reads_exactly_the_file_and_its_import_closure() {
    const FRESH: &str = "/r1/watcher/entry/src/main/ets/fresh.ets";
    const FRESH_TEXT: &str = "import { helper } from './helper';\nexport const fresh = helper;\n";
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    io.add_file(FRESH, FRESH_TEXT);
    io.clear_log();
    let reads_before = io.read_count();

    let report = host.apply_watched_changes(&[created(FRESH)]);

    assert_eq!(
        io.text_reads(),
        vec![PathBuf::from(FRESH), PathBuf::from(HELPER)],
        "exactly the created file and the dependency its closure spells"
    );
    assert_eq!(
        io.read_count() - reads_before,
        report.load.provider_reads(),
        "the report counts exactly the provider calls the batch made: {report:?}"
    );
    assert!(
        !report.complete,
        "a newly published source file withdraws the enumeration's claim"
    );
    assert_eq!(report.open_documents, 0);
    assert!(!report.manifest);
}

/// A deleted file: the absence is published, the parent listing no longer holds
/// the name, the resolution stage reports 4002 for the import that named it,
/// and an enumerated target going away withdraws the claim.
#[test]
fn a_deleted_file_event_publishes_the_absence_and_the_resolution_stage_reports_4002() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, HELPER_ONLY_PAGE_TEXT)
        .add_file(HELPER, HELPER_TEXT)
        .add_file(UNUSED, UNUSED_TEXT);
    let mut host = preloaded_host(project(), io.clone());
    let page_uri = uri(PAGE);
    host.open_document(document_for(PAGE, HELPER_ONLY_PAGE_TEXT));
    let before = host.snapshot();
    assert!(
        codes(&internal_diagnostics(&before, &page_uri)).is_empty(),
        "the import resolves before the deletion: {:?}",
        codes(&internal_diagnostics(&before, &page_uri))
    );

    io.remove(HELPER);
    io.clear_log();
    let reads_before = io.read_count();
    let report = host.apply_watched_changes(&[deleted(HELPER)]);
    assert_eq!(report.events, 1);
    assert_eq!(
        io.text_reads(),
        Vec::<PathBuf>::new(),
        "a deletion reads no file text: the event itself is the observation"
    );
    assert_eq!(
        io.read_count() - reads_before,
        1,
        "only the parent listing is read"
    );
    assert_eq!(
        io.read_count() - reads_before,
        report.load.provider_reads(),
        "the report counts exactly the provider calls the batch made: {report:?}"
    );

    let after = host.snapshot();
    assert!(
        after.inputs().is_absent_file(Path::new(HELPER)),
        "the deletion is a published observation, not a repeated probe"
    );
    assert!(after.file_input(Path::new(HELPER)).is_none());
    assert!(
        !after
            .inputs()
            .dir(Path::new(ETS_ROOT))
            .expect("the preload published the source-root listing")
            .has_file("helper.ets"),
        "the parent listing was refreshed and no longer holds the name"
    );
    assert_eq!(
        codes(&internal_diagnostics(&after, &page_uri)),
        vec![4002],
        "the resolution stage reports the missing file"
    );
    assert!(
        !after.project_inputs_complete(),
        "an enumerated target was withdrawn"
    );
    assert_eq!(
        after.provider_reads(),
        0,
        "answered from the published inputs"
    );

    // The old snapshot keeps the file, its text and its answer.
    assert!(before.file_input(Path::new(HELPER)).is_some());
    assert!(codes(&internal_diagnostics(&before, &page_uri)).is_empty());
    assert!(before.project_inputs_complete());
}

/// A changed file: the published text moves with the disk, the pipeline's
/// answer follows the new text, the batch pays its reads — and the query after
/// it pays none.
#[test]
fn a_changed_file_event_moves_the_published_text_and_the_pipeline_follows_it() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    let helper_revision = before.input_revision(Path::new(HELPER)).expect("revision");
    assert!(
        diagnostics_of(&before, Path::new(HELPER)).is_empty(),
        "the original text is clean"
    );

    io.set_text(HELPER, HELPER_BROKEN_TEXT);
    let reads_before = io.read_count();
    let report = host.apply_watched_changes(&[changed(HELPER)]);

    let after = host.snapshot();
    assert_eq!(
        after.text_for_path(Path::new(HELPER)).as_deref(),
        Some(HELPER_BROKEN_TEXT)
    );
    assert!(
        after.input_revision(Path::new(HELPER)).expect("revision") > helper_revision,
        "the changed text moved the input revision"
    );
    let diagnostics = diagnostics_of(&after, Path::new(HELPER));
    assert!(
        !diagnostics.is_empty(),
        "the pipeline diagnoses the new text"
    );
    assert_eq!(
        after.provider_reads(),
        0,
        "the query after the batch read no provider"
    );
    assert_eq!(io.read_count(), reads_before + report.load.provider_reads());

    assert_eq!(
        before.text_for_path(Path::new(HELPER)).as_deref(),
        Some(HELPER_TEXT),
        "the old snapshot keeps the old text"
    );
    assert!(diagnostics_of(&before, Path::new(HELPER)).is_empty());
}

/// An event naming an open document never republishes that path's text: the
/// editor's buffer is the newer truth while the document is open, so the
/// overlay — and every diagnostic derived from it — is exactly what it was.
/// A *deletion* of an open path is published (the overlay answers the text
/// either way) and still leaves the buffer alone.
#[test]
fn an_event_for_an_open_document_never_republishes_its_text() {
    const DISK_TEXT: &str = "const y = ;\n";
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let page_uri = uri(PAGE);
    host.open_document(document_for(PAGE, PAGE_DUPLICATE_TEXT));
    let before = host.snapshot();
    let overlay = codes(&internal_diagnostics(&before, &page_uri));
    assert!(!overlay.is_empty(), "the overlay is diagnostic-sensitive");

    io.set_text(PAGE, DISK_TEXT);
    io.clear_log();
    let reads_before = io.read_count();
    let report = host.apply_watched_changes(&[changed(PAGE)]);
    assert_eq!(
        report.open_documents, 1,
        "the event named an open document: {report:?}"
    );
    assert_eq!(
        report.load.files, 0,
        "no file text is published through a watcher: {report:?}"
    );
    assert_eq!(
        io.text_reads(),
        Vec::<PathBuf>::new(),
        "the disk text of an open document is never read by a batch"
    );
    assert_eq!(
        io.read_count() - reads_before,
        report.load.provider_reads(),
        "the batch pays exactly the reads it performs: {report:?}"
    );

    let after = host.snapshot();
    assert_eq!(
        after.document(&page_uri).expect("still open").text(),
        PAGE_DUPLICATE_TEXT,
        "the buffer is untouched"
    );
    assert_eq!(
        after.text_for_path(Path::new(PAGE)),
        Some(Arc::from(PAGE_DUPLICATE_TEXT)),
        "the overlay outranks every input"
    );
    assert_ne!(
        after
            .file_input(Path::new(PAGE))
            .map(|input| input.text.shared()),
        Some(Arc::from(DISK_TEXT)),
        "the disk text was not published as the path's input"
    );
    assert_eq!(
        codes(&internal_diagnostics(&after, &page_uri)),
        overlay,
        "diagnostics follow the buffer, not the disk"
    );

    io.remove(PAGE);
    let deletion = host.apply_watched_changes(&[deleted(PAGE)]);
    assert_eq!(
        deletion.open_documents, 0,
        "a deletion is not an overlay-kept event: {deletion:?}"
    );
    let deleted = host.snapshot();
    assert!(
        deleted.inputs().is_absent_file(Path::new(PAGE)),
        "a deletion of an open path is still a disk observation"
    );
    assert!(deleted.is_open(&page_uri));
    assert_eq!(
        deleted.text_for_path(Path::new(PAGE)),
        Some(Arc::from(PAGE_DUPLICATE_TEXT)),
        "and the overlay still answers the text"
    );
    assert_eq!(codes(&internal_diagnostics(&deleted, &page_uri)), overlay);
}

/// A created directory: no file event names the file inside it, so the batch
/// must publish the directory's own listing — that is what the resolver's
/// candidate ladder, the package scan and the next enumeration read. The
/// listing holds a source file the enumeration never saw, so the claim is
/// withdrawn even though no file event arrived.
#[test]
fn a_created_directory_event_publishes_the_listing_its_probes_read() {
    const SUB: &str = "/r1/watcher/entry/src/main/ets/pages/sub";
    const MOD: &str = "/r1/watcher/entry/src/main/ets/pages/sub/mod.ets";
    const MOD_TEXT: &str = "export const mod = 1;\n";
    const IMPORTING_PAGE: &str = "import { mod } from './pages/sub/mod';\nconst total = mod;\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, IMPORTING_PAGE)
        .add_file(UNUSED, UNUSED_TEXT);
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    assert_eq!(
        diagnostics_of(&before, Path::new(PAGE)),
        vec![4002],
        "no listing holds the directory yet"
    );
    assert!(before.project_inputs_complete());

    io.add_file(MOD, MOD_TEXT);
    io.clear_log();
    let report = host.apply_watched_changes(&[created(SUB)]);
    assert_eq!(report.events, 1);
    assert_eq!(
        io.dir_reads(),
        vec![PathBuf::from(SUB), PathBuf::from(PAGES_DIR)],
        "the new directory's own listing and its parent's, in that order"
    );
    assert_eq!(
        io.read_count(),
        3,
        "one classification probe and two listings"
    );
    assert_eq!(
        report.load.provider_reads(),
        3,
        "the report counts the probe and both listings: {report:?}"
    );

    let after = host.snapshot();
    assert!(
        after.inputs().dir(Path::new(SUB)).is_some(),
        "the created directory's own listing is published"
    );
    assert!(
        after.text_for_path(Path::new(MOD)).is_none(),
        "a directory event publishes no file text"
    );
    assert_eq!(
        diagnostics_of(&after, Path::new(PAGE)),
        Vec::<u32>::new(),
        "the ladder finds the file through the published listing"
    );
    assert!(
        !after.project_inputs_complete(),
        "the listing holds a source file the enumeration never saw"
    );
    assert!(
        after.inputs().dir(Path::new(PAGES_DIR)).is_some(),
        "the parent listing was refreshed too"
    );
    assert_eq!(
        after.provider_reads(),
        0,
        "the ladder answered from the published listing alone"
    );
}

/// The other half of the directory caveat: a created **package** directory. No
/// file event names `oh_modules/pkg/index.ets`; the bare import resolves only
/// because the batch published the listings the package scan and the entry
/// ladder read — the directory itself and `oh_modules`.
#[test]
fn a_created_package_directory_event_makes_the_package_entry_resolve() {
    const PKG_DIR: &str = "/r1/watcher/oh_modules/pkg";
    const PKG_ENTRY: &str = "/r1/watcher/oh_modules/pkg/index.ets";
    const PKG_TEXT: &str = "export const packed = 1;\n";
    const IMPORTING_PAGE: &str = "import { packed } from 'pkg';\nconst total = packed;\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, IMPORTING_PAGE)
        .add_file(UNUSED, UNUSED_TEXT);
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    assert_eq!(
        diagnostics_of(&before, Path::new(PAGE)),
        vec![4001],
        "the package does not exist yet, so the bare import is unresolved"
    );

    io.add_file(PKG_ENTRY, PKG_TEXT);
    let report = host.apply_watched_changes(&[created(PKG_DIR)]);

    let after = host.snapshot();
    assert!(
        after.inputs().dir(Path::new(PKG_DIR)).is_some(),
        "the created package directory's own listing is published"
    );
    assert!(
        after.inputs().dir(Path::new(OH_MODULES)).is_some(),
        "and so is the oh_modules listing that names it"
    );
    assert_eq!(
        diagnostics_of(&after, Path::new(PAGE)),
        Vec::<u32>::new(),
        "the package entry resolves from the published listings"
    );
    assert!(report.load.provider_reads() > 0, "{report:?}");
    assert_eq!(
        after.provider_reads(),
        0,
        "the ladder answered from the published listings (no file text was needed)"
    );
}

/// A deleted directory: the directory is withdrawn, the listing it held is
/// dropped, and every input the store published below it is withdrawn with it —
/// a deleted tree must not keep answering for the files it held.
#[test]
fn a_deleted_directory_event_withdraws_the_tree_the_store_published() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    assert!(before.file_input(Path::new(UNUSED)).is_some());
    assert!(before.project_inputs_complete());

    io.remove(UNUSED);
    io.remove(PAGES_DIR);
    io.clear_log();
    let reads_before = io.read_count();
    let report = host.apply_watched_changes(&[deleted(PAGES_DIR)]);
    assert_eq!(report.events, 1);
    assert_eq!(
        io.text_reads(),
        Vec::<PathBuf>::new(),
        "a deletion reads no file text"
    );
    assert_eq!(
        io.read_count() - reads_before,
        1,
        "only the parent listing is read"
    );
    assert_eq!(
        report.load.provider_reads(),
        1,
        "the report counts the one listing: {report:?}"
    );

    let after = host.snapshot();
    assert!(
        after.inputs().is_absent_dir(Path::new(PAGES_DIR)),
        "the deleted directory is published as an absent directory"
    );
    assert!(
        after.inputs().dir(Path::new(PAGES_DIR)).is_none(),
        "and the listing it held is dropped"
    );
    assert!(
        after.inputs().dir(Path::new(ETS_ROOT)).is_some(),
        "the parent listing is refreshed"
    );
    assert!(
        after.inputs().is_absent_file(Path::new(UNUSED)),
        "the file the deleted directory held is withdrawn with it"
    );
    assert!(after.file_input(Path::new(UNUSED)).is_none());
    assert!(
        !after.project_inputs_complete(),
        "an enumerated target went away"
    );
    assert_eq!(after.provider_reads(), 0, "answered from the store alone");

    assert!(before.inputs().dir(Path::new(PAGES_DIR)).is_some());
    assert!(before.file_input(Path::new(UNUSED)).is_some());
}

/// A descendant the same batch names in a **newer** event survives the
/// directory withdrawal: the deletion's sweep skips it, and its own event
/// publishes it.
#[test]
fn a_descendant_named_by_a_newer_event_survives_the_directory_withdrawal() {
    const SURVIVOR: &str = "/r1/watcher/entry/src/main/ets/survivor.ets";
    const SURVIVOR_TEXT: &str = "export const survivor = 1;\n";
    let io = fixture_io();
    io.add_file(SURVIVOR, SURVIVOR_TEXT);
    let mut host = preloaded_host(project(), io.clone());

    let report = host.apply_watched_changes(&[deleted(ETS_ROOT), created(SURVIVOR)]);

    let snapshot = host.snapshot();
    assert!(snapshot.inputs().is_absent_dir(Path::new(ETS_ROOT)));
    assert!(
        snapshot.text_for_path(Path::new(SURVIVOR)).is_some(),
        "the newer event published the descendant the deletion would have withdrawn"
    );
    assert!(!snapshot.inputs().is_absent_file(Path::new(SURVIVOR)));
    assert_eq!(report.paths, 2);
}

/// A **deleted-then-recreated directory with a child** in one batch: the
/// deletion stands for the directory, and the child's newer event publishes it
/// even though it is below the withdrawn directory.
///
/// Current behavior (`R1-WATCHER-ABSENT-FILE-VS-NEWER-LISTING`): the directory
/// was never listed before the batch, so the deletion takes the *narrow* claim
/// the docs describe ("an unknown deleted path is withdrawn as a file": it
/// cannot be probed), and the child's own read then publishes a **listing** for
/// the same path. The store ends up holding both records —
/// `is_absent_file(path) == true` from the deletion and a `Listed` answer from
/// the newer read — because `Inputs::dir_answer` consults `dirs` before
/// `absences` and the file absence does not withdraw a listing for its own
/// path. The user-visible answers are the ones the batch intends: the child is
/// reachable through the fresh listing.
#[test]
fn a_deleted_then_recreated_directory_keeps_its_newer_child() {
    const REBUILT: &str = "/r1/watcher/entry/src/main/ets/rebuilt";
    const REBUILT_MOD: &str = "/r1/watcher/entry/src/main/ets/rebuilt/mod.ets";
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    io.add_dir(REBUILT);
    io.add_file(REBUILT_MOD, "export const mod = 1;\n");

    host.apply_watched_changes(&[deleted(REBUILT), created(REBUILT_MOD)]);

    let snapshot = host.snapshot();
    assert!(
        snapshot.text_for_path(Path::new(REBUILT_MOD)).is_some(),
        "the child's newer event is not swept away by the directory deletion"
    );
    assert!(!snapshot.inputs().is_published_file(Path::new(REBUILT)));
    assert!(
        snapshot.inputs().is_absent_file(Path::new(REBUILT)),
        "the stale file absence survives alongside the newer listing"
    );
    assert_eq!(
        snapshot
            .inputs()
            .dir(Path::new(REBUILT))
            .map(|listing| listing.has_file("mod.ets")),
        Some(true),
        "and the newer listing answers the directory question"
    );
}

/// One notification, several kinds: the batch is applied as **one**
/// transaction and a path the client
/// named twice is decided by its **last** event in either direction — a
/// deletion followed by a creation reads the file, a creation followed by a
/// deletion withdraws it.
#[test]
fn a_mixed_batch_is_one_transaction_with_last_write_wins() {
    const EXTRA: &str = "/r1/watcher/entry/src/main/ets/extra.ets";
    const EXTRA_TEXT: &str = "export const extra = 1;\n";
    const HELPER_NEW_TEXT: &str = "export const helper = 2;\n";
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    assert_eq!(before.input_completeness().targets, 3);

    io.add_file(LATE, LATE_TEXT);
    io.add_file(EXTRA, EXTRA_TEXT);
    io.set_text(HELPER, HELPER_NEW_TEXT);
    io.remove(UNUSED);
    let report = host.apply_watched_changes(&[
        deleted(LATE),
        created(LATE),
        created(EXTRA),
        deleted(EXTRA),
        changed(HELPER),
        deleted(UNUSED),
    ]);
    assert_eq!(report.events, 6);
    assert_eq!(report.paths, 4, "two paths were named twice: {report:?}");
    assert!(!report.manifest);

    let after = host.snapshot();
    assert_eq!(
        after.revision,
        before.revision + 1,
        "one batch is one transaction: one revision"
    );
    assert_eq!(
        after.text_for_path(Path::new(LATE)).as_deref(),
        Some(LATE_TEXT),
        "the last event for LATE is its creation: the file is read and published"
    );
    assert!(
        after.inputs().is_absent_file(Path::new(EXTRA)),
        "the last event for EXTRA is its deletion: the file is withdrawn"
    );
    assert_eq!(
        after.text_for_path(Path::new(HELPER)).as_deref(),
        Some(HELPER_NEW_TEXT),
        "the changed file follows the disk"
    );
    assert!(after.inputs().is_absent_file(Path::new(UNUSED)));
    assert_eq!(
        diagnostics_of(&after, Path::new(PAGE)),
        Vec::<u32>::new(),
        "the created dependency resolves in the same snapshot the batch published"
    );
    assert!(!after.project_inputs_complete());

    // The old snapshot answers exactly as it did: the batch is invisible to it.
    assert!(before.text_for_path(Path::new(LATE)).is_none());
    assert!(before.text_for_path(Path::new(EXTRA)).is_none());
    assert_eq!(
        before.text_for_path(Path::new(HELPER)).as_deref(),
        Some(HELPER_TEXT)
    );
    assert!(before.file_input(Path::new(UNUSED)).is_some());
    assert_eq!(diagnostics_of(&before, Path::new(PAGE)), vec![4002]);
    assert!(before.project_inputs_complete());
    assert_eq!(before.provider_reads(), 0);
}

/// Read accounting: the batch pays every provider call it makes (the report's
/// own numbers are the provider's log), and every query on the snapshot it
/// published costs zero reads.
#[test]
fn the_batch_pays_its_reads_and_a_query_after_it_costs_none() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    io.add_file(LATE, LATE_TEXT);
    let reads_before = io.read_count();

    let report = host.apply_watched_changes(&[created(LATE)]);
    let paid = io.read_count() - reads_before;
    assert!(paid > 0, "the event read the file it was told about");
    assert_eq!(
        paid,
        report.load.provider_reads(),
        "the load report counts every provider call: {report:?}"
    );
    assert_eq!(report.load.files, 1, "one file was read: {report:?}");
    assert!(!report.load.truncated);
    assert!(report.load.failures.is_empty(), "{report:?}");

    let after = host.snapshot();
    assert_eq!(after.provider_reads(), 0);
    assert_eq!(diagnostics_of(&after, Path::new(PAGE)), Vec::<u32>::new());
    assert_eq!(
        after.text_for_path(Path::new(UNUSED)).as_deref(),
        Some(UNUSED_TEXT)
    );
    assert_eq!(
        after.provider_reads(),
        0,
        "the queries after the batch read nothing"
    );
    assert_eq!(io.read_count(), reads_before + paid);
}

/// An empty batch is not an observation: nothing is read, published or
/// invalidated.
#[test]
fn an_empty_batch_is_not_an_observation() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    let reads = io.read_count();

    let report = host.apply_watched_changes(&[]);
    assert_eq!(report.events, 0);
    assert_eq!(report.paths, 0);
    assert_eq!(report.revision, before.revision);
    assert!(report.complete);
    assert_eq!(host.revision(), before.revision);
    assert_eq!(io.read_count(), reads);
    assert_eq!(host.snapshot().provider_reads(), 0);
}

/// A batch that runs out of budget reports the truncation instead of a clean
/// answer, and never claims completeness.
#[test]
fn a_truncated_batch_reports_truncation() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, PAGE_TEXT).add_file(HELPER, HELPER_TEXT);
    let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io.clone())
        .with_load_budget(tight_budget());
    host.preload_project();
    io.add_file(LATE, LATE_TEXT);
    io.clear_log();

    let report = host.apply_watched_changes(&[created(LATE)]);

    assert!(report.load.truncated, "the budget cut the batch short");
    assert!(
        !report.complete,
        "and a truncated batch never claims completeness"
    );
}

// ------------------------------------------------------------ manifest reload

/// The build profile discovery reads, as a real file: project discovery goes
/// through `std::fs`, so a manifest fixture has to exist on disk even when the
/// sources are served by the recording provider.
fn write_build_profile(root: &Path, modules: &[&str]) {
    let modules: Vec<String> = modules
        .iter()
        .map(|name| {
            format!(
                "    {{ \"name\": \"{name}\", \"srcPath\": \"./{name}\", \"targets\": [{{ \"name\": \"default\" }}] }}"
            )
        })
        .collect();
    std::fs::write(
        root.join("build-profile.json5"),
        format!("{{\n  \"modules\": [\n{}\n  ]\n}}\n", modules.join(",\n")),
    )
    .expect("build profile");
}

/// A changed manifest is a project-identity change: the batch rediscovers the
/// project and re-enumerates it through the same atomic publication
/// `arkts/reloadProject` uses, so a module the profile now lists is in the
/// table before the batch returns — and the freshness claim is a fresh claim
/// about the new enumeration.
#[test]
fn a_manifest_event_rediscovers_the_project_in_the_same_batch() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    write_build_profile(&root, &["entry"]);
    let extra = root.join("feature/src/main/ets/extra.ets");
    // Discovery reads the module directory with `std::fs`, so both modules have
    // to exist on disk; their sources are served by the recording provider.
    std::fs::create_dir_all(root.join("entry/src/main/ets")).expect("entry source root");
    std::fs::create_dir_all(root.join("feature/src/main/ets")).expect("feature source root");
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(
        root.join("entry/src/main/ets/page.ets"),
        "export const page = 1;\n",
    );
    let mut host = AnalysisHost::with_loader_io(
        Arc::new(ProjectModel::discover_with_error(&root).expect("discover")),
        Arc::new(SdkModel::empty()),
        io.clone(),
    );
    host.preload_project();
    let before = host.snapshot();
    assert!(before.project_inputs_complete());
    assert_eq!(before.input_completeness().targets, 1);
    assert!(
        !before.known_paths().contains(&extra),
        "the module is not listed yet"
    );

    // The profile gains a second module, and that module's source is on disk.
    io.add_file(&extra, "export const extra = 1;\n");
    write_build_profile(&root, &["entry", "feature"]);
    let manifest = root.join("build-profile.json5");
    let reads_before = io.read_count();
    let report = host.apply_watched_changes(&[changed(&manifest.to_string_lossy())]);

    assert!(report.manifest, "{report:?}");
    assert_eq!(report.manifest_error, None, "{report:?}");
    assert!(
        report.load.provider_reads() > 0,
        "the reload read the project"
    );
    assert!(io.read_count() > reads_before);
    let after = host.snapshot();
    assert!(
        after.known_paths().contains(&extra),
        "the new module's source is a published input after the batch: {:?}",
        after.known_paths()
    );
    assert_eq!(
        after.input_completeness().targets,
        2,
        "the fresh enumeration counted both modules"
    );
    assert!(
        after.project_inputs_complete(),
        "and the claim is a claim about that enumeration"
    );
    assert_eq!(after.project_inputs_complete(), report.complete);
    assert!(
        after
            .project
            .modules
            .iter()
            .any(|module| module.name == "feature"),
        "the published project is the rediscovered one"
    );

    // The old snapshot keeps the old project, the old table and its own claim.
    assert_eq!(before.input_completeness().targets, 1);
    assert!(!before.known_paths().contains(&extra));
    assert_eq!(before.project.modules.len(), 1);
}

/// A manifest the server cannot read is reported instead of losing the project:
/// the old plan stays, and the batch's other events still apply.
#[test]
fn a_manifest_that_cannot_be_read_keeps_the_old_plan() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    write_build_profile(&root, &["entry"]);
    let page = root.join("entry/src/main/ets/page.ets");
    std::fs::create_dir_all(root.join("entry/src/main/ets")).expect("entry source root");
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(&page, "export const page = 1;\n");
    let mut host = AnalysisHost::with_loader_io(
        Arc::new(ProjectModel::discover_with_error(&root).expect("discover")),
        Arc::new(SdkModel::empty()),
        io.clone(),
    );
    host.preload_project();
    let before = host.snapshot();
    assert!(before.project_inputs_complete());

    let manifest = root.join("build-profile.json5");
    std::fs::remove_file(&manifest).expect("remove the manifest");
    io.remove(&page);
    let report = host.apply_watched_changes(&[
        deleted(&manifest.to_string_lossy()),
        deleted(&page.to_string_lossy()),
    ]);

    assert!(report.manifest);
    assert!(
        report.manifest_error.is_some(),
        "the failure is reported, not hidden: {report:?}"
    );
    let after = host.snapshot();
    assert!(
        after
            .project
            .modules
            .iter()
            .any(|module| module.name == "entry"),
        "the project the server already had stays"
    );
    assert!(
        after.inputs().is_absent_file(&page),
        "the batch's other events still apply"
    );
    assert!(
        !after.project_inputs_complete(),
        "the deleted target withdrew the claim"
    );
}

/// Manifest rediscovery reads the **real** filesystem through the discovery
/// layer, not the injected provider: with a hermetic (virtual) project root it
/// always fails. The batch still applies its other events and reports the
/// failure, and the old plan is kept.
#[test]
fn a_manifest_event_under_a_hermetic_provider_reports_a_discovery_failure() {
    let io = fixture_io();
    io.add_file(format!("{ROOT}/build-profile.json5"), "{ modules: [] }\n");
    let mut host = preloaded_host(project(), io.clone());

    let report = host.apply_watched_changes(&[changed(&format!("{ROOT}/build-profile.json5"))]);

    assert!(report.manifest);
    assert!(
        report
            .manifest_error
            .as_deref()
            .is_some_and(|error| error.contains("project root")),
        "discovery reads the real filesystem, not the injected provider: {:?}",
        report.manifest_error
    );
    assert!(
        host.snapshot().text_for_path(Path::new(PAGE)).is_some(),
        "the old plan is kept"
    );
}

// ------------------------------------------------------- the event route

/// The event route, end to end: one notification publishes the created file
/// (with its closure and the refreshed parent listing), the importer that had
/// no target resolves it, and the reads are the batch's own.
///
/// The preload's ladder probes the missing import target and publishes the
/// absence, so before the event the definition stays the import binding in the
/// importer. A snapshot is not an observation: only the notification may move
/// that answer, and it publishes one transaction — `SetFile(later.ets)` plus
/// the refreshed parent listing — withdrawing the enumeration claim with it,
/// because a source file the enumeration never saw is exactly what the table
/// was missing. The host-level twin,
/// `a_created_file_batch_publishes_the_file_and_withdraws_the_claim`, pins the
/// claim itself.
#[test]
fn a_created_file_event_publishes_the_file_and_withdraws_the_claim() {
    let fixture = protocol_fixture();
    let page = fixture.ets.join("page.ets");
    let later = fixture.ets.join("later.ets");
    let page_uri = path_to_uri(&page);
    let later_uri = path_to_uri(&later);
    let (client, handle) = start_initialized_server(&fixture, PROTOCOL_PAGE_TEXT);

    // Control: before the event the created file is invisible. The preload's
    // ladder probed it and published the absence, so the definition stays the
    // import binding in the importer.
    let before = definition_uri(&client, 2, &page_uri);
    assert_ne!(
        before.as_deref(),
        Some(later_uri.as_str()),
        "control: the file does not exist yet, so it cannot resolve"
    );

    std::fs::write(&later, PROTOCOL_LATE_TEXT).expect("write the new file");
    fixture.io.add_file(&later, PROTOCOL_LATE_TEXT);
    let reads_before = fixture.io.read_count();
    client
        .sender
        .send(watched_files(vec![event(
            &later,
            lsp_types::FileChangeType::CREATED,
        )]))
        .unwrap();

    assert_eq!(
        definition_uri(&client, 3, &page_uri).as_deref(),
        Some(later_uri.as_str()),
        "the created file's event must publish it, so its importer resolves it \
         (before the event the definition was {before:?})"
    );
    assert!(
        fixture.io.read_count() > reads_before,
        "the event is an observation: it pays the reads it performs"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

/// The negative control: with no event, nothing changes. A snapshot is not an
/// observation, so the preload's probed absence keeps answering and the
/// provider is never asked — this is the contract the event route must not
/// weaken (it may only add observations where an event actually arrives).
#[test]
fn without_an_event_a_created_file_stays_invisible() {
    let fixture = protocol_fixture();
    let page = fixture.ets.join("page.ets");
    let later = fixture.ets.join("later.ets");
    let page_uri = path_to_uri(&page);
    let later_uri = path_to_uri(&later);
    let (client, handle) = start_initialized_server(&fixture, PROTOCOL_PAGE_TEXT);

    std::fs::write(&later, PROTOCOL_LATE_TEXT).expect("write the new file");
    fixture.io.add_file(&later, PROTOCOL_LATE_TEXT);
    let reads_before = fixture.io.read_count();

    assert_ne!(
        definition_uri(&client, 2, &page_uri).as_deref(),
        Some(later_uri.as_str()),
        "no observation has seen the file, so it must stay invisible"
    );
    assert_eq!(
        fixture.io.read_count(),
        reads_before,
        "and no query may reach the provider to find it"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

// -------------------------------------------------------- protocol: the route

/// The dynamic registration: after the handshake the server asks the client to
/// watch the source extensions and every configuration extension
/// (`*.json`/`*.json5`), for creations, changes and deletions alike.
/// `.jsonc` is deliberately not watched: it belongs to the editor's built-in
/// JSONC support, not to this server.
/// The client's answer is a response the message loop ignores, so a refusal is
/// not fatal — the session keeps serving requests, and the notification is
/// accepted whether the registration succeeded or not.
#[test]
fn the_server_registers_the_watcher_after_the_handshake() {
    let fixture = protocol_fixture();
    let (client, handle) = server_for(&fixture);
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();

    let registration = receive_request(&client, "client/registerCapability");
    assert_eq!(
        registration.id,
        registration_id(),
        "the request id is reserved for this registration"
    );
    let params: lsp_types::RegistrationParams =
        serde_json::from_value(registration.params).expect("registration params");
    assert_eq!(params.registrations.len(), 1);
    let registration = &params.registrations[0];
    assert_eq!(registration.method, "workspace/didChangeWatchedFiles");
    assert_eq!(registration.id, "arkts-watched-files");
    let options: lsp_types::DidChangeWatchedFilesRegistrationOptions = serde_json::from_value(
        registration
            .register_options
            .clone()
            .expect("the registration carries its watchers"),
    )
    .expect("watcher options");
    let globs: Vec<String> = options
        .watchers
        .iter()
        .map(|watcher| match &watcher.glob_pattern {
            lsp_types::GlobPattern::String(glob) => glob.clone(),
            other => panic!("expected a plain glob, got {other:?}"),
        })
        .collect();
    assert_eq!(
        globs,
        vec!["**/*.ets", "**/*.ts", "**/*.js", "**/*.json", "**/*.json5",]
    );
    for watcher in &options.watchers {
        assert_eq!(
            watcher.kind.map(|kind| kind.bits()),
            Some(7),
            "creations, changes and deletions"
        );
    }
    assert!(
        globs.iter().any(|glob| glob == "**/*.json5"),
        "the HarmonyOS manifests (build-profile.json5, module.json5, oh-package.json5) \
         all live on the json5 extension"
    );
    assert!(
        globs.iter().any(|glob| glob == "**/*.json"),
        "the element/media/profile resource files live on the json extension, and \
         the configuration pipeline answers for them too"
    );
    assert!(
        !globs.iter().any(|glob| glob == "**/*.jsonc"),
        "`.jsonc` is the editor's built-in JSONC support, not a HarmonyOS \
         configuration extension to watch"
    );

    // Refusing the registration must not stop the session.
    client
        .sender
        .send(Message::Response(lsp_server::Response::new_err(
            registration_id(),
            lsp_server::ErrorCode::MethodNotFound as i32,
            "dynamic registration is not supported".to_string(),
        )))
        .unwrap();
    let page_uri = path_to_uri(&fixture.ets.join("page.ets"));
    client
        .sender
        .send(did_open(&page_uri, 1, PROTOCOL_PAGE_TEXT))
        .unwrap();
    assert!(
        definition_uri(&client, 2, &page_uri).is_some(),
        "the session is still alive after the client refused the registration"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

fn registration_id() -> RequestId {
    RequestId::from("arkts-watched-files-registration".to_string())
}

/// A client that does not advertise dynamic registration is never asked to
/// watch anything: the gate is closed by a missing capability, an explicit
/// `false`, and a capability object the server does not know. The session is
/// fully served either way.
#[test]
fn a_client_without_dynamic_registration_is_not_asked_to_watch() {
    fn without_the_capability() -> lsp_types::ClientCapabilities {
        lsp_types::ClientCapabilities::default()
    }
    fn explicitly_false() -> lsp_types::ClientCapabilities {
        let mut capabilities = watched_files_client_capabilities();
        capabilities
            .workspace
            .as_mut()
            .and_then(|workspace| workspace.did_change_watched_files.as_mut())
            .expect("the fixture advertises the capability")
            .dynamic_registration = Some(false);
        capabilities
    }
    fn unknown() -> lsp_types::ClientCapabilities {
        serde_json::from_value(serde_json::json!({
            "workspace": { "didChangeWatchedFiles": { "unknown": true } },
        }))
        .expect("unknown capabilities are ignored")
    }

    for capabilities in [without_the_capability(), explicitly_false(), unknown()] {
        let fixture = protocol_fixture();
        let (client, handle) = server_for(&fixture);
        client
            .sender
            .send(initialize_request_with_capabilities(
                &fixture.root,
                capabilities,
            ))
            .unwrap();
        receive_response(&client, 1);
        client.sender.send(initialized()).unwrap();

        assert!(
            try_receive_request(&client, "client/registerCapability").is_none(),
            "no registration may be sent when the client did not advertise dynamic registration"
        );

        let page_uri = path_to_uri(&fixture.ets.join("page.ets"));
        client
            .sender
            .send(did_open(&page_uri, 1, PROTOCOL_PAGE_TEXT))
            .unwrap();
        assert!(
            definition_uri(&client, 2, &page_uri).is_some(),
            "a closed gate does not stop the session"
        );

        shutdown(&client);
        join_server(handle).expect("clean exit");
    }
}

/// A refused registration degrades to "no watcher" with exactly one bounded
/// trace. The session keeps serving, and a duplicate refusal or a late success
/// is ignored — neither logs again nor resurrects the watcher.
#[test]
fn a_refused_registration_degrades_with_one_bounded_trace() {
    let fixture = protocol_fixture();
    let (client, handle) = start_initialized_server(&fixture, PROTOCOL_PAGE_TEXT);
    let registration = receive_request(&client, "client/registerCapability");
    assert_eq!(registration.id, registration_id());

    client
        .sender
        .send(Message::Response(lsp_server::Response::new_err(
            registration_id(),
            lsp_server::ErrorCode::MethodNotFound as i32,
            "dynamic registration is not supported".to_string(),
        )))
        .unwrap();
    let trace = receive_log_containing(&client, "the client refused client/registerCapability");
    assert!(
        trace.contains("dynamic registration is not supported"),
        "the trace carries the client's reason: {trace}"
    );

    // The next message the loop handles after the duplicates is the shutdown
    // request, so draining to its response counts every trace in between.
    client
        .sender
        .send(Message::Response(lsp_server::Response::new_err(
            registration_id(),
            lsp_server::ErrorCode::MethodNotFound as i32,
            "again".to_string(),
        )))
        .unwrap();
    client
        .sender
        .send(Message::Response(lsp_server::Response::new_ok(
            registration_id(),
            serde_json::Value::Null,
        )))
        .unwrap();
    client
        .sender
        .send(request(90, "shutdown", serde_json::Value::Null))
        .unwrap();
    let mut extra_refusal_traces = 0;
    loop {
        match receive_message(&client) {
            Message::Response(response) if response.id == RequestId::from(90) => break,
            Message::Notification(notification) if notification.method == "window/logMessage" => {
                let params: lsp_types::LogMessageParams =
                    serde_json::from_value(notification.params).expect("log params");
                if params.message.contains("the client refused") {
                    extra_refusal_traces += 1;
                }
            }
            _ => {}
        }
    }
    assert_eq!(
        extra_refusal_traces, 0,
        "a duplicate or late response must not log again"
    );
    client
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
    join_server(handle).expect("clean exit");
}

/// Shutdown and exit with the registration still unanswered: the session exits
/// cleanly, a response that arrives after shutdown is dropped, and no pending
/// registration is left behind. The unit twin of the retained-nothing half is
/// `WatcherRegistration::abandon` (server::watcher).
#[test]
fn shutdown_cleans_up_an_unanswered_registration() {
    let fixture = protocol_fixture();
    let (client, handle) = start_initialized_server(&fixture, PROTOCOL_PAGE_TEXT);
    let _registration = receive_request(&client, "client/registerCapability");

    client
        .sender
        .send(request(90, "shutdown", serde_json::Value::Null))
        .unwrap();
    receive_response(&client, 90);
    // A response after shutdown is not observed: the session is stopping and
    // the pending registration was already abandoned.
    client
        .sender
        .send(Message::Response(lsp_server::Response::new_ok(
            registration_id(),
            serde_json::Value::Null,
        )))
        .unwrap();
    client
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
    join_server(handle).expect("clean exit");
}

/// The negotiation reaches the wire: the initialize result declares UTF-16,
/// incremental open/change/close, and save with `includeText=false` — the
/// declaration the didSave handler's behavior supports (the handler
/// republishes its own overlay and reads no saved text;
/// `a_saved_open_document_publishes_its_text_as_the_input` pins the behavior).
#[test]
fn the_initialize_result_declares_utf16_incremental_sync_and_save() {
    let fixture = protocol_fixture();
    let (client, handle) = server_for(&fixture);
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    let result: lsp_types::InitializeResult =
        serde_json::from_value(receive_response(&client, 1)).expect("initialize result");
    // `initialize_finish` blocks until the client acknowledges, so acknowledge
    // before asking the session to stop.
    client.sender.send(initialized()).unwrap();

    let capabilities = result.capabilities;
    assert_eq!(
        capabilities.position_encoding,
        Some(lsp_types::PositionEncodingKind::UTF16),
        "UTF-16 is the default and the only supported encoding"
    );
    let sync = match capabilities.text_document_sync {
        Some(lsp_types::TextDocumentSyncCapability::Options(options)) => options,
        other => panic!("document sync must be advertised with options: {other:?}"),
    };
    assert_eq!(sync.open_close, Some(true));
    assert_eq!(
        sync.change,
        Some(lsp_types::TextDocumentSyncKind::INCREMENTAL)
    );
    assert_eq!(
        sync.save,
        Some(lsp_types::TextDocumentSyncSaveOptions::SaveOptions(
            lsp_types::SaveOptions {
                include_text: Some(false),
            }
        )),
        "didSave is handled and needs no saved text"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

/// A registration the client never answers must not block the message loop: the
/// server reads the answer only if one arrives, and it never waits.
#[test]
fn a_registration_the_client_never_answers_does_not_block_the_loop() {
    let fixture = protocol_fixture();
    let (client, handle) = start_initialized_server(&fixture, PROTOCOL_PAGE_TEXT);
    // The registration request is already in flight and stays unanswered.
    let page_uri = path_to_uri(&fixture.ets.join("page.ets"));
    assert!(
        definition_uri(&client, 2, &page_uri).is_some(),
        "a request is answered while the registration is still unanswered"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

/// An **unregistered** notification is still an observation: the events apply
/// whether or not the client answered the registration, and the effect is
/// visible to a later query.
///
/// The proof is a **deletion**, not a creation: a creation can be masked by a
/// gated request re-reading the file, while nothing but the notification can
/// withdraw a target the preload already resolved. The page is opened first and
/// its `./helper` import answers `helper.ets`; then the file is removed from the
/// disk and from the provider — so the deletion is real, and a gated request
/// that re-reads the project cannot resurrect it — and the still-unanswered
/// watcher sends `DELETED(helper.ets)`. The same caret must stop resolving to
/// it: the preload's published input is withdrawn, and a request that (if the
/// notification were dropped) would have answered from that published input now
/// fails closed.
///
/// OLD PREMISE: the file stayed on disk and the observation was a raw
/// `definition` on the frozen snapshot. `textDocument/definition` is now a
/// **gated** capability: a position-based request earns one bounded project load
/// first, so a disk that still held the file would be republished and mask the
/// event. Making the deletion real keeps the withdrawal attributable to the
/// notification, and the request path is otherwise unchanged.
#[test]
fn an_unregistered_watcher_notification_is_still_an_observation() {
    let fixture = protocol_fixture_with(PROTOCOL_HELPER_PAGE_TEXT);
    let page_uri = path_to_uri(&fixture.ets.join("page.ets"));
    let helper = fixture.ets.join("helper.ets");
    let helper_uri = path_to_uri(&helper);
    let (client, handle) = start_initialized_server(&fixture, PROTOCOL_HELPER_PAGE_TEXT);
    assert_eq!(
        definition_uri(&client, 2, &page_uri).as_deref(),
        Some(helper_uri.as_str()),
        "control: the preload resolves the import before the event"
    );

    std::fs::remove_file(&helper).expect("remove the file");
    fixture.io.remove(&helper);
    client
        .sender
        .send(watched_files(vec![event(
            &helper,
            lsp_types::FileChangeType::DELETED,
        )]))
        .unwrap();

    assert_ne!(
        definition_uri(&client, 3, &page_uri).as_deref(),
        Some(helper_uri.as_str()),
        "the unregistered deletion withdrew the resolved target, and a later \
         request did not resurrect it"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

/// The handshake **consumes** `initialized`: the registration only arrives after
/// the client sends it, and nothing else in the session depends on a loop arm
/// for that notification. `lsp-server`'s `initialize_finish` sends the
/// initialize response and then blocks until it sees the `initialized`
/// notification, so the server's own loop can never observe it.
#[test]
fn the_initialized_notification_is_consumed_by_the_handshake() {
    let fixture = protocol_fixture();
    let (client, handle) = server_for(&fixture);
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);

    assert!(
        try_receive_request(&client, "client/registerCapability").is_none(),
        "no registration before the client acknowledges initialize"
    );
    client.sender.send(initialized()).unwrap();
    assert!(
        try_receive_request(&client, "client/registerCapability").is_some(),
        "and the registration follows it"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

/// A `file:` URI with percent-encoded and non-ASCII characters names a real
/// workspace path: the event is decoded and the file it names is observed like
/// any other.
#[test]
fn a_percent_encoded_non_ascii_path_is_observed() {
    const TARGET_TEXT: &str = "export const café = 1;\n";
    let fixture = protocol_fixture_with(
        "import { café } from './café au lait';\nexport const total = café;\n",
    );
    let page = fixture.ets.join("page.ets");
    let target = fixture.ets.join("café au lait.ets");
    let page_uri = path_to_uri(&page);
    let target_uri = path_to_uri(&target);
    assert!(
        target_uri.contains("%C3%A9") && target_uri.contains("%20"),
        "the fixture URI is genuinely encoded: {target_uri}"
    );
    let (client, handle) = start_initialized_server(
        &fixture,
        "import { café } from './café au lait';\nexport const total = café;\n",
    );
    assert_ne!(
        definition_uri(&client, 2, &page_uri).as_deref(),
        Some(target_uri.as_str()),
        "control: the file does not exist before the event"
    );

    fixture.io.add_file(&target, TARGET_TEXT);
    client
        .sender
        .send(watched_files(vec![event(
            &target,
            lsp_types::FileChangeType::CREATED,
        )]))
        .unwrap();

    assert_eq!(
        definition_uri(&client, 3, &page_uri).as_deref(),
        Some(target_uri.as_str()),
        "the decoded path is the one the provider was asked for"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

/// A URI that is not a `file:` URI names no workspace path: the event is
/// dropped without a read, and the session keeps serving requests.
#[test]
fn an_event_for_a_non_file_uri_publishes_nothing() {
    let fixture = protocol_fixture();
    let page_uri = path_to_uri(&fixture.ets.join("page.ets"));
    let (client, handle) = start_initialized_server(&fixture, PROTOCOL_PAGE_TEXT);
    let reads_before = fixture.io.read_count();

    client
        .sender
        .send(watched_files(vec![lsp_types::FileEvent {
            uri: "untitled:Untitled-1".parse().expect("valid URI"),
            typ: lsp_types::FileChangeType::CREATED,
        }]))
        .unwrap();

    assert!(
        definition_uri(&client, 2, &page_uri).is_some(),
        "the session is still alive"
    );
    assert_eq!(
        fixture.io.read_count(),
        reads_before,
        "an event that names no workspace path reads nothing"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

/// `lsp_server` completes the handshake only when the client acknowledges the
/// initialize response with `initialized`, and it rejects anything else. A
/// notification sent in that window therefore ends the session with the reason
/// reported to this side — without a panic and, above all, without the event
/// having been read or published.
#[test]
fn an_event_before_initialized_does_not_fabricate_input() {
    let fixture = protocol_fixture();
    let later = fixture.ets.join("later.ets");
    let (client, handle) = server_for(&fixture);
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    let reads_before = fixture.io.read_count();

    std::fs::write(&later, PROTOCOL_LATE_TEXT).expect("write the new file");
    fixture.io.add_file(&later, PROTOCOL_LATE_TEXT);
    client
        .sender
        .send(watched_files(vec![event(
            &later,
            lsp_types::FileChangeType::CREATED,
        )]))
        .unwrap();

    let outcome = join_server(handle);
    assert!(
        outcome.is_err(),
        "the handshake was broken before `initialized`: {outcome:?}"
    );
    assert_eq!(
        fixture.io.read_count(),
        reads_before,
        "the event published nothing: no read, no fabricated input"
    );
}

/// After `shutdown` the loop stops serving: a request is answered
/// `InvalidRequest` and a notification is ignored, so a watcher event that
/// arrives in that window is neither read nor published.
#[test]
fn an_event_after_shutdown_does_not_fabricate_input() {
    let fixture = protocol_fixture();
    let later = fixture.ets.join("later.ets");
    let page_uri = path_to_uri(&fixture.ets.join("page.ets"));
    let (client, handle) = start_initialized_server(&fixture, PROTOCOL_PAGE_TEXT);

    client
        .sender
        .send(request(90, "shutdown", serde_json::Value::Null))
        .unwrap();
    receive_response(&client, 90);
    let reads_before = fixture.io.read_count();

    std::fs::write(&later, PROTOCOL_LATE_TEXT).expect("write the new file");
    fixture.io.add_file(&later, PROTOCOL_LATE_TEXT);
    client
        .sender
        .send(watched_files(vec![event(
            &later,
            lsp_types::FileChangeType::CREATED,
        )]))
        .unwrap();
    client
        .sender
        .send(definition_request(91, &page_uri, PROTOCOL_BINDING_USE))
        .unwrap();
    assert_eq!(
        receive_error(&client, 91).code,
        lsp_server::ErrorCode::InvalidRequest as i32,
        "the shutdown gate still answers requests, in order after the event"
    );
    assert_eq!(
        fixture.io.read_count(),
        reads_before,
        "the event after shutdown published nothing"
    );

    client
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
    join_server(handle).expect("clean exit");
}

/// A `textDocument/diagnostic` pull for the open importer, as its codes.
fn diagnostic_codes(connection: &Connection, id: i32, uri: &str) -> Vec<i64> {
    connection
        .sender
        .send(request(
            id,
            "textDocument/diagnostic",
            lsp_types::DocumentDiagnosticParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri.parse().expect("valid URI"),
                },
                identifier: Some("arkts".to_string()),
                previous_result_id: None,
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        ))
        .unwrap();
    let result: lsp_types::DocumentDiagnosticReportResult =
        serde_json::from_value(receive_response(connection, id)).unwrap();
    let lsp_types::DocumentDiagnosticReportResult::Report(report) = result else {
        panic!("expected a report, got {result:?}");
    };
    let lsp_types::DocumentDiagnosticReport::Full(full) = report else {
        panic!("expected a full report, got {report:?}");
    };
    full.full_document_diagnostic_report
        .items
        .into_iter()
        .filter_map(|item| {
            item.code.and_then(|code| match code {
                lsp_types::NumberOrString::Number(number) => Some(i64::from(number)),
                lsp_types::NumberOrString::String(_) => None,
            })
        })
        .collect()
}

/// The deleted-file half end to end: a deletion reported through the protocol
/// reaches the open importer's diagnostics as 4002, the event pays the reads it
/// performs, and the pull that follows costs none.
#[test]
fn a_deleted_file_event_reaches_the_open_importer_through_the_protocol() {
    let fixture = protocol_fixture_with(PROTOCOL_HELPER_PAGE_TEXT);
    let helper = fixture.ets.join("helper.ets");
    let page_uri = path_to_uri(&fixture.ets.join("page.ets"));
    let (client, handle) = start_initialized_server(&fixture, PROTOCOL_HELPER_PAGE_TEXT);
    assert_eq!(
        diagnostic_codes(&client, 2, &page_uri),
        Vec::<i64>::new(),
        "the import resolves before the deletion"
    );
    let reads_before = fixture.io.read_count();

    std::fs::remove_file(&helper).expect("remove the file");
    fixture.io.remove(&helper);
    client
        .sender
        .send(watched_files(vec![event(
            &helper,
            lsp_types::FileChangeType::DELETED,
        )]))
        .unwrap();

    // The message loop is sequential, so this pull is handled after the event:
    // its answer is the outcome, and the reads it makes (if any) are its own.
    assert_eq!(
        diagnostic_codes(&client, 3, &page_uri),
        vec![4002],
        "the resolution stage reports the file the event withdrew"
    );
    let after_event = fixture.io.read_count();
    assert!(
        after_event > reads_before,
        "the deletion was observed: the event and the pull made reads"
    );
    assert_eq!(
        diagnostic_codes(&client, 4, &page_uri),
        vec![4002],
        "the answer is stable on the published snapshot"
    );
    assert_eq!(
        fixture.io.read_count(),
        after_event,
        "the pull after the batch read nothing"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

/// A manifest change through the protocol: the profile now lists a second
/// module, and the event's batch enumerates it — the file nothing imports is in
/// the published table afterwards, which only a fresh project enumeration can
/// do.
#[test]
fn a_manifest_event_reloads_the_project_through_the_protocol() {
    let fixture = protocol_fixture();
    let profile = fixture.root.join("build-profile.json5");
    let feature_ets = fixture.root.join("feature/src/main/ets");
    let feature_page = feature_ets.join("page.ets");
    let feature_extra = feature_ets.join("extra.ets");
    std::fs::create_dir_all(&feature_ets).expect("feature source root");
    let (client, handle) = start_initialized_server(&fixture, PROTOCOL_PAGE_TEXT);
    assert!(
        !fixture.io.text_reads().contains(&feature_extra),
        "the module is not in the plan before the event"
    );
    std::fs::write(
        &profile,
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] },\n    { \"name\": \"feature\", \"srcPath\": \"./feature\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n",
    )
    .expect("build profile");
    fixture.io.add_file(
        &feature_page,
        "import { extra } from './extra';\nexport const total = extra;\n",
    );
    fixture
        .io
        .add_file(&feature_extra, "export const extra = 1;\n");
    let reads_before = fixture.io.read_count();
    client
        .sender
        .send(watched_files(vec![event(
            &profile,
            lsp_types::FileChangeType::CHANGED,
        )]))
        .unwrap();

    // Synchronise on the message loop (a definition into the already-open
    // entry page resolves from its published inputs and reads nothing), then
    // look at what the batch read.
    let entry_page_uri = path_to_uri(&fixture.ets.join("page.ets"));
    assert!(definition_uri(&client, 2, &entry_page_uri).is_some());
    assert!(
        fixture.io.read_count() > reads_before,
        "the batch rediscovered and re-enumerated the project"
    );
    assert!(
        fixture.io.text_reads().contains(&feature_extra),
        "the new module's source is enumerated and read: {:?}",
        fixture.io.text_reads()
    );

    // The fresh plan reaches queries: a definition from the new module's page
    // resolves inside the new module.
    let feature_uri = path_to_uri(&feature_page);
    client
        .sender
        .send(did_open(
            &feature_uri,
            1,
            "import { extra } from './extra';\nexport const total = extra;\n",
        ))
        .unwrap();
    let reads_after_open = fixture.io.read_count();
    client
        .sender
        .send(definition_request(3, &feature_uri, PROTOCOL_BINDING_USE))
        .unwrap();
    let result: Option<lsp_types::GotoDefinitionResponse> =
        serde_json::from_value(receive_response(&client, 3)).unwrap();
    let lsp_types::GotoDefinitionResponse::Array(mut locations) =
        result.expect("the definition resolves into the new module")
    else {
        panic!("expected the Location array shape");
    };
    assert_eq!(locations.len(), 1, "exactly one location: {locations:?}");
    let location = locations.pop().expect("one location");
    assert_eq!(location.uri, uri_of(&feature_extra));
    assert_eq!(
        fixture.io.read_count(),
        reads_after_open,
        "the query answered from the reloaded inputs"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

// ------------------------------------------- unprobed paths and the manifest

/// A deleted source file **nothing imports**: the preload enumerated it, so its
/// text is a published input, but no import ever probes it. The deletion event
/// is its observation: the snapshot after the batch answers neither its path
/// nor its text, the old snapshot keeps both, and the store's text-byte account
/// drops the withdrawn slot.
#[test]
fn a_deleted_unimported_source_file_is_withdrawn_by_its_event() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    assert!(before.file_input(Path::new(UNUSED)).is_some());
    assert_eq!(
        before.text_for_path(Path::new(UNUSED)).as_deref(),
        Some(UNUSED_TEXT)
    );
    let before_bytes = before.inputs().stats().text_bytes;

    io.remove(UNUSED);
    io.clear_log();
    let report = host.apply_watched_changes(&[deleted(UNUSED)]);

    assert_eq!(report.events, 1);
    assert_eq!(report.paths, 1);
    assert_eq!(
        report.reclaimed, 0,
        "the event withdrew it; no enumeration took part"
    );
    assert_eq!(
        io.text_reads(),
        Vec::<PathBuf>::new(),
        "a deletion reads no file text"
    );
    let after = host.snapshot();
    assert!(
        after.file_input(Path::new(UNUSED)).is_none(),
        "the snapshot no longer holds the unimported file"
    );
    assert!(
        after.inputs().is_absent_file(Path::new(UNUSED)),
        "the deletion is an explicit observation, not a probe"
    );
    assert_eq!(after.text_for_path(Path::new(UNUSED)), None);
    assert!(
        !after.known_paths().contains(&PathBuf::from(UNUSED)),
        "and the path is not in the known-path list"
    );
    assert_eq!(
        after.inputs().stats().text_bytes,
        before_bytes - UNUSED_TEXT.len(),
        "the withdrawn slot's bytes leave the store's account"
    );

    // The generation boundary is real: the old snapshot keeps the text and its
    // own completeness value.
    assert!(before.file_input(Path::new(UNUSED)).is_some());
    assert_eq!(
        before.text_for_path(Path::new(UNUSED)).as_deref(),
        Some(UNUSED_TEXT)
    );
    assert!(before.project_inputs_complete());
}

/// A deleted path that was **never published** is a boundary case of the same
/// rule: the event publishes the absence (that is the observation) and never
/// fabricates a text input or a read, so a deletion the store had no record of
/// cannot resurrect the path through a later probe.
#[test]
fn a_deleted_path_the_store_never_published_is_recorded_as_absent() {
    const NEVER: &str = "/r1/watcher/entry/src/main/ets/never.ets";
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    assert!(host.snapshot().text_for_path(Path::new(NEVER)).is_none());

    io.clear_log();
    let report = host.apply_watched_changes(&[deleted(NEVER)]);

    assert_eq!(report.reclaimed, 0);
    assert_eq!(io.text_reads(), Vec::<PathBuf>::new());
    let after = host.snapshot();
    assert!(after.inputs().is_absent_file(Path::new(NEVER)));
    assert!(after.file_input(Path::new(NEVER)).is_none());
    assert!(after.text_for_path(Path::new(NEVER)).is_none());
}

/// A rename reported as `[Deleted(old), Created(new)]` in one batch moves the
/// path without re-enumerating the project: the old path is absent and
/// unqueryable, the new path is published with the closure its text spells, and
/// the batch's reads are exactly those two observations.
#[test]
fn a_rename_moves_the_path_without_re_enumerating_the_project() {
    const OLD: &str = UNUSED;
    const NEW: &str = "/r1/watcher/entry/src/main/ets/pages/renamed.ets";
    const NEW_TEXT: &str = "import { helper } from '../helper';\nexport const renamed = helper;\n";
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    assert!(before.file_input(Path::new(OLD)).is_some());

    io.remove(OLD);
    io.add_file(NEW, NEW_TEXT);
    io.clear_log();
    let report = host.apply_watched_changes(&[deleted(OLD), created(NEW)]);

    assert!(!report.manifest, "a source rename is not a manifest event");
    assert_eq!(report.paths, 2);
    assert_eq!(report.reclaimed, 0);
    assert_eq!(
        io.text_reads(),
        vec![PathBuf::from(NEW), PathBuf::from(HELPER)],
        "the created text and the dependency it spells, nothing else"
    );
    assert!(
        report.load.provider_reads() < 10,
        "no whole-project re-enumeration: {report:?}"
    );

    let after = host.snapshot();
    assert!(
        after.file_input(Path::new(OLD)).is_none(),
        "the old path is withdrawn"
    );
    assert_eq!(after.text_for_path(Path::new(OLD)), None);
    assert!(!after.known_paths().contains(&PathBuf::from(OLD)));
    assert_eq!(
        after.text_for_path(Path::new(NEW)).as_deref(),
        Some(NEW_TEXT),
        "the new path is queryable"
    );
    assert!(after.known_paths().contains(&PathBuf::from(NEW)));

    // Both generations keep their own answer.
    assert!(before.file_input(Path::new(OLD)).is_some());
    assert!(before.text_for_path(Path::new(NEW)).is_none());
}

/// The old generation's text is released once the last snapshot that held it
/// is dropped: the store's withdrawal is what removes its own reference, and a
/// `Weak` to the text keeps observing it until the client snapshot (and the
/// provider's copy) are gone.
#[test]
fn a_withdrawn_text_is_released_when_its_last_snapshot_is_dropped() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let before = host.snapshot();
    let held = before
        .text_for_path(Path::new(UNUSED))
        .expect("the preload published the text");
    let released = Arc::downgrade(&held);
    drop(held);

    io.remove(UNUSED);
    host.apply_watched_changes(&[deleted(UNUSED)]);
    let after = host.snapshot();
    assert_eq!(after.text_for_path(Path::new(UNUSED)), None);
    assert!(
        released.upgrade().is_some(),
        "the snapshot captured before the batch still holds the generation"
    );

    // That snapshot is the last reference: the store dropped its slot in the
    // batch and the provider had already given its copy up, so dropping the
    // snapshot is the reference count reaching zero.
    drop(before);
    assert!(
        released.upgrade().is_none(),
        "the withdrawn generation is released once no snapshot references it"
    );
    drop(after);
    drop(host);
    drop(io);
}

/// A manifest change that leaves every source-root directory where it was is an
/// **incremental** identity update: the project is rediscovered, the published
/// inputs are re-bound to the new plan and the configuration surface is
/// rebuilt, but the batch reads nothing and the last enumeration's claim stays
#[test]
fn a_manifest_change_that_keeps_the_source_roots_does_not_re_enumerate() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    write_build_profile(&root, &["entry"]);
    std::fs::create_dir_all(root.join("entry/src/main/ets")).expect("entry source root");
    let page = root.join("entry/src/main/ets/page.ets");
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(&page, "export const page = 1;\n");
    let mut host = AnalysisHost::with_loader_io(
        Arc::new(ProjectModel::discover_with_error(&root).expect("discover")),
        Arc::new(SdkModel::empty()),
        io.clone(),
    );
    host.preload_project();
    let before = host.snapshot();
    assert!(before.project_inputs_complete());
    assert!(before.project.products.is_empty());

    // A product list move is a project-model change that does not move any
    // source root: the plan re-binds, the enumeration is still the truth.
    let profile = root.join("build-profile.json5");
    std::fs::write(
        &profile,
        "{\n  \"app\": { \"products\": [ { \"name\": \"default\" }, { \"name\": \"tablet\" } ] },\n  \"modules\": [ { \"name\": \"entry\", \"srcPath\": \"./entry\" } ]\n}\n",
    )
    .expect("build profile");
    io.clear_log();
    let report = host.apply_watched_changes(&[changed(&profile.to_string_lossy())]);

    assert!(report.manifest);
    assert_eq!(report.manifest_error, None, "{report:?}");
    assert_eq!(
        report.load.provider_files, 1,
        "only the event's own probe, no source re-read: {report:?}"
    );
    assert!(
        !io.text_reads().contains(&page),
        "no source file was read again: {:?}",
        io.text_reads()
    );
    assert_eq!(report.reclaimed, 0);
    assert!(
        report.complete,
        "the last enumeration still describes the same target set"
    );

    let after = host.snapshot();
    assert_eq!(
        after.input_completeness().targets,
        1,
        "the target set did not move, so nothing was enumerated again"
    );
    assert!(
        after
            .project
            .products
            .iter()
            .any(|product| product.name == "tablet"),
        "the rediscovered project is published"
    );
    assert!(after.project_inputs_complete());
    assert_eq!(
        after.text_for_path(&page).as_deref(),
        Some("export const page = 1;\n")
    );
    // The old generation keeps the old project model.
    assert!(before.project.products.is_empty());
}

/// A manifest change that **moves** the source-root plan re-enumerates, and the
/// complete walk is also the proof for the unprobed file that disappeared: a
/// published source input below a current root that the enumeration did not
/// find is withdrawn in the same atomic batch, while the new module's sources
/// are published.
#[test]
fn a_manifest_that_moves_the_source_roots_reclaims_an_unprobed_deleted_file() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    write_build_profile(&root, &["entry"]);
    std::fs::create_dir_all(root.join("entry/src/main/ets")).expect("entry source root");
    std::fs::create_dir_all(root.join("feature/src/main/ets")).expect("feature source root");
    let page = root.join("entry/src/main/ets/page.ets");
    let unused = root.join("entry/src/main/ets/unused.ets");
    let feature_page = root.join("feature/src/main/ets/page.ets");
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(&page, "export const page = 1;\n")
        .add_file(&unused, "export const unused = 1;\n");
    let mut host = AnalysisHost::with_loader_io(
        Arc::new(ProjectModel::discover_with_error(&root).expect("discover")),
        Arc::new(SdkModel::empty()),
        io.clone(),
    );
    host.preload_project();
    let before = host.snapshot();
    assert!(before.file_input(&unused).is_some());
    assert!(before.project_inputs_complete());

    // The file disappears without an event, and the plan gains a second module:
    // the enumeration that follows is the proof for both observations.
    io.remove(&unused);
    io.add_file(&feature_page, "export const feature = 1;\n");
    write_build_profile(&root, &["entry", "feature"]);
    let profile = root.join("build-profile.json5");
    let report = host.apply_watched_changes(&[changed(&profile.to_string_lossy())]);

    assert!(report.manifest);
    assert_eq!(report.manifest_error, None, "{report:?}");
    assert_eq!(
        report.reclaimed, 1,
        "the complete enumeration withdrew the file it did not find: {report:?}"
    );
    let after = host.snapshot();
    assert!(after.file_input(&unused).is_none());
    assert!(after.inputs().is_absent_file(&unused));
    assert_eq!(after.text_for_path(&unused), None);
    assert!(after.file_input(&feature_page).is_some());
    assert!(
        after.project_inputs_complete(),
        "the new plan's enumeration is complete: {:?}",
        after.input_completeness()
    );
    assert!(before.file_input(&unused).is_some(), "old generation kept");
}

/// A watcher batch that lands **while a stepped build is in flight** publishes a
/// file the build's enumeration never saw — here [`LATE`], which the open page
/// already imports, so the build's own closure recorded it absent. The terminal
/// step must keep the event's file, withdraw that older absence record and keep
/// the newer listing: a build publication is not an observation that may
/// overwrite or withdraw a newer one.
#[test]
fn a_created_event_during_a_stepped_build_survives_the_terminal_publication() {
    let io = fixture_io();
    let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io.clone())
        .with_step_budget(BatchBudget {
            files: 1,
            dirs: 32,
            bytes: BatchBudget::default().bytes,
        });
    host.preload_project();
    assert!(host.snapshot().inputs().is_absent_file(Path::new(LATE)));

    host.begin_project_build();
    assert!(
        matches!(host.step_project_build(), ProjectBuildStep::Suspended),
        "the tiny step budget suspends the build after its first bounded batch"
    );
    io.add_file(LATE, LATE_TEXT);
    let report = host.apply_watched_changes(&[created(LATE)]);
    assert_eq!(report.reclaimed, 0);
    assert_eq!(
        host.snapshot().text_for_path(Path::new(LATE)).as_deref(),
        Some(LATE_TEXT),
        "the event published the file before the build settled"
    );

    host.run_project_build();
    let after = host.snapshot();
    assert_eq!(
        after.text_for_path(Path::new(LATE)).as_deref(),
        Some(LATE_TEXT),
        "the event's file survived the build's terminal step"
    );
    assert!(after.file_input(Path::new(LATE)).is_some());
    assert!(
        !after.inputs().is_absent_file(Path::new(LATE)),
        "the build's older absence record did not outrank the event"
    );
    assert!(
        after
            .inputs()
            .dir(Path::new(ETS_ROOT))
            .expect("the batch published the parent listing")
            .has_file("late.ets"),
        "the newer listing survived the build's stale one"
    );
    assert!(
        arkts_lsp::base_db::InputView::is_file(after.inputs(), Path::new(LATE)),
        "a listing-based existence probe answers from the event's input"
    );
}

/// An enumeration the **total budget cut** is not evidence of absence: a plan
/// move whose re-enumeration is truncated must leave the unprobed file it never
/// reached alone — no withdraw, no absence record, `reclaimed == 0` (
#[test]
fn a_truncated_manifest_reenumeration_does_not_reclaim() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    write_build_profile(&root, &["entry"]);
    std::fs::create_dir_all(root.join("entry/src/main/ets")).expect("entry source root");
    std::fs::create_dir_all(root.join("feature/src/main/ets")).expect("feature source root");
    let page = root.join("entry/src/main/ets/page.ets");
    let unused = root.join("entry/src/main/ets/unused.ets");
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(&page, "export const page = 1;\n")
        .add_file(&unused, "export const unused = 1;\n");
    // The feature module's sources need more reads than the total budget has, so
    // the plan-moving re-enumeration is cut short.
    for index in 0..10 {
        io.add_file(
            root.join(format!("feature/src/main/ets/f{index}.ets")),
            format!("export const f{index} = {index};\n"),
        );
    }
    let budget = LoadBudget {
        max_files: 8,
        max_dirs: 64,
        max_rounds: 8,
        ..LoadBudget::default()
    };
    let mut host = AnalysisHost::with_loader_io(
        Arc::new(ProjectModel::discover_with_error(&root).expect("discover")),
        Arc::new(SdkModel::empty()),
        io.clone(),
    )
    .with_load_budget(budget);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty() && !load.report.truncated,
        "the preload fits the budget: {load:?}"
    );
    assert!(load.targets.iter().any(|path| path == &unused));

    io.remove(&unused);
    write_build_profile(&root, &["entry", "feature"]);
    let profile = root.join("build-profile.json5");
    let report = host.apply_watched_changes(&[changed(&profile.to_string_lossy())]);

    assert!(report.manifest);
    assert!(report.load.truncated, "the walk was cut: {report:?}");
    assert_eq!(report.reclaimed, 0, "a cut walk reclaims nothing");
    assert!(!report.complete);
    let after = host.snapshot();
    assert!(
        after.file_input(&unused).is_some(),
        "the file the cut walk did not reach keeps its published input"
    );
    assert!(!after.inputs().is_absent_file(&unused));
}

/// A re-enumeration with a **failed read** is not evidence either: the failure
/// says a target could not be observed, so the batch must not withdraw the
/// unprobed file it also did not find — `reclaimed == 0`, no absence record
#[test]
fn a_failed_manifest_reenumeration_does_not_reclaim() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    write_build_profile(&root, &["entry"]);
    std::fs::create_dir_all(root.join("entry/src/main/ets")).expect("entry source root");
    std::fs::create_dir_all(root.join("feature/src/main/ets")).expect("feature source root");
    let page = root.join("entry/src/main/ets/page.ets");
    let unused = root.join("entry/src/main/ets/unused.ets");
    let feature_page = root.join("feature/src/main/ets/page.ets");
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(&page, "export const page = 1;\n")
        .add_file(&unused, "export const unused = 1;\n");
    let mut host = AnalysisHost::with_loader_io(
        Arc::new(ProjectModel::discover_with_error(&root).expect("discover")),
        Arc::new(SdkModel::empty()),
        io.clone(),
    );
    host.preload_project();
    assert!(host.snapshot().file_input(&unused).is_some());

    io.remove(&unused);
    io.add_file(&feature_page, "export const feature = 1;\n");
    io.fail(&page, "transient read failure");
    write_build_profile(&root, &["entry", "feature"]);
    let profile = root.join("build-profile.json5");
    let report = host.apply_watched_changes(&[changed(&profile.to_string_lossy())]);

    assert!(report.manifest);
    assert!(
        !report.load.failures.is_empty(),
        "the walk lost a read: {report:?}"
    );
    assert_eq!(report.reclaimed, 0, "a failed walk reclaims nothing");
    assert!(!report.complete);
    let after = host.snapshot();
    assert!(
        after.file_input(&unused).is_some(),
        "the unobserved file keeps its published input"
    );
    assert!(!after.inputs().is_absent_file(&unused));
}

// ------------------------------------------------- the bounded watcher policy

/// A server over `fixture` whose watcher policy is injected.
///
/// A hermetic test reaches the pending-path cap and the flush budget with a
/// handful of events instead of thousands; the production defaults are the
/// batcher unit tests' subject, and the message-loop wiring is the same.
fn server_for_with_policy(
    fixture: &ProtocolFixture,
    policy: WatchPolicy,
) -> (Connection, JoinHandle<anyhow::Result<()>>) {
    let (server, client) = Connection::memory();
    let config = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    );
    let io: Arc<dyn LoaderIo> = fixture.io.clone();
    let handle = std::thread::spawn(move || {
        arkts_lsp::server::run_connection_with_io_and_policy(server, config, io, policy)
    });
    (client, handle)
}

/// A policy whose debounce is long enough that no wall-clock deadline can fire
/// during a test: only the hard-cap, barrier and session-window rules can,
/// which keeps the test deterministic and sleep-free.
///
/// The session ledger is the production default, so the cap-sized storm test
/// below degrades for its own reason.
fn storm_policy(max_pending_paths: usize, max_full_flushes: usize) -> WatchPolicy {
    WatchPolicy {
        debounce_ms: 60_000,
        max_pending_paths,
        max_full_flushes,
        max_session_windows: WatchPolicy::DEFAULT_MAX_SESSION_WINDOWS,
    }
}

/// [`storm_policy`] with an explicit session window ledger, for the paced
/// session: with no deadline able to fire and a cap far above the paced paths,
/// one barrier message buys exactly one window.
fn session_policy(max_session_windows: usize) -> WatchPolicy {
    WatchPolicy {
        max_session_windows,
        ..storm_policy(64, 4)
    }
}

/// One barrier message: a benign `$/cancelRequest` that cancels nothing, sent
/// only so the message loop releases the pending window
/// (`WatchFlushTrigger::Barrier`) before the next notification.
fn barrier() -> Message {
    notify("$/cancelRequest", serde_json::json!({ "id": 999_999 }))
}

/// A `workspace/didChangeWatchedFiles` notification naming `count` distinct
/// source paths under `root/storm`, none of which exist on disk.
fn storm_notification(root: &Path, offset: usize, count: usize) -> Message {
    watched_files(
        (0..count)
            .map(|index| {
                let path = root
                    .join("storm")
                    .join(format!("f{:05}.ets", offset + index));
                event(&path, lsp_types::FileChangeType::CHANGED)
            })
            .collect(),
    )
}

/// The client capability the diagnostic-refresh route reads.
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

/// The first `window/logMessage` whose text contains `needle`, answering every
/// `workspace/diagnostic/refresh` request met on the way and returning how many
/// were answered.
///
/// The degradation transition publishes its input commit just before its trace,
/// so the refresh this helper meets belongs to that transition; answering it
/// leaves the refresh scheduler free for the next commit.
fn receive_log_answering_refreshes(connection: &Connection, needle: &str) -> (String, usize) {
    let mut refreshes = 0usize;
    loop {
        match receive_message(connection) {
            Message::Request(request) if request.method == "workspace/diagnostic/refresh" => {
                connection
                    .sender
                    .send(Message::Response(Response::new_ok(
                        request.id,
                        serde_json::Value::Null,
                    )))
                    .unwrap();
                refreshes += 1;
            }
            Message::Notification(notification) if notification.method == "window/logMessage" => {
                let params: lsp_types::LogMessageParams =
                    serde_json::from_value(notification.params).expect("log params");
                if params.message.contains(needle) {
                    return (params.message, refreshes);
                }
            }
            _ => {}
        }
    }
}

/// The response to `id`, answering every `workspace/diagnostic/refresh` request
/// met on the way and returning how many were answered.
fn receive_response_answering_refreshes(
    connection: &Connection,
    id: i32,
) -> (serde_json::Value, usize) {
    let mut refreshes = 0usize;
    loop {
        match receive_message(connection) {
            Message::Request(request) if request.method == "workspace/diagnostic/refresh" => {
                connection
                    .sender
                    .send(Message::Response(Response::new_ok(
                        request.id,
                        serde_json::Value::Null,
                    )))
                    .unwrap();
                refreshes += 1;
            }
            Message::Response(response) if response.id == RequestId::from(id) => {
                let value = match response.response_result {
                    Ok(value) => value,
                    Err(error) => {
                        serde_json::to_value(error).expect("the error response serialises")
                    }
                };
                return (value, refreshes);
            }
            _ => {}
        }
    }
}

/// Wait for the next `workspace/diagnostic/refresh` request and answer it.
///
/// The reload build is advanced by the loop's own tick, so this waits on that
/// progress rather than manufacturing client traffic that would itself flush
/// the watcher policy.
fn receive_refresh_answering(connection: &Connection) {
    loop {
        if let Message::Request(request) = receive_message(connection)
            && request.method == "workspace/diagnostic/refresh"
        {
            connection
                .sender
                .send(Message::Response(Response::new_ok(
                    request.id,
                    serde_json::Value::Null,
                )))
                .unwrap();
            return;
        }
    }
}

/// The first `window/logMessage` whose text contains `needle`.
fn receive_log_containing(connection: &Connection, needle: &str) -> String {
    loop {
        match receive_message(connection) {
            Message::Notification(notification) if notification.method == "window/logMessage" => {
                let params: lsp_types::LogMessageParams =
                    serde_json::from_value(notification.params).expect("log params");
                if params.message.contains(needle) {
                    return params.message;
                }
            }
            _ => {}
        }
    }
}

/// Bring a policy-injected server to the acknowledged handshake.
fn initialize_policy_server(
    fixture: &ProtocolFixture,
    policy: WatchPolicy,
) -> (Connection, JoinHandle<anyhow::Result<()>>) {
    let (client, handle) = server_for_with_policy(fixture, policy);
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();
    (client, handle)
}

/// A storm spends the policy's cap-sized flush budget, degrades exactly once —
/// one bounded trace, the project marked incomplete — and a successful
/// `workspace/executeCommand` reload command is the recovery: the policy resets
/// and the project is complete again.
///
/// The five-path cap and the one-flush budget are the injected policy, so the
/// storm is ten events and the test never waits on a wall clock.
#[test]
fn a_watcher_storm_degrades_once_and_a_reload_command_recovers() {
    let fixture = protocol_fixture_with(PROTOCOL_HELPER_PAGE_TEXT);
    let (client, handle) = initialize_policy_server(&fixture, storm_policy(4, 1));

    // Five distinct paths fill the cap and force one full flush; five more
    // overflow a spent budget and degrade the policy.
    client
        .sender
        .send(storm_notification(&fixture.root, 0, 5))
        .unwrap();
    client
        .sender
        .send(storm_notification(&fixture.root, 5, 5))
        .unwrap();
    let trace = receive_log_containing(&client, "watched-file policy degraded");
    assert!(
        trace.contains("arkts.reloadProject"),
        "the one trace names the recovery: {trace}"
    );

    // The standard recovery entry point re-observes the project and clears the
    // mark; the URI names the workspace the command's owner resolves to.
    let workspace_uri = uri_of(&fixture.root);
    client
        .sender
        .send(request(
            91,
            lsp_commands::EXECUTE_COMMAND_METHOD,
            serde_json::json!({
                "command": lsp_commands::RELOAD_PROJECT,
                "arguments": [{ "uri": workspace_uri.as_str() }],
            }),
        ))
        .unwrap();
    let report = receive_response(&client, 91);
    assert_eq!(report["complete"], serde_json::json!(true), "{report}");
    assert_eq!(
        report["watcher_degraded"],
        serde_json::json!(false),
        "{report}"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

/// Cancelling the reload answer does not cancel the build: the terminal step
/// still recovers the degraded watcher and still earns the build-publication
/// refresh.
///
/// Only a source file changes before the reload, and the rediscovery reads
/// manifests rather than sources: the refresh the test waits for after the
/// reload can therefore only come from the build's terminal publication, which
/// makes it a deterministic signal that the terminal step ran.
#[test]
fn a_cancelled_reload_still_recovers_the_watcher_and_refreshes() {
    let fixture = protocol_fixture_with(PROTOCOL_HELPER_PAGE_TEXT);
    let (server, client) = Connection::memory();
    let config = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    )
    .with_step_budget(
        BatchBudget {
            files: 1,
            dirs: BatchBudget::default().dirs,
            bytes: BatchBudget::default().bytes,
        },
        1,
    );
    let io: Arc<dyn LoaderIo> = fixture.io.clone();
    // A zero session ledger makes the first barrier window degrade, so the
    // recovery has a real degraded state to clear.
    let policy = session_policy(0);
    let handle = std::thread::spawn(move || {
        arkts_lsp::server::run_connection_with_io_and_policy(server, config, io, policy)
    });
    client
        .sender
        .send(initialize_request_with_capabilities(
            &fixture.root,
            refresh_capabilities(),
        ))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();
    let _ = await_preload(&client);

    client
        .sender
        .send(storm_notification(&fixture.root, 0, 1))
        .unwrap();
    client.sender.send(barrier()).unwrap();
    let (trace, degradation_refreshes) =
        receive_log_answering_refreshes(&client, "watched-file policy degraded");
    assert!(
        trace.contains("arkts.reloadProject"),
        "the trace names the standard recovery command: {trace}"
    );
    assert_eq!(
        degradation_refreshes, 1,
        "the degradation transition publishes one input commit and asks for one refresh"
    );

    // The rediscovery reads manifests, not source files: a changed page is
    // first read by the build's own load, so the terminal publication is the
    // only commit after this point that can move the revision.
    let page = fixture.root.join("entry/src/main/ets/page.ets");
    let changed = format!("{PROTOCOL_HELPER_PAGE_TEXT}export const reloaded = 1;\n");
    std::fs::write(&page, &changed).expect("rewrite the page");
    assert!(
        fixture.io.set_text(page.clone(), changed),
        "the fixture page is registered"
    );

    let workspace_uri = uri_of(&fixture.root);
    client
        .sender
        .send(request(
            91,
            lsp_commands::EXECUTE_COMMAND_METHOD,
            serde_json::json!({
                "command": lsp_commands::RELOAD_PROJECT,
                "arguments": [{ "uri": workspace_uri.as_str() }],
            }),
        ))
        .unwrap();
    client
        .sender
        .send(notify("$/cancelRequest", serde_json::json!({ "id": 91 })))
        .unwrap();
    let (cancelled, refreshes) = receive_response_answering_refreshes(&client, 91);
    assert_eq!(
        cancelled["code"],
        lsp_server::ErrorCode::RequestCanceled as i64,
        "the answer slot is released: {cancelled}"
    );
    assert_eq!(
        refreshes, 0,
        "only a source changed, so the rediscovery itself must ask for no refresh"
    );
    // The build is still being stepped when the answer is cancelled; its
    // terminal publication is the only remaining refresh source, so waiting for
    // it also proves the terminal step ran before the next reload.
    receive_refresh_answering(&client);

    // The watcher recovery was part of the terminal step, not the cancelled
    // response: a later reload reports a non-degraded project.
    client
        .sender
        .send(request(
            92,
            lsp_commands::EXECUTE_COMMAND_METHOD,
            serde_json::json!({
                "command": lsp_commands::RELOAD_PROJECT,
                "arguments": [],
            }),
        ))
        .unwrap();
    let (report, _) = receive_response_answering_refreshes(&client, 92);
    assert_eq!(
        report["watcher_degraded"],
        serde_json::json!(false),
        "the terminal step recovered the watcher: {report}"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

/// A client that paces small windows — one notification, then one barrier
/// message, repeated — spends the **session** ledger, not just the cap-sized
/// flush budget: the window after the last one degrades honestly, names the
/// reload recovery, and a successful reload restores the ledger for the next
/// session.
///
/// Every window here is created by a barrier, not by a deadline or a hard cap
/// (the policy's debounce is a minute and the pending cap is far above the
/// paced paths), so the test never waits on a wall clock.
#[test]
fn a_paced_session_degrades_on_the_window_ledger_and_a_reload_recovers() {
    let fixture = protocol_fixture_with(PROTOCOL_HELPER_PAGE_TEXT);
    let windows = 2;
    let (client, handle) = initialize_policy_server(&fixture, session_policy(windows));

    // Two paced windows buy both ledger units. Neither request emits anything.
    for index in 0..windows {
        client
            .sender
            .send(storm_notification(&fixture.root, index, 1))
            .unwrap();
        client.sender.send(barrier()).unwrap();
    }

    // The third window is refused: the policy degrades once over the protocol,
    // and the trace names the spent session ledger and the recovery.
    client
        .sender
        .send(storm_notification(&fixture.root, windows, 1))
        .unwrap();
    client.sender.send(barrier()).unwrap();
    let trace = receive_log_containing(&client, "watched-file policy degraded");
    assert!(
        trace.contains("observation window"),
        "the trace names the session ledger: {trace}"
    );
    assert!(
        trace.contains("arkts.reloadProject"),
        "the trace names the recovery: {trace}"
    );

    // The explicit recovery: a successful reload clears the degraded mark (the
    // report is the client-visible proof) and restores the ledger.
    client
        .sender
        .send(request(91, "arkts/reloadProject", serde_json::Value::Null))
        .unwrap();
    let report = receive_response(&client, 91);
    assert_eq!(report["complete"], serde_json::json!(true), "{report}");
    assert_eq!(
        report["watcher_degraded"],
        serde_json::json!(false),
        "{report}"
    );

    // The next session is bounded exactly like the first: its ledger runs out
    // and degrades again, so recovery is a fresh bounded session, not a way to
    // buy unlimited windows.
    for index in 0..windows {
        client
            .sender
            .send(storm_notification(&fixture.root, 100 + index, 1))
            .unwrap();
        client.sender.send(barrier()).unwrap();
    }
    client
        .sender
        .send(storm_notification(&fixture.root, 100 + windows, 1))
        .unwrap();
    client.sender.send(barrier()).unwrap();
    let second = receive_log_containing(&client, "watched-file policy degraded");
    assert!(
        second.contains("observation window"),
        "the second session degrades on its own ledger: {second}"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

/// A reload whose rediscovery fails is answered with an error and does **not**
/// recover the policy; only the reload after the project is repaired resets it.
///
/// The manifest is removed and restored under the fixture's own root, so the
/// failure is real discovery, not a mocked one.
#[test]
fn a_failed_reload_keeps_the_degraded_state() {
    let fixture = protocol_fixture_with(PROTOCOL_HELPER_PAGE_TEXT);
    let (client, handle) = initialize_policy_server(&fixture, storm_policy(4, 1));

    client
        .sender
        .send(storm_notification(&fixture.root, 0, 5))
        .unwrap();
    client
        .sender
        .send(storm_notification(&fixture.root, 5, 5))
        .unwrap();
    receive_log_containing(&client, "watched-file policy degraded");

    // Break discovery under the server's feet, then ask for the recovery.
    let manifest = fixture.root.join("build-profile.json5");
    let profile = std::fs::read_to_string(&manifest).expect("read the manifest");
    std::fs::remove_file(&manifest).expect("remove the manifest");
    client
        .sender
        .send(request(92, "arkts/reloadProject", serde_json::Value::Null))
        .unwrap();
    let error = receive_error(&client, 92);
    assert!(
        error.message.contains("reload"),
        "the failed reload is reported, not hidden: {}",
        error.message
    );

    // Repair the project: only now does the reload succeed and reset the policy.
    std::fs::write(&manifest, profile).expect("restore the manifest");
    client
        .sender
        .send(request(93, "arkts/reloadProject", serde_json::Value::Null))
        .unwrap();
    let report = receive_response(&client, 93);
    assert_eq!(report["complete"], serde_json::json!(true), "{report}");
    assert_eq!(
        report["watcher_degraded"],
        serde_json::json!(false),
        "{report}"
    );

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

/// Recovery is a **continuation**, not a dead end: after the successful reload
/// resets the policy, the next ordinary watcher event is batched, applied and
/// answered exactly like one from before the storm, so a session that lived
/// through a storm keeps observing ( "resume" clause; the bounded
/// policy and the reload recovery are 's).
#[test]
fn a_recovered_session_keeps_observing_watched_files() {
    let fixture = protocol_fixture_with(PROTOCOL_HELPER_PAGE_TEXT);
    let (client, handle) = server_for_with_policy(&fixture, storm_policy(4, 1));
    client
        .sender
        .send(initialize_request(&fixture.root))
        .unwrap();
    receive_response(&client, 1);
    client.sender.send(initialized()).unwrap();
    keep_passed_frames(await_preload(&client));
    let page_uri = path_to_uri(&fixture.ets.join("page.ets"));
    client
        .sender
        .send(did_open(&page_uri, 1, PROTOCOL_HELPER_PAGE_TEXT))
        .unwrap();

    // The storm spends the cap-sized budget and degrades the policy.
    client
        .sender
        .send(storm_notification(&fixture.root, 0, 5))
        .unwrap();
    client
        .sender
        .send(storm_notification(&fixture.root, 5, 5))
        .unwrap();
    let trace = receive_log_containing(&client, "watched-file policy degraded");
    assert!(trace.contains("arkts.reloadProject"), "{trace}");

    // The explicit recovery re-observes the project and resets the policy.
    client
        .sender
        .send(request(91, "arkts/reloadProject", serde_json::Value::Null))
        .unwrap();
    let report = receive_response(&client, 91);
    assert_eq!(report["complete"], serde_json::json!(true), "{report}");
    assert_eq!(
        report["watcher_degraded"],
        serde_json::json!(false),
        "{report}"
    );
    assert_eq!(diagnostic_codes(&client, 2, &page_uri), Vec::<i64>::new());

    // A normal event after the recovery is observed by the same session: the
    // deleted dependency reaches the open importer (a barrier message applies
    // the pending batch before the request is answered).
    let helper = fixture.ets.join("helper.ets");
    std::fs::remove_file(&helper).expect("remove the helper");
    fixture.io.remove(&helper);
    client
        .sender
        .send(watched_files(vec![event(
            &helper,
            lsp_types::FileChangeType::DELETED,
        )]))
        .unwrap();
    assert_eq!(diagnostic_codes(&client, 3, &page_uri), vec![4002]);

    shutdown(&client);
    join_server(handle).expect("clean exit");
}

/// The degraded fact is a **policy** fact: a re-enumeration does not clear it
/// (the held events are still unapplied), and only the explicit reload step
/// does. That is why a failed reload keeps the old snapshot and the incomplete
/// mark.
#[test]
fn only_the_reload_step_clears_the_degraded_mark() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    assert!(
        host.project_inputs_complete(),
        "the fixture starts complete"
    );

    host.mark_watcher_degraded();
    assert!(host.input_completeness().watcher_degraded);
    assert!(!host.project_inputs_complete());

    // A load is not the recovery: it re-enumerates but does not apply the
    // events the policy held.
    host.preload_project();
    assert!(
        host.input_completeness().watcher_degraded,
        "a load does not clear the policy fact"
    );
    assert!(!host.project_inputs_complete());

    host.clear_watcher_degraded();
    assert!(!host.input_completeness().watcher_degraded);
    assert!(host.project_inputs_complete());
}

/// Degradation fails the rename completeness gate closed: a cross-file rename
/// that succeeds on the complete table is refused while the mark stands.
#[test]
fn a_degraded_host_refuses_a_cross_file_rename() {
    let io = fixture_io();
    let mut host = preloaded_host(project(), io.clone());
    let helper_uri = uri(HELPER);
    let helper_use = lsp_types::Position {
        line: 0,
        // `export const helper = 1;` — `helper` starts at byte 13.
        character: 13,
    };
    let complete = host.snapshot();
    assert!(
        rename(&complete, &helper_uri, helper_use, "renamed")
            .expect("no error on the complete table")
            .is_some(),
        "control: the cross-file rename resolves while the table is complete"
    );

    host.mark_watcher_degraded();
    let degraded = host.snapshot();
    match rename(&degraded, &helper_uri, helper_use, "renamed") {
        Err(RenameError::IncompleteProject(message)) => assert!(
            message.0.contains("incomplete"),
            "the refusal names the incomplete table: {}",
            message.0
        ),
        other => panic!("expected an incomplete-project refusal, got {other:?}"),
    }
}

/// The checker fails closed on a degraded policy: its report is not complete,
/// it earns the internal exit code, and stderr names the reason. The control
/// session over the same fixture is complete.
#[test]
fn a_degraded_watcher_policy_fails_the_checker_closed() {
    let fixture = protocol_fixture_with(PROTOCOL_HELPER_PAGE_TEXT);
    let project =
        Arc::new(ProjectModel::discover_with_error(&fixture.root).expect("the fixture discovers"));
    let budget = LoadBudget::default();

    let mut complete = CheckSession::with_model(
        project.clone(),
        Arc::new(SdkModel::empty()),
        CheckProfile::SyntaxOnly,
        budget,
    );
    let report = complete.run();
    assert!(report.is_complete(), "{report:?}");
    assert!(!report.watcher_degraded());

    let mut degraded = CheckSession::with_model(
        project,
        Arc::new(SdkModel::empty()),
        CheckProfile::SyntaxOnly,
        budget,
    )
    .with_watcher_degraded(true);
    let report = degraded.run();
    assert!(report.watcher_degraded(), "{report:?}");
    assert!(
        !report.is_complete(),
        "a degraded run is never a whole-project claim"
    );
    assert_eq!(exit_code(&report, FailOn::Error), EXIT_INTERNAL);
    assert!(
        warnings(&report)
            .iter()
            .any(|warning| warning.contains("watched-file policy degraded")),
        "the reason reaches stderr: {:?}",
        warnings(&report)
    );
}
