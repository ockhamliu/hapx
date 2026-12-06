//! `workspace/diagnostic` over the project's **check targets**.
//!
//! The old contract reported only the editor's open buffers; this file pins the
//! new one against a real server session over a temporary project:
//!
//! * **success** — every enumerated project target is reported, open and
//!   closed, in stable URI order, with the closed ones carrying
//!   `version: null`;
//! * **incremental** — `previousResultIds` answer `Unchanged`, an edit moves
//!   exactly the edited file's id, and the ids are stable across a server
//!   restart;
//! * **bounds** — one response never carries more than
//!   `MAX_WORKSPACE_REPORT_ITEMS` reports; the excess streams as bounded
//!   `$/progress` partial results while a partial-result token is provided, and
//!   without one the response is bounded and the client is told it is partial;
//! * **failure** — a cancelled pull is answered `RequestCanceled` and streams
//!   no chunk; a spent load budget is reported as a partial report instead of a
//!   clean project;
//! * **progress** — the work-done stream opens on the plan, reports the streamed
//!   progress and ends exactly once with the honest scope statement.
//!
//! `r1_no_query_io.rs` owns the "the query path reads nothing" half: it drives
//! `workspace_report_once` over closed targets under a provider that panics on
//! any read.

use std::path::PathBuf;
use std::time::Duration;

use arkts_lsp::ServerConfig;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp_test_support::protocol::{
    notify, receive_response, request, send_did_open, shutdown_session, spawn_server, uri,
};
use lsp_server::Connection;

/// How long a frame an expected answer leads is waited for. A failure detector,
/// not a delay: a live server sends every frame at once.
const FRAME_WAIT: Duration = Duration::from_secs(30);

/// The protocol-visible one-message bound `workspace/diagnostic` runs under.
///
/// Spelled here rather than imported so this file compiles against the
/// pre- server too — which is what makes "these tests redden on the old
/// code" measurable. `features::diagnostics`'s own unit test pins the constant
/// the server actually uses to this number, so the two cannot drift.
const ONE_MESSAGE_BOUND: usize = 200;

/// A temporary project whose `entry/src/main/ets/pages/<name>.ets` files hold
/// `texts`, with `build-profile.json5`/`module.json5` naming `srcEntry`, plus —
/// when the fixture was built with one — a `base/element/string.json` resource
/// declaration the `$r(...)` fixtures resolve against.
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    /// One `(path, uri, text)` per written source file, in write order.
    files: Vec<(PathBuf, String, String)>,
    /// The resource declaration file, when this project has a resource root.
    element: Option<PathBuf>,
}

impl Fixture {
    fn new(texts: &[(&str, &str)]) -> Fixture {
        Fixture::with_element(texts, None)
    }

    /// [`new`](Self::new) with a `base/element/string.json` holding
    /// `element_text`: the resource root a `$r('app.string.…')` fixture needs.
    fn with_resource_element(texts: &[(&str, &str)], element_text: &str) -> Fixture {
        Fixture::with_element(texts, Some(element_text))
    }

    fn with_element(texts: &[(&str, &str)], element_text: Option<&str>) -> Fixture {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).expect("project root");
        std::fs::write(
            root.join("build-profile.json5"),
            "{\n  \"app\": { \"signingConfigs\": [] },\n  \"modules\": [\n    {\n      \
             \"name\": \"entry\",\n      \"srcPath\": \"./entry\",\n      \"targets\": [\n        \
             { \"name\": \"default\" }\n      ]\n    }\n  ]\n}\n",
        )
        .expect("build-profile.json5");
        let pages = root.join("entry/src/main/ets/pages");
        std::fs::create_dir_all(&pages).expect("pages directory");
        std::fs::write(
            root.join("entry/src/main/module.json5"),
            format!(
                "{{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \
                 \"srcEntry\": \"./ets/pages/{}\",\n  \"deviceTypes\": [\"phone\"]\n}}\n",
                texts.first().map(|(name, _)| *name).unwrap_or("Index.ets")
            ),
        )
        .expect("module.json5");
        let element = element_text.map(|text| {
            let dir = root.join("entry/src/main/resources/base/element");
            std::fs::create_dir_all(&dir).expect("element directory");
            let path = dir.join("string.json");
            std::fs::write(&path, text).expect("string.json");
            path
        });
        let files = texts
            .iter()
            .map(|(name, text)| {
                let path = pages.join(name);
                std::fs::write(&path, text).expect("source file");
                let uri = arkts_lsp::text::path_to_uri(&path);
                (path, uri, (*text).to_string())
            })
            .collect();
        Fixture {
            _temp: temp,
            root,
            files,
            element,
        }
    }

    /// A session over this project with the default load budget.
    fn start(&self) -> (Connection, std::thread::JoinHandle<anyhow::Result<()>>) {
        self.start_with(LoadBudget::default())
    }

    /// [`start`](Self::start) with an explicit read budget: the budget the
    /// preload and every workspace prepare step spend from.
    fn start_with(
        &self,
        budget: LoadBudget,
    ) -> (Connection, std::thread::JoinHandle<anyhow::Result<()>>) {
        let root = self
            ._temp
            .path()
            .join(format!("cache-{}", budget.max_files));
        let config = ServerConfig::new(self.root.clone(), self._temp.path().join("sdk"), root)
            .with_load_budget(budget);
        let (connection, handle) = spawn_server(config);
        initialize(&connection);
        (connection, handle)
    }

    /// The URI of the `index`-th written file.
    fn uri(&self, index: usize) -> &str {
        &self.files[index].1
    }

    fn text(&self, index: usize) -> &str {
        &self.files[index].2
    }

    /// The `base/element/string.json` path and URI of a fixture built with
    /// [`with_resource_element`](Self::with_resource_element).
    fn element(&self) -> (&PathBuf, String) {
        let path = self
            .element
            .as_ref()
            .expect("this fixture declares a resource element file");
        (path, arkts_lsp::text::path_to_uri(path))
    }
}

/// One `string` element file's text for a `(name, value)` list.
fn string_element(entries: &[(&str, &str)]) -> String {
    let array = entries
        .iter()
        .map(|(name, value)| format!("{{ \"name\": \"{name}\", \"value\": \"{value}\" }}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{{\n  \"string\": [{array}]\n}}\n")
}

/// A two-module temporary project for: `entry` and `library`, each
/// with a source file and a `base/element/string.json`, plus an `AppScope`
/// resource root — the smallest project in which one module's resource fact can
/// be told apart from another's.
///
/// `entry` optionally declares the HSP edge to `library`; the module list is the
/// same either way, so withdrawing the edge is a manifest fact rather than a
/// different project.
struct ScopedFixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    /// `(path, uri, text)` for `entry` then `library`.
    sources: [(PathBuf, String, String); 2],
    /// `(path, uri)` for `entry`, `library`, then `AppScope`.
    elements: [(PathBuf, String); 3],
}

impl ScopedFixture {
    /// The project, with one source text per module and one element text per
    /// resource root.
    fn new(
        entry_depends_on_library: bool,
        entry_text: &str,
        library_text: &str,
        entry_element: &str,
        library_element: &str,
        app_element: &str,
    ) -> ScopedFixture {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("project");
        std::fs::create_dir_all(&root).expect("project root");
        let edge = if entry_depends_on_library {
            ", \"dependencies\": [ { \"srcPath\": \"./library\" } ]"
        } else {
            ""
        };
        std::fs::write(
            root.join("build-profile.json5"),
            format!(
                "{{\n  \"app\": {{ \"signingConfigs\": [] }},\n  \"modules\": [\n    {{\n      \
                 \"name\": \"entry\",\n      \"srcPath\": \"./entry\",\n      \"targets\": [\n        \
                 {{ \"name\": \"default\" }}\n      ]{edge}\n    }},\n    {{\n      \
                 \"name\": \"library\",\n      \"srcPath\": \"./library\",\n      \"targets\": [\n        \
                 {{ \"name\": \"default\" }}\n      ]\n    }}\n  ]\n}}\n"
            ),
        )
        .expect("build-profile.json5");
        let pages = |module: &str| root.join(module).join("src/main/ets/pages");
        for (module, kind, entry, text, name) in [
            (
                "entry",
                "entry",
                "./ets/pages/Index.ets",
                entry_text,
                "Index.ets",
            ),
            (
                "library",
                "shared",
                "./ets/pages/Lib.ets",
                library_text,
                "Lib.ets",
            ),
        ] {
            let dir = pages(module);
            std::fs::create_dir_all(&dir).expect("pages directory");
            std::fs::write(
                root.join(module).join("src/main/module.json5"),
                format!(
                    "{{\n  \"name\": \"{module}\",\n  \"type\": \"{kind}\",\n  \
                     \"srcEntry\": \"{entry}\",\n  \"deviceTypes\": [\"phone\"]\n}}\n"
                ),
            )
            .expect("module.json5");
            std::fs::write(dir.join(name), text).expect("source file");
        }
        let sources = ["entry", "library"].map(|module| {
            let name = if module == "entry" {
                "Index.ets"
            } else {
                "Lib.ets"
            };
            let text = if module == "entry" {
                entry_text
            } else {
                library_text
            };
            let path = pages(module).join(name);
            let uri = arkts_lsp::text::path_to_uri(&path);
            (path, uri, text.to_string())
        });
        let elements = [
            ("entry", entry_element),
            ("library", library_element),
            ("AppScope", app_element),
        ]
        .map(|(module, text)| {
            let dir = if module == "AppScope" {
                root.join("AppScope/resources/base/element")
            } else {
                root.join(module).join("src/main/resources/base/element")
            };
            std::fs::create_dir_all(&dir).expect("element directory");
            let path = dir.join("string.json");
            std::fs::write(&path, text).expect("string.json");
            let uri = arkts_lsp::text::path_to_uri(&path);
            (path, uri)
        });
        ScopedFixture {
            _temp: temp,
            root,
            sources,
            elements,
        }
    }

    /// A session over this project with the default load budget.
    fn start(&self) -> (Connection, std::thread::JoinHandle<anyhow::Result<()>>) {
        let budget = LoadBudget::default();
        let root = self
            ._temp
            .path()
            .join(format!("cache-{}", budget.max_files));
        let config = ServerConfig::new(self.root.clone(), self._temp.path().join("sdk"), root)
            .with_load_budget(budget);
        let (connection, handle) = spawn_server(config);
        initialize(&connection);
        (connection, handle)
    }

    fn source_path(&self, index: usize) -> &std::path::Path {
        &self.sources[index].0
    }

    fn source_uri(&self, index: usize) -> &str {
        &self.sources[index].1
    }

    fn element_path(&self, index: usize) -> &std::path::Path {
        &self.elements[index].0
    }
}

fn initialize(connection: &Connection) {
    connection
        .sender
        .send(request(
            1,
            "initialize",
            lsp_types::InitializeParams::default(),
        ))
        .unwrap();
    let response = receive_response(connection, 1);
    assert!(
        response.response_result.is_ok(),
        "the handshake completes: {:?}",
        response.response_result
    );
    connection
        .sender
        .send(notify("initialized", lsp_types::InitializedParams {}))
        .unwrap();
}

/// One `workspace/diagnostic` request with no progress and no partial-result
/// token.
fn workspace_params(
    previous: Vec<lsp_types::PreviousResultId>,
) -> lsp_types::WorkspaceDiagnosticParams {
    lsp_types::WorkspaceDiagnosticParams {
        identifier: None,
        previous_result_ids: previous,
        work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
        partial_result_params: lsp_types::PartialResultParams::default(),
    }
}

/// The document reports of one full `workspace/diagnostic` answer.
fn pull(
    connection: &Connection,
    id: i32,
    params: lsp_types::WorkspaceDiagnosticParams,
) -> Vec<lsp_types::WorkspaceDocumentDiagnosticReport> {
    connection
        .sender
        .send(request(id, "workspace/diagnostic", params))
        .unwrap();
    let response = receive_response(connection, id);
    let report: lsp_types::WorkspaceDiagnosticReportResult =
        serde_json::from_value(response.response_result.expect("a workspace report")).unwrap();
    match report {
        lsp_types::WorkspaceDiagnosticReportResult::Report(report) => report.items,
        other => panic!("expected a full workspace report, got {other:?}"),
    }
}

fn report_uri(report: &lsp_types::WorkspaceDocumentDiagnosticReport) -> &str {
    match report {
        lsp_types::WorkspaceDocumentDiagnosticReport::Full(report) => report.uri.as_str(),
        lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(report) => report.uri.as_str(),
    }
}

fn report_result_id(report: &lsp_types::WorkspaceDocumentDiagnosticReport) -> String {
    match report {
        lsp_types::WorkspaceDocumentDiagnosticReport::Full(report) => report
            .full_document_diagnostic_report
            .result_id
            .clone()
            .expect("a full report carries a result id"),
        lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(report) => report
            .unchanged_document_diagnostic_report
            .result_id
            .clone(),
    }
}

/// The one report a pull answered for `uri`.
fn report_for<'a>(
    reports: &'a [lsp_types::WorkspaceDocumentDiagnosticReport],
    uri: &str,
) -> &'a lsp_types::WorkspaceDocumentDiagnosticReport {
    reports
        .iter()
        .find(|report| report_uri(report) == uri)
        .unwrap_or_else(|| panic!("a report for {uri}: {reports:?}"))
}

/// Whether this report was answered `Unchanged`.
fn report_is_unchanged(report: &lsp_types::WorkspaceDocumentDiagnosticReport) -> bool {
    matches!(
        report,
        lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(_)
    )
}

/// The items a full report published; empty for an `Unchanged` one (whose
/// items the client already holds).
fn workspace_items(
    report: &lsp_types::WorkspaceDocumentDiagnosticReport,
) -> Vec<lsp_types::Diagnostic> {
    match report {
        lsp_types::WorkspaceDocumentDiagnosticReport::Full(report) => {
            report.full_document_diagnostic_report.items.clone()
        }
        lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(_) => Vec::new(),
    }
}

/// The diagnostic codes of one answer, string or numeric.
fn diagnostic_codes(items: &[lsp_types::Diagnostic]) -> Vec<String> {
    items
        .iter()
        .map(|item| match &item.code {
            Some(lsp_types::NumberOrString::String(code)) => code.clone(),
            Some(lsp_types::NumberOrString::Number(code)) => code.to_string(),
            None => "<none>".to_string(),
        })
        .collect()
}

/// One `textDocument/diagnostic` answer: the id the client now holds, and the
/// items a full answer published.
#[derive(Debug)]
enum DocumentAnswer {
    Unchanged(String),
    Full(String, Vec<lsp_types::Diagnostic>),
}

fn document_pull(
    connection: &Connection,
    id: i32,
    uri: &str,
    previous: Option<String>,
) -> DocumentAnswer {
    connection
        .sender
        .send(request(
            id,
            "textDocument/diagnostic",
            lsp_types::DocumentDiagnosticParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri.parse().expect("a document uri"),
                },
                identifier: None,
                previous_result_id: previous,
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(connection, id);
    let report: lsp_types::DocumentDiagnosticReportResult =
        serde_json::from_value(response.response_result.expect("a document report")).unwrap();
    match report {
        lsp_types::DocumentDiagnosticReportResult::Report(
            lsp_types::DocumentDiagnosticReport::Unchanged(report),
        ) => DocumentAnswer::Unchanged(report.unchanged_document_diagnostic_report.result_id),
        lsp_types::DocumentDiagnosticReportResult::Report(
            lsp_types::DocumentDiagnosticReport::Full(report),
        ) => DocumentAnswer::Full(
            report
                .full_document_diagnostic_report
                .result_id
                .expect("a full document report carries a result id"),
            report.full_document_diagnostic_report.items,
        ),
        other => panic!("expected a document report, got {other:?}"),
    }
}

/// Frames of one pull: every `$/progress` notification before the response,
/// plus the response itself.
struct PullFrames {
    /// `(token, value)` of every `$/progress` notification, in arrival order.
    progress: Vec<(serde_json::Value, serde_json::Value)>,
    /// `window/logMessage` texts.
    logs: Vec<String>,
    report: Option<Vec<lsp_types::WorkspaceDocumentDiagnosticReport>>,
    error: Option<lsp_server::ResponseError>,
}

fn pull_frames(
    connection: &Connection,
    id: i32,
    params: lsp_types::WorkspaceDiagnosticParams,
) -> PullFrames {
    connection
        .sender
        .send(request(id, "workspace/diagnostic", params))
        .unwrap();
    let mut frames = PullFrames {
        progress: Vec::new(),
        logs: Vec::new(),
        report: None,
        error: None,
    };
    loop {
        let message = connection
            .receiver
            .recv_timeout(FRAME_WAIT)
            .unwrap_or_else(|error| panic!("no frame arrived within {FRAME_WAIT:?}: {error}"));
        match message {
            lsp_server::Message::Notification(notification) => match notification.method.as_str() {
                "$/progress" => {
                    let params = notification.params;
                    frames
                        .progress
                        .push((params["token"].clone(), params["value"].clone()));
                }
                "window/logMessage" => {
                    if let Some(text) = notification.params["message"].as_str() {
                        frames.logs.push(text.to_string());
                    }
                }
                _ => {}
            },
            lsp_server::Message::Response(response)
                if response.id == lsp_server::RequestId::from(id) =>
            {
                match response.response_result {
                    Ok(value) => {
                        let report: lsp_types::WorkspaceDiagnosticReportResult =
                            serde_json::from_value(value).expect("a workspace report");
                        frames.report = Some(match report {
                            lsp_types::WorkspaceDiagnosticReportResult::Report(report) => {
                                report.items
                            }
                            lsp_types::WorkspaceDiagnosticReportResult::Partial(report) => {
                                panic!("a response must not be a partial result: {report:?}")
                            }
                        });
                    }
                    Err(error) => frames.error = Some(error),
                }
                return frames;
            }
            _ => {}
        }
    }
}

/// The items of every `$/progress` value under `token` that is a partial
/// result (the work-done values carry a `kind`, partial results do not).
fn partial_chunks(
    frames: &PullFrames,
    token: i64,
) -> Vec<Vec<lsp_types::WorkspaceDocumentDiagnosticReport>> {
    frames
        .progress
        .iter()
        .filter(|(frame_token, value)| {
            frame_token.as_i64() == Some(token) && value.get("items").is_some()
        })
        .map(|(_, value)| {
            serde_json::from_value::<lsp_types::WorkspaceDiagnosticReportPartialResult>(
                value.clone(),
            )
            .expect("a workspace partial result")
            .items
        })
        .collect()
}

/// The work-done values under `token`, in arrival order.
fn work_done(frames: &PullFrames, token: i64) -> Vec<serde_json::Value> {
    frames
        .progress
        .iter()
        .filter(|(frame_token, value)| {
            frame_token.as_i64() == Some(token) && value.get("kind").is_some()
        })
        .map(|(_, value)| value.clone())
        .collect()
}

// ------------------------------------------------------------------ success

/// Every enumerated project target is reported, open and closed, in stable URI
/// order — and the closed ones say they are not open.
#[test]
fn a_workspace_pull_reports_every_project_target_open_and_closed() {
    let fixture = Fixture::new(&[
        ("Index.ets", "const value = 1;\nconst value = 2;\n"),
        ("Clean.ets", "const other = 1;\n"),
        ("Also.ets", "const third = 3;\n"),
    ]);
    let (connection, handle) = fixture.start();

    // Only the first file is open; the other two are closed project targets.
    connection
        .sender
        .send(notify(
            "textDocument/didOpen",
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: uri(fixture.uri(0)),
                    language_id: "arkts".to_string(),
                    version: 1,
                    text: fixture.text(0).to_string(),
                },
            },
        ))
        .unwrap();

    let reports = pull(&connection, 10, workspace_params(Vec::new()));
    let mut expected: Vec<&str> = fixture
        .files
        .iter()
        .map(|(_, uri, _)| uri.as_str())
        .collect();
    expected.sort_unstable();
    assert_eq!(
        reports.iter().map(report_uri).collect::<Vec<_>>(),
        expected,
        "every project target is reported in stable URI order"
    );

    let open = reports
        .iter()
        .find(|report| report_uri(report) == fixture.uri(0))
        .expect("the open target");
    let closed = reports
        .iter()
        .find(|report| report_uri(report) == fixture.uri(1))
        .expect("a closed target");
    match (open, closed) {
        (
            lsp_types::WorkspaceDocumentDiagnosticReport::Full(open),
            lsp_types::WorkspaceDocumentDiagnosticReport::Full(closed),
        ) => {
            assert_eq!(open.version, Some(1), "an open target carries its version");
            assert_eq!(closed.version, None, "a closed target has no version");
            assert!(
                !open.full_document_diagnostic_report.items.is_empty(),
                "the duplicate-const file reports its diagnostic"
            );
            assert!(
                closed.full_document_diagnostic_report.items.is_empty(),
                "a clean file answers an empty report, not `None`"
            );
        }
        other => panic!("expected two full reports, got {other:?}"),
    }

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

// -------------------------------------------------------------- incremental

/// `previousResultIds` round-trip, an incremental change moves exactly the
/// changed file's id, and the ids survive a server restart.
#[test]
fn a_workspace_pull_round_trips_previous_ids_and_follows_an_incremental_change() {
    let fixture = Fixture::new(&[
        ("Index.ets", "const value = 1;\n"),
        ("Other.ets", "const other = 1;\n"),
    ]);
    let (connection, handle) = fixture.start();

    // Both files closed: the baseline a restart has to reproduce.
    let baseline = pull(&connection, 10, workspace_params(Vec::new()));
    assert_eq!(baseline.len(), 2, "both project targets are reported");
    let baseline_ids: Vec<lsp_types::PreviousResultId> = baseline
        .iter()
        .map(|report| lsp_types::PreviousResultId {
            uri: report_uri(report).parse().expect("a URI"),
            value: report_result_id(report),
        })
        .collect();
    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");

    // Restart: a second process over the same bytes answers the same ids.
    let (connection, handle) = fixture.start();
    let restarted = pull(&connection, 20, workspace_params(Vec::new()));
    let restarted_ids: Vec<(String, String)> = restarted
        .iter()
        .map(|report| (report_uri(report).to_string(), report_result_id(report)))
        .collect();
    let expected: Vec<(String, String)> = baseline_ids
        .iter()
        .map(|previous| (previous.uri.to_string(), previous.value.clone()))
        .collect();
    assert_eq!(
        restarted_ids, expected,
        "result ids are stable across a server restart"
    );

    // Nothing moved: the same ids answer `Unchanged`.
    let untouched = pull(&connection, 21, workspace_params(baseline_ids.clone()));
    assert!(
        untouched.iter().all(|report| matches!(
            report,
            lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(_)
        )),
        "a repeat pull is Unchanged: {untouched:?}"
    );

    // An incremental change opens the file at a new version with new text: that
    // file is a full report again and its id moved; the closed one stays
    // `Unchanged`.
    let changed = "const other = 1;\nconst other = 2;\n";
    connection
        .sender
        .send(notify(
            "textDocument/didOpen",
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: uri(fixture.uri(1)),
                    language_id: "arkts".to_string(),
                    version: 2,
                    text: changed.to_string(),
                },
            },
        ))
        .unwrap();
    let third = pull(&connection, 22, workspace_params(baseline_ids));
    let moved = third
        .iter()
        .find(|report| report_uri(report) == fixture.uri(1))
        .expect("the edited target");
    let still = third
        .iter()
        .find(|report| report_uri(report) == fixture.uri(0))
        .expect("the untouched target");
    assert!(
        matches!(moved, lsp_types::WorkspaceDocumentDiagnosticReport::Full(_)),
        "the changed file is a full report again: {moved:?}"
    );
    assert!(
        !moved_result_id_is_baseline(moved, &expected),
        "the changed file's id moved: {moved:?}"
    );
    assert!(
        matches!(
            still,
            lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(_)
        ),
        "the closed, unedited target stays Unchanged: {still:?}"
    );

    // The moved id round-trips: a repeat pull with it is `Unchanged` again.
    let previous: Vec<lsp_types::PreviousResultId> = third
        .iter()
        .map(|report| lsp_types::PreviousResultId {
            uri: report_uri(report).parse().expect("a URI"),
            value: report_result_id(report),
        })
        .collect();
    let fourth = pull(&connection, 23, workspace_params(previous));
    assert!(
        fourth.iter().all(|report| matches!(
            report,
            lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(_)
        )),
        "the new ids answer Unchanged: {fourth:?}"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

/// Whether `report` still carries the id the restart baseline recorded for its
/// URI.
fn moved_result_id_is_baseline(
    report: &lsp_types::WorkspaceDocumentDiagnosticReport,
    baseline: &[(String, String)],
) -> bool {
    baseline
        .iter()
        .find(|(uri, _)| uri == report_uri(report))
        .is_some_and(|(_, id)| id == &report_result_id(report))
}

// ------------------------------------------------------------------- bounds

/// A project larger than one response: with a partial-result token the excess
/// streams as bounded chunks under `$/progress` and the work-done stream opens,
/// reports and ends exactly once.
#[test]
fn a_workspace_pull_streams_bounded_partial_results() {
    // 205 targets: one chunk of the 200-item bound plus a five-item tail.
    let texts: Vec<(String, String)> = (0..205)
        .map(|index| {
            (
                format!("f{index:03}.ets"),
                format!("const v{index} = {index};\n"),
            )
        })
        .collect();
    let borrowed: Vec<(&str, &str)> = texts
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    let fixture = Fixture::new(&borrowed);
    let (connection, handle) = fixture.start();

    let frames = pull_frames(
        &connection,
        10,
        lsp_types::WorkspaceDiagnosticParams {
            identifier: None,
            previous_result_ids: Vec::new(),
            work_done_progress_params: lsp_types::WorkDoneProgressParams {
                work_done_token: Some(lsp_types::NumberOrString::Number(1)),
            },
            partial_result_params: lsp_types::PartialResultParams {
                partial_result_token: Some(lsp_types::NumberOrString::Number(2)),
            },
        },
    );
    assert!(
        frames.error.is_none(),
        "the pull succeeds: {:?}",
        frames.error
    );
    let reports = frames.report.clone().expect("a report");
    let chunks = partial_chunks(&frames, 2);
    assert_eq!(chunks.len(), 1, "one chunk of the 200-item bound streams");
    assert!(
        chunks[0].len() <= ONE_MESSAGE_BOUND,
        "every partial chunk is bounded: {}",
        chunks[0].len()
    );
    assert!(
        reports.len() <= ONE_MESSAGE_BOUND,
        "the final response is bounded: {}",
        reports.len()
    );

    // Partial results plus the final response are the complete report.
    let mut uris: Vec<String> = chunks
        .iter()
        .flatten()
        .chain(reports.iter())
        .map(|report| report_uri(report).to_string())
        .collect();
    let total = uris.len();
    uris.sort();
    uris.dedup();
    assert_eq!(total, 205, "every target is delivered exactly once");
    assert_eq!(uris.len(), 205, "no target is delivered twice");
    assert!(
        uris.windows(2).all(|pair| pair[0] < pair[1]),
        "the concatenated report is in stable URI order"
    );

    let done = work_done(&frames, 1);
    assert_eq!(
        done.first().and_then(|value| value["kind"].as_str()),
        Some("begin"),
        "the work-done stream opens on the plan: {done:?}"
    );
    assert_eq!(
        done.last().and_then(|value| value["kind"].as_str()),
        Some("end"),
        "the work-done stream ends: {done:?}"
    );
    assert_eq!(
        done.iter().filter(|value| value["kind"] == "end").count(),
        1,
        "the work-done stream ends exactly once"
    );
    let end = done.last().expect("an end");
    assert!(
        end["message"]
            .as_str()
            .is_some_and(|message| message.contains("complete")),
        "the end message states the scope: {end:?}"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

/// Without a partial-result token the response is still bounded, and the client
/// is told the tail was dropped instead of being handed a report that looks
/// whole.
#[test]
fn a_workspace_pull_without_a_partial_token_is_bounded_and_says_so() {
    let texts: Vec<(String, String)> = (0..205)
        .map(|index| {
            (
                format!("f{index:03}.ets"),
                format!("const v{index} = {index};\n"),
            )
        })
        .collect();
    let borrowed: Vec<(&str, &str)> = texts
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    let fixture = Fixture::new(&borrowed);
    let (connection, handle) = fixture.start();

    let frames = pull_frames(
        &connection,
        10,
        lsp_types::WorkspaceDiagnosticParams {
            identifier: None,
            previous_result_ids: Vec::new(),
            work_done_progress_params: lsp_types::WorkDoneProgressParams {
                work_done_token: Some(lsp_types::NumberOrString::Number(1)),
            },
            partial_result_params: lsp_types::PartialResultParams::default(),
        },
    );
    let reports = frames.report.clone().expect("a report");
    assert_eq!(
        reports.len(),
        ONE_MESSAGE_BOUND,
        "the response is capped at the one-message bound"
    );
    assert!(
        partial_chunks(&frames, 1).is_empty(),
        "no partial result is sent without a token"
    );
    assert!(
        frames
            .logs
            .iter()
            .any(|log| log.contains("partial") && log.contains("exceeded one response")),
        "the dropped tail is stated, not hidden: {:?}",
        frames.logs
    );
    let done = work_done(&frames, 1);
    assert!(
        done.last()
            .and_then(|value| value["message"].as_str())
            .is_some_and(|message| message.contains("partial")),
        "the work-done end says it is partial: {done:?}"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

/// A client that keeps re-pulling an unchanged degraded project hears the
/// scope statement once, not once per pull.
///
/// The report itself must stay correct on every pull — the dedup is about the
/// announcement, never about withholding the answer — and the work-done `End`
/// still names this pull's own scope for a client that asked for progress.
#[test]
fn a_repeated_identical_partial_pull_warns_only_once() {
    let texts: Vec<(String, String)> = (0..205)
        .map(|index| {
            (
                format!("f{index:03}.ets"),
                format!("const v{index} = {index};\n"),
            )
        })
        .collect();
    let borrowed: Vec<(&str, &str)> = texts
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    let fixture = Fixture::new(&borrowed);
    let (connection, handle) = fixture.start();

    let mut warnings: Vec<String> = Vec::new();
    for round in 0..5 {
        let frames = pull_frames(
            &connection,
            10 + round,
            lsp_types::WorkspaceDiagnosticParams {
                identifier: None,
                previous_result_ids: Vec::new(),
                work_done_progress_params: lsp_types::WorkDoneProgressParams {
                    work_done_token: Some(lsp_types::NumberOrString::Number(1)),
                },
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        );
        let reports = frames.report.clone().expect("a report");
        assert_eq!(
            reports.len(),
            ONE_MESSAGE_BOUND,
            "round {round}: every pull is still answered, bounded as before"
        );
        warnings.extend(
            frames
                .logs
                .iter()
                .filter(|log| log.starts_with("workspace diagnostics: partial"))
                .cloned(),
        );
        let done = work_done(&frames, 1);
        assert!(
            done.last()
                .and_then(|value| value["message"].as_str())
                .is_some_and(|message| message.contains("partial")),
            "round {round}: the progress end still states this pull's scope: {done:?}"
        );
    }
    assert_eq!(
        warnings.len(),
        1,
        "five identical partial pulls announce the degraded scope exactly once: {warnings:?}"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

/// The two diagnostic entries name one file by one report: the
/// identity is shared (the resource half's *content identity* included), the
/// workspace entry accepts the document id exactly while its statement is whole,
/// and the document entry accepts the whole-project workspace id — so a client
/// that alternates the two entries converges on one cached report per file
/// instead of reporting the file twice and dropping the resource diagnostics on
/// one side. The resource half itself is covered by
/// [`a_resource_change_invalidates_both_diagnostic_namespaces`].
#[test]
fn the_two_diagnostic_entries_share_one_report_identity_per_file() {
    let fixture = Fixture::new(&[
        ("Index.ets", "const value = 1;\n"),
        ("Other.ets", "const other = 1;\n"),
    ]);
    let (connection, handle) = fixture.start();
    connection
        .sender
        .send(notify(
            "textDocument/didOpen",
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: uri(fixture.uri(0)),
                    language_id: "arkts".to_string(),
                    version: 1,
                    text: fixture.text(0).to_string(),
                },
            },
        ))
        .unwrap();

    // The document entry's id is the shared single-file identity.
    let document_id = match document_pull(&connection, 10, fixture.uri(0), None) {
        DocumentAnswer::Full(id, _items) => id,
        other => panic!("a first document pull is full: {other:?}"),
    };
    // The workspace entry names the same report in its own namespace, marked
    // with the completeness the project table was read at.
    let reports = pull(&connection, 11, workspace_params(Vec::new()));
    let workspace = reports
        .iter()
        .find(|report| report_uri(report) == fixture.uri(0))
        .expect("the open buffer is reported");
    let workspace_id = report_result_id(workspace);
    assert_ne!(
        document_id, workspace_id,
        "one report, two namespaces: the workspace id is the document id plus its \
         completeness marker"
    );
    assert_eq!(
        workspace_id,
        format!("{document_id}-wc"),
        "the workspace namespace is the document id plus its completeness marker, \
         so both carry the same resource content identity"
    );

    // A workspace pull carrying the document entry's id: the same report under a
    // whole-project table, so `Unchanged` — and the answer carries the workspace
    // id the client stores next.
    let reports = pull(
        &connection,
        12,
        workspace_params(vec![lsp_types::PreviousResultId {
            uri: uri(fixture.uri(0)),
            value: document_id.clone(),
        }]),
    );
    let report = reports
        .iter()
        .find(|report| report_uri(report) == fixture.uri(0))
        .expect("the open buffer is reported");
    assert!(
        matches!(
            report,
            lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(_)
        ),
        "a whole workspace report accepts the document id: {report:?}"
    );
    assert_eq!(
        report_result_id(report),
        workspace_id,
        "the workspace namespace converges on the id it just answered with"
    );

    // The other direction: a document pull carrying the workspace id.
    match document_pull(&connection, 13, fixture.uri(0), Some(workspace_id)) {
        DocumentAnswer::Unchanged(id) => assert_eq!(
            id, document_id,
            "the document namespace keeps its own id when the same report is held"
        ),
        other => panic!("a whole-project workspace id names this exact report: {other:?}"),
    }

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

/// the worst direction: a resource declaration disappearing under
/// unmoved ETS text must invalidate the cached report under **both**
/// namespaces, and the workspace entry must publish the resource diagnostics the
/// shared constructor produced.
///
/// The report the client holds is one per file, keyed by a result id; the
/// resource half is part of that report, so it must be part of the id. The
/// regression this pins: the workspace id used to be the *analysis* identity
/// plus a completeness marker, with no resource signal at all, so a client
/// holding the `-wc` it was handed before the declaration vanished was answered
/// `Unchanged` and kept the stale clean report forever. The document entry
/// accepted that same `-wc`, so alternating the two entries did not help
/// either.
///
/// The same fixture pins the other two halves of the contract:
///
/// * **non-vacuous**: the workspace entry's own items contain the
///   `resource-missing` diagnostic (the previous evidence compared two reads of
///   one empty list, so it survived deleting the resource merge entirely);
/// * **stable**: two sessions over the same bytes derive the same ids — the
///   restart-stability contract `a_workspace_pull_round_trips_previous_ids_…`
///   pins for resource-free projects — even though the second session rebuilds
///   the resource index first, which is exactly what a process-local build
///   counter would have moved.
#[test]
fn a_resource_change_invalidates_both_diagnostic_namespaces() {
    let page_text = "const title = $r('app.string.app_name');\n";
    let declared =
        "{\n  \"string\": [\n    { \"name\": \"app_name\", \"value\": \"App\" }\n  ]\n}\n";
    let fixture = Fixture::with_resource_element(&[("Index.ets", page_text)], declared);
    let (connection, handle) = fixture.start();
    let page_uri = fixture.uri(0);

    // The page is open, so both entries answer for it.
    let page_path = &fixture.files[0].0;
    send_did_open(&connection, page_path, page_text);

    // The declaration exists: both entries publish a clean report for the file.
    let document_id = match document_pull(&connection, 10, page_uri, None) {
        DocumentAnswer::Full(id, items) => {
            assert!(
                diagnostic_codes(&items).is_empty(),
                "the declared resource reports nothing: {items:?}"
            );
            id
        }
        other => panic!("a first document pull is full: {other:?}"),
    };
    let first = pull(&connection, 11, workspace_params(Vec::new()));
    let first_page = report_for(&first, page_uri);
    let workspace_id = report_result_id(first_page);
    assert!(
        workspace_items(first_page).is_empty(),
        "the same clean report half on the workspace entry: {first_page:?}"
    );

    // The declaration disappears. The ETS text, its version, the project model
    // and the file's analysis identity are all untouched; only the resource
    // half of the report moves.
    let (element_path, _) = fixture.element();
    send_did_open(&connection, element_path, "{ }\n");

    // The resource error is now part of the shared report — on the *workspace*
    // entry, not only on the document one — and both entries publish the same
    // items for the file.
    let fresh = pull(&connection, 12, workspace_params(Vec::new()));
    let fresh_page = report_for(&fresh, page_uri);
    let fresh_items = workspace_items(fresh_page);
    assert!(
        diagnostic_codes(&fresh_items).contains(&"resource-missing".to_string()),
        "the workspace entry publishes the resource error: {fresh_page:?}"
    );
    let fresh_id = report_result_id(fresh_page);
    let document_items = match document_pull(&connection, 13, page_uri, None) {
        DocumentAnswer::Full(_, items) => items,
        other => panic!("a fresh document pull is full: {other:?}"),
    };
    assert_eq!(
        fresh_items, document_items,
        "one report, two entries: the same items, resource diagnostics included"
    );

    // Neither namespace may answer `Unchanged` for the id it handed out before
    // the resource moved.
    let again = pull(
        &connection,
        14,
        workspace_params(vec![lsp_types::PreviousResultId {
            uri: uri(page_uri),
            value: workspace_id.clone(),
        }]),
    );
    assert!(
        !report_is_unchanged(report_for(&again, page_uri)),
        "the workspace namespace must not keep the stale clean report: {:?}",
        report_for(&again, page_uri)
    );
    match document_pull(&connection, 15, page_uri, Some(document_id.clone())) {
        DocumentAnswer::Full(..) => {}
        other => panic!("the document namespace must invalidate too: {other:?}"),
    }
    // The reverse direction: the document entry accepted the resource-blind
    // `-wc` too, so the stale workspace id must not be answered `Unchanged`.
    match document_pull(&connection, 16, page_uri, Some(workspace_id.clone())) {
        DocumentAnswer::Full(..) => {}
        other => panic!(
            "the document entry must not accept a workspace id whose report \
             changed: {other:?}"
        ),
    }

    // The control: the id handed out *after* the resource moved is a cache hit
    // again — a resource signal that churned on every pull would fail here.
    let control = pull(
        &connection,
        17,
        workspace_params(vec![lsp_types::PreviousResultId {
            uri: uri(page_uri),
            value: fresh_id.clone(),
        }]),
    );
    assert!(
        report_is_unchanged(report_for(&control, page_uri)),
        "the same state re-pulled is still `Unchanged`: {:?}",
        report_for(&control, page_uri)
    );

    // One report, two namespaces: the workspace id is the document id plus its
    // completeness marker, so both carry the same resource content identity.
    assert_ne!(document_id, workspace_id, "the namespaces stay distinct");
    assert_eq!(
        workspace_id,
        format!("{document_id}-wc"),
        "the workspace namespace is the document namespace plus its completeness"
    );

    // Neither id is a process-local counter: a second session over the same
    // bytes derives the same id **even though it rebuilds the resource index
    // before it answers** (opening the same declaration as an overlay is what
    // moves a build counter). This is the restart-stability contract
    // `a_workspace_pull_round_trips_previous_ids_and_follows_an_incremental_change`
    // pins for resource-free projects, now with a resource root present.
    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
    let (connection, handle) = fixture.start();
    let (element_path, _) = fixture.element();
    send_did_open(&connection, element_path, declared);
    send_did_open(&connection, page_path, page_text);
    let restarted = pull(&connection, 18, workspace_params(Vec::new()));
    assert_eq!(
        report_result_id(report_for(&restarted, page_uri)),
        workspace_id,
        "result ids are stable across a restart with a rebuilt resource index"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

// ---------------------------------------------------- resource half scope

/// the minimal reproduction: a duplicate declaration in a module
/// the referencing file cannot see never enters that file's resource half — and
/// the strengthened acceptance alongside it: the same resource change
/// leaves the file's `document_id` and `workspace_id` **byte-identical**, so a
/// client holding either id is answered `Unchanged` instead of being made to
/// re-publish a report nothing in it moved.
///
/// The fixture is deliberately non-vacuous: the sibling module that gains the
/// duplicate *does* report `resource-duplicate`, so the test cannot pass by the
/// duplicate never existing.
#[test]
fn an_unrelated_modules_duplicate_never_enters_another_files_report() {
    let page = "const own = $r('app.string.entry_title');\n";
    let library_text = "export const lib = 1;\n";
    let entry_element = string_element(&[("entry_title", "e")]);
    let unique = string_element(&[("app_name", "App")]);
    let duplicated = string_element(&[("app_name", "App"), ("app_name", "Other")]);
    let scope = string_element(&[("scope_title", "s")]);
    // No HSP edge: `library` is a sibling of `entry`, not a module it can see.
    let fixture = ScopedFixture::new(false, page, library_text, &entry_element, &unique, &scope);
    let (connection, handle) = fixture.start();
    let entry_uri = fixture.source_uri(0);
    let library_uri = fixture.source_uri(1);
    send_did_open(&connection, fixture.source_path(0), page);
    send_did_open(&connection, fixture.source_path(1), library_text);

    // Baseline: entry's report is clean and both namespaces carry its id.
    let document_id = match document_pull(&connection, 10, entry_uri, None) {
        DocumentAnswer::Full(id, items) => {
            assert!(
                diagnostic_codes(&items).is_empty(),
                "the fixture starts clean: {items:?}"
            );
            id
        }
        other => panic!("a first document pull is full: {other:?}"),
    };
    let first = pull(&connection, 11, workspace_params(Vec::new()));
    let workspace_id = report_result_id(report_for(&first, entry_uri));
    assert_eq!(
        workspace_id,
        format!("{document_id}-wc"),
        "the workspace namespace names the same report plus its completeness"
    );

    // The sibling module's string table gains the duplicate. Nothing else
    // moves: not the ETS text, not the project model, not entry's own
    // resources.
    send_did_open(&connection, fixture.element_path(1), &duplicated);

    // Non-vacuous: the duplicate is a real index fact, and the module that owns
    // it publishes it.
    let library_items = match document_pull(&connection, 12, library_uri, None) {
        DocumentAnswer::Full(_, items) => items,
        other => panic!("a fresh library pull is full: {other:?}"),
    };
    assert!(
        diagnostic_codes(&library_items).contains(&"resource-duplicate".to_string()),
        "the owning module reports the duplicate: {library_items:?}"
    );

    // entry's resource half never sees it: the full pull hands back the same
    // document id byte for byte, with the same (empty) items, and the id the
    // client already holds is a cache hit.
    match document_pull(&connection, 13, entry_uri, None) {
        DocumentAnswer::Full(id, items) => {
            assert_eq!(id, document_id, "the document id does not move");
            assert!(
                diagnostic_codes(&items).is_empty(),
                "an unrelated module's duplicate is not a fact about this file: {items:?}"
            );
        }
        other => panic!("a fresh entry pull is full: {other:?}"),
    }
    match document_pull(&connection, 14, entry_uri, Some(document_id.clone())) {
        DocumentAnswer::Unchanged(id) => assert_eq!(id, document_id),
        other => panic!("the unchanged document report is a cache hit: {other:?}"),
    }
    let after = pull(&connection, 15, workspace_params(Vec::new()));
    assert_eq!(
        report_result_id(report_for(&after, entry_uri)),
        workspace_id,
        "the workspace id is byte-identical too"
    );
    let cached = pull(
        &connection,
        16,
        workspace_params(vec![lsp_types::PreviousResultId {
            uri: uri(entry_uri),
            value: workspace_id.clone(),
        }]),
    );
    assert!(
        report_is_unchanged(report_for(&cached, entry_uri)),
        "and it is a cache hit on the workspace entry: {:?}",
        report_for(&cached, entry_uri)
    );

    // Cleanup, the other direction: withdrawing the sibling's duplicate again
    // leaves entry's id exactly where the baseline put it.
    send_did_open(&connection, fixture.element_path(1), &unique);
    match document_pull(&connection, 17, entry_uri, Some(document_id.clone())) {
        DocumentAnswer::Unchanged(id) => assert_eq!(id, document_id),
        other => panic!("the withdrawal is invisible here too: {other:?}"),
    }

    // Non-vacuity of the id assertion: a change entry *can* see must move its
    // id and add the item. Without this control, a server that never moved any
    // resource id at all would satisfy the invariance above.
    send_did_open(
        &connection,
        fixture.element_path(0),
        &string_element(&[("entry_title", "e"), ("entry_title", "other")]),
    );
    match document_pull(&connection, 18, entry_uri, Some(document_id.clone())) {
        DocumentAnswer::Full(id, items) => {
            assert_ne!(id, document_id, "a visible resource change moves the id");
            assert!(
                diagnostic_codes(&items).contains(&"resource-duplicate".to_string()),
                "and the file's own duplicate is reported: {items:?}"
            );
        }
        other => panic!("the visible change invalidates the report: {other:?}"),
    }

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

/// the other polarity: when the referencing file *can* see the
/// module that owns the duplicate — a declared, observed HSP dependency — the
/// duplicate stays in its report. Narrowing the resource half to the visible
/// scopes must never lose a fact the referencing file is entitled to.
#[test]
fn a_visible_dependencys_duplicate_stays_in_the_referencing_files_report() {
    let page = "const shared = $r('app.string.shared');\n";
    let library_text = "export const lib = 1;\n";
    let entry_element = string_element(&[("entry_title", "e")]);
    let duplicated = string_element(&[("shared", "One"), ("shared", "Two")]);
    let scope = string_element(&[("scope_title", "s")]);
    let fixture = ScopedFixture::new(
        true,
        page,
        library_text,
        &entry_element,
        &duplicated,
        &scope,
    );
    let (connection, handle) = fixture.start();
    let entry_uri = fixture.source_uri(0);
    send_did_open(&connection, fixture.source_path(0), page);

    let items = match document_pull(&connection, 10, entry_uri, None) {
        DocumentAnswer::Full(_, items) => items,
        other => panic!("a first document pull is full: {other:?}"),
    };
    let codes = diagnostic_codes(&items);
    assert!(
        codes.contains(&"resource-duplicate".to_string()),
        "the visible dependency's duplicate is reported: {items:?}"
    );
    assert!(
        !codes.contains(&"resource-missing".to_string()),
        "and the referenced name resolved through the dependency: {items:?}"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

///  over the project-level root: `AppScope` is the last tier of every
/// merged answer, so an application-wide duplicate is visible from every module
/// — narrowing must not drop it either.
#[test]
fn an_app_scope_duplicate_is_reported_from_a_module_that_does_not_own_it() {
    let page = "const own = $r('app.string.entry_title');\n";
    let library_text = "export const lib = 1;\n";
    let entry_element = string_element(&[("entry_title", "e")]);
    let library_element = string_element(&[("lib_title", "l")]);
    let duplicated = string_element(&[("scope_title", "One"), ("scope_title", "Two")]);
    let fixture = ScopedFixture::new(
        false,
        page,
        library_text,
        &entry_element,
        &library_element,
        &duplicated,
    );
    let (connection, handle) = fixture.start();
    let entry_uri = fixture.source_uri(0);
    send_did_open(&connection, fixture.source_path(0), page);

    let items = match document_pull(&connection, 10, entry_uri, None) {
        DocumentAnswer::Full(_, items) => items,
        other => panic!("a first document pull is full: {other:?}"),
    };
    assert!(
        diagnostic_codes(&items).contains(&"resource-duplicate".to_string()),
        "the project-level duplicate is visible from a module that does not own it: {items:?}"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

// ------------------------------------------------------------------ failure

/// A cancelled pull over a large project is answered `RequestCanceled`, streams
/// no chunk, and still ends its work-done stream.
#[test]
fn a_cancelled_workspace_pull_is_answered_request_canceled() {
    // Large enough that the target loop is still running when the cancel lands
    // in the state owner's queue: the request is spawned, then the very next
    // frame the server reads is the cancellation.
    let texts: Vec<(String, String)> = (0..800)
        .map(|index| {
            (
                format!("f{index:03}.ets"),
                format!("const v{index} = {index};\n"),
            )
        })
        .collect();
    let borrowed: Vec<(&str, &str)> = texts
        .iter()
        .map(|(name, text)| (name.as_str(), text.as_str()))
        .collect();
    let fixture = Fixture::new(&borrowed);
    let (connection, handle) = fixture.start();

    connection
        .sender
        .send(request(
            10,
            "workspace/diagnostic",
            lsp_types::WorkspaceDiagnosticParams {
                identifier: None,
                previous_result_ids: Vec::new(),
                work_done_progress_params: lsp_types::WorkDoneProgressParams {
                    work_done_token: Some(lsp_types::NumberOrString::Number(1)),
                },
                partial_result_params: lsp_types::PartialResultParams {
                    partial_result_token: Some(lsp_types::NumberOrString::Number(2)),
                },
            },
        ))
        .unwrap();
    connection
        .sender
        .send(notify(
            "$/cancelRequest",
            lsp_types::CancelParams {
                id: lsp_types::NumberOrString::Number(10),
            },
        ))
        .unwrap();

    let mut chunks = 0usize;
    let mut ends = 0usize;
    let mut progressed_starts = 0usize;
    let error = loop {
        let message = connection
            .receiver
            .recv_timeout(FRAME_WAIT)
            .unwrap_or_else(|error| panic!("no frame arrived within {FRAME_WAIT:?}: {error}"));
        match message {
            lsp_server::Message::Notification(notification)
                if notification.method == "$/progress" =>
            {
                let value = notification.params["value"].clone();
                if value.get("items").is_some() {
                    chunks += 1;
                }
                if value["kind"] == "begin" {
                    progressed_starts += 1;
                }
                if value["kind"] == "end" {
                    ends += 1;
                }
            }
            lsp_server::Message::Response(response)
                if response.id == lsp_server::RequestId::from(10) =>
            {
                break response
                    .response_result
                    .expect_err("a cancelled pull fails");
            }
            _ => {}
        }
    };
    assert_eq!(
        error.code,
        lsp_server::ErrorCode::RequestCanceled as i32,
        "a cancelled pull is RequestCanceled: {error:?}"
    );
    assert_eq!(chunks, 0, "a cancelled pull streams no partial result");
    // A cancellation may land before the pull's compute starts — the state
    // owner spawns the job and then reads the cancellation it already queued —
    // in which case no progress stream was opened at all. What must never
    // happen is an *opened* stream that never ends. The mid-computation case,
    // where the stream is open when the cancel lands, is pinned
    // deterministically by
    // `features::diagnostics::tests::a_cancelled_workspace_pull_reports_cancellation_and_ends_progress`.
    let starts = progressed_starts;
    assert!(
        starts == 0 || ends == 1,
        "an opened work-done stream ends exactly once (starts={starts}, ends={ends})"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

/// A spent read budget is a **partial** report: the published targets are
/// reported, the ids say partial, and the client is told which axis is short.
#[test]
fn a_spent_load_budget_is_reported_as_a_partial_workspace_report() {
    let fixture = Fixture::new(&[
        ("Index.ets", "const value = 1;\n"),
        ("A.ets", "const a = 1;\n"),
        ("B.ets", "const b = 1;\n"),
        ("C.ets", "const c = 1;\n"),
        ("D.ets", "const d = 1;\n"),
    ]);
    let budget = LoadBudget {
        max_files: 2,
        ..LoadBudget::default()
    };
    let (connection, handle) = fixture.start_with(budget);

    let frames = pull_frames(
        &connection,
        10,
        lsp_types::WorkspaceDiagnosticParams {
            identifier: None,
            previous_result_ids: Vec::new(),
            work_done_progress_params: lsp_types::WorkDoneProgressParams {
                work_done_token: Some(lsp_types::NumberOrString::Number(1)),
            },
            partial_result_params: lsp_types::PartialResultParams::default(),
        },
    );
    let reports = frames.report.clone().expect("a report");
    assert!(
        !reports.is_empty() && reports.len() < 5,
        "the truncated load's published targets are reported, and only they: {}",
        reports.len()
    );
    assert!(
        reports
            .iter()
            .all(|report| report_result_id(report).ends_with("-wp")),
        "every id is marked partial: {:?}",
        reports.iter().map(report_result_id).collect::<Vec<_>>()
    );
    assert!(
        frames.logs.iter().any(|log| log.contains("partial")),
        "the scope statement says partial: {:?}",
        frames.logs
    );
    assert!(
        work_done(&frames, 1)
            .last()
            .and_then(|value| value["message"].as_str())
            .is_some_and(|message| message.contains("partial")),
        "the work-done end states the incompleteness"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

/// The plan is the retained enumeration, so a target nobody enumerated is
/// reported only when it is open — a file the watcher created after the load
/// appears as an open target and the report stays honest about the
/// enumeration.
#[test]
fn an_open_file_outside_the_enumeration_is_still_reported() {
    let fixture = Fixture::new(&[("Index.ets", "const value = 1;\n")]);
    let (connection, handle) = fixture.start();

    // A scratch buffer outside the project's source roots, never enumerated.
    let scratch = fixture._temp.path().join("scratch/Scratch.ets");
    std::fs::create_dir_all(scratch.parent().expect("parent")).expect("scratch dir");
    let scratch_text = "const scratch = 1;\n";
    std::fs::write(&scratch, scratch_text).expect("scratch file");
    let scratch_uri = arkts_lsp::text::path_to_uri(&scratch);
    connection
        .sender
        .send(notify(
            "textDocument/didOpen",
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: uri(&scratch_uri),
                    language_id: "arkts".to_string(),
                    version: 1,
                    text: scratch_text.to_string(),
                },
            },
        ))
        .unwrap();

    let reports = pull(&connection, 10, workspace_params(Vec::new()));
    let mut uris: Vec<&str> = reports.iter().map(report_uri).collect();
    uris.sort_unstable();
    let mut expected = vec![scratch_uri.as_str(), fixture.uri(0)];
    expected.sort_unstable();
    assert_eq!(uris, expected, "the open outside file is reported too");

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}
