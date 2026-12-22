// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! a workspace with no project manifest is served as a **bounded
//! detached file service**, over a real `initialize → didOpen → query` session.
//!
//! Before this change the native entry refused such a workspace *before* the
//! transport existed (the hapx CLI) or answered `initialize` with an error (the
//! server), so a directory of loose `.ets` files could not be edited at all.
//! The acceptance this file measures:
//!
//! * no manifest **and** no SDK still complete the handshake — detached, with
//!   the reason reported on the wire;
//! * the detached baseline answers the file-local capabilities (syntax
//!   diagnostics, document symbols, in-file hover/definition) and does **not**
//!   fabricate project answers;
//! * diagnostics that would only be *deterministic* because the project context
//!   is missing (an unresolved import, an unknown name) are suppressed rather
//!   than reported;
//! * `--discovery=explicit` with no explicit project, and `auto` over an empty
//!   directory, both reach the same detached service — disabling exploration is
//!   not disabling the language service;
//! * a project that is missing only its optional `oh-package.json5` still
//!   serves as a **project**;
//! * two independent documents share no implicit globals, and closing one
//!   retracts the diagnostics it produced.
//!
//! Every session runs on an in-memory `lsp_server::Connection` with a
//! `MemLoaderIo` provider, so nothing here reads a user directory, an SDK or a
//! build tool.

use std::path::Path;
use std::sync::Arc;

use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::{DiscoveryConfig, DiscoveryMode, DiscoveryPreferences, ServerConfig};
use arkts_lsp_test_support::protocol::{
    did_change, did_close, did_open, document_diagnostic_request, notify, receive_response,
    recv_until, request, shutdown_session, spawn_server_with_io, uri_of,
};
use lsp_server::{Connection, Message};
use serde_json::{Value, json};

// ------------------------------------------------------------------ helpers

const INITIALIZE_ID: i32 = 1;
const DID_OPEN: i32 = 1;

/// An in-memory session whose workspace root is `root` and whose SDK root does
/// not exist — the "no SDK" half of the acceptance, exercised by every test
/// here unless one overrides it.
fn session(
    root: &Path,
    discovery: DiscoveryConfig,
) -> (Connection, std::thread::JoinHandle<anyhow::Result<()>>) {
    let cache = root.join(".hapx-cache");
    std::fs::create_dir_all(&cache).expect("cache root");
    let config = ServerConfig::new(root.to_path_buf(), root.join(".hapx-sdk"), cache)
        .with_discovery(discovery);
    spawn_server_with_io(config, Arc::new(MemLoaderIo::new()))
}

fn initialize_params_with_options(folders: Option<&[&Path]>, options: Option<Value>) -> Value {
    let mut params = initialize_params(folders);
    if let Some(options) = options {
        params["initializationOptions"] = options;
    }
    params
}

fn initialize_params(folders: Option<&[&Path]>) -> Value {
    let workspace_folders = folders.map(|folders| {
        folders
            .iter()
            .enumerate()
            .map(|(index, folder)| {
                json!({ "uri": uri_of(folder).as_str(), "name": format!("ws{index}") })
            })
            .collect::<Vec<_>>()
    });
    json!({
        "capabilities": {},
        "workspaceFolders": workspace_folders,
    })
}

/// Complete the handshake and return the `initialize` result. Panics if the
/// server refuses — every workspace in this file is one it must serve.
fn session_with_preferences(
    root: &Path,
    preferences: DiscoveryPreferences,
) -> (Connection, std::thread::JoinHandle<anyhow::Result<()>>) {
    let cache = root.join(".hapx-cache");
    std::fs::create_dir_all(&cache).expect("cache root");
    let config = ServerConfig::new(root.to_path_buf(), root.join(".hapx-sdk"), cache)
        .with_discovery_preferences(preferences);
    spawn_server_with_io(config, Arc::new(MemLoaderIo::new()))
}

fn handshake_with_options(
    client: &Connection,
    folders: Option<&[&Path]>,
    options: Option<Value>,
) -> Value {
    client
        .sender
        .send(request(
            INITIALIZE_ID,
            "initialize",
            initialize_params_with_options(folders, options),
        ))
        .expect("send initialize");
    let result = receive_response(client, INITIALIZE_ID)
        .response_result
        .unwrap_or_else(|error| panic!("the workspace must initialize: {error:?}"));
    client
        .sender
        .send(notify("initialized", lsp_types::InitializedParams {}))
        .expect("send initialized");
    result
}

fn handshake(client: &Connection, folders: Option<&[&Path]>) -> Value {
    client
        .sender
        .send(request(
            INITIALIZE_ID,
            "initialize",
            initialize_params(folders),
        ))
        .expect("send initialize");
    let result = receive_response(client, INITIALIZE_ID)
        .response_result
        .unwrap_or_else(|error| panic!("the workspace must initialize detached: {error:?}"));
    client
        .sender
        .send(notify("initialized", lsp_types::InitializedParams {}))
        .expect("send initialized");
    result
}

/// The one degrade notice a detached session sends its client after the
/// handshake.
///
/// It is the *only* thing the server puts on the wire about its resolution: the
/// full `hapx-lsp discovery` report is the `--verbose` line on stderr and a
/// healthy session says nothing at all, so what this reads is exactly what a
/// client of a detached session sees.
fn degrade_notice(client: &Connection) -> String {
    let message = recv_until(client, |message| {
        matches!(
            message,
            Message::Notification(notification)
                if notification.method == "window/logMessage"
                    && notification
                        .params
                        .get("message")
                        .and_then(Value::as_str)
                        .is_some_and(|text| text.contains("as a detached file service"))
        )
    });
    let Message::Notification(notification) = message else {
        unreachable!("recv_until matched a logMessage")
    };
    notification
        .params
        .get("message")
        .and_then(Value::as_str)
        .expect("logMessage carries a message")
        .to_owned()
}

/// Every notice an **attached** session puts on the wire in the bounded window
/// after the handshake.
///
/// The server sends what it has to say immediately after the `initialize`
/// answer, before it reads another message, so by the time the handshake has
/// returned the channel is either already carrying them or never will. The
/// window is drained once rather than probed notice by notice: the two notices
/// an attached session can send — the SDK-context one (, review
/// finding 6) and the detached one it must *never* send — have to be judged
/// together, or reading one would consume the evidence for the other.
fn attached_notices(client: &Connection) -> Vec<String> {
    let mut out = Vec::new();
    while let Ok(message) = client
        .receiver
        .recv_timeout(std::time::Duration::from_millis(250))
    {
        if let Message::Notification(notification) = message
            && notification.method == "window/logMessage"
            && let Some(text) = notification.params.get("message").and_then(Value::as_str)
        {
            out.push(text.to_owned());
        }
    }
    out
}

fn open(client: &Connection, path: &Path, text: &str) {
    client
        .sender
        .send(did_open(
            &arkts_lsp::text::path_to_uri(path),
            DID_OPEN,
            text,
        ))
        .expect("send didOpen");
}

fn diagnostics(client: &Connection, id: i32, path: &Path) -> Vec<lsp_types::Diagnostic> {
    client
        .sender
        .send(document_diagnostic_request(
            id,
            &arkts_lsp::text::path_to_uri(path),
            None,
        ))
        .expect("send textDocument/diagnostic");
    let value = receive_response(client, id)
        .response_result
        .expect("a document diagnostic report");
    let report: lsp_types::DocumentDiagnosticReportResult =
        serde_json::from_value(value).expect("diagnostic report shape");
    match report {
        lsp_types::DocumentDiagnosticReportResult::Report(
            lsp_types::DocumentDiagnosticReport::Full(full),
        ) => full.full_document_diagnostic_report.items,
        other => panic!("expected a full report, got {other:?}"),
    }
}

fn messages(diagnostics: &[lsp_types::Diagnostic]) -> Vec<String> {
    diagnostics
        .iter()
        .map(|diagnostic| diagnostic.message.clone())
        .collect()
}

/// A detached workspace holding one loose `.ets` file, plus the file's path.
struct LooseWorkspace {
    _temp: tempfile::TempDir,
    root: std::path::PathBuf,
    page: std::path::PathBuf,
}

fn loose_workspace() -> LooseWorkspace {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let page = root.join("pages/Index.ets");
    std::fs::create_dir_all(page.parent().expect("pages dir")).expect("pages dir");
    std::fs::write(&page, "const value = 1;\n").expect("page");
    LooseWorkspace {
        root,
        page,
        _temp: temp,
    }
}

// ------------------------------------------------------- detached baseline

/// No manifest, no SDK: the handshake completes, the reason is on the wire, and
/// the file-local capabilities answer for an opened document.
#[test]
fn a_manifestless_workspace_initializes_detached_and_serves_the_file() {
    let workspace = loose_workspace();
    let (client, handle) = session(&workspace.root, DiscoveryConfig::default());

    let result = handshake(&client, Some(&[&workspace.root]));
    assert_eq!(result["serverInfo"]["name"], json!("arkts-lsp"));
    // The baseline capabilities a file service still offers.
    assert!(result["capabilities"]["documentSymbolProvider"].is_boolean());

    let report = degrade_notice(&client);
    println!("DETACHED degrade notice: {report}");
    assert!(
        report.contains(&workspace.root.display().to_string()),
        "the notice names the root it serves: {report}"
    );
    assert!(
        report.contains("no readable build-profile.json5 was found"),
        "the notice names what was missing: {report}"
    );
    assert!(
        report.contains("scan depth 8"),
        "the notice names the depth the search ran: {report}"
    );
    assert!(
        report.contains("Pass --project-path <project root> to attach a project."),
        "the notice says how to attach a project: {report}"
    );

    // A syntax error is reported from the opened text alone.
    let broken = "const value: number = ;\n";
    open(&client, &workspace.page, broken);
    let items = diagnostics(&client, 2, &workspace.page);
    println!("DETACHED syntax diagnostics: {items:#?}");
    assert!(
        !items.is_empty(),
        "a syntax error in an opened loose file is reported"
    );

    // Document symbols come from the document itself.
    client
        .sender
        .send(request(
            3,
            "textDocument/documentSymbol",
            json!({ "textDocument": { "uri": arkts_lsp::text::path_to_uri(&workspace.page) } }),
        ))
        .expect("send documentSymbol");
    let symbols = receive_response(&client, 3)
        .response_result
        .expect("documentSymbol answers");
    println!("DETACHED document symbols: {symbols}");
    assert!(
        symbols.to_string().contains("value"),
        "the document's own declaration is a symbol: {symbols}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// An empty workspace root is not an error either: the session serves the
/// directory (and whatever is opened in it) detached.
#[test]
fn an_empty_workspace_initializes_detached() {
    let temp = tempfile::tempdir().expect("tempdir");
    let (client, handle) = session(temp.path(), DiscoveryConfig::default());

    let result = handshake(&client, Some(&[temp.path()]));
    assert_eq!(result["serverInfo"]["name"], json!("arkts-lsp"));
    let notice = degrade_notice(&client);
    assert!(
        notice.contains("as a detached file service"),
        "an empty root is served, not refused: {notice}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// With no workspace advertised at all, the plan's configured root is the
/// fallback — and it is still served detached.
#[test]
fn a_session_without_an_advertised_workspace_uses_the_configured_root() {
    let workspace = loose_workspace();
    let (client, handle) = session(&workspace.root, DiscoveryConfig::default());

    handshake(&client, None);
    let notice = degrade_notice(&client);
    println!("DETACHED configured-root notice: {notice}");
    assert!(
        notice.contains("<session root (path omitted)>"),
        "the trace names the configured root as a category: {notice}"
    );
    assert!(
        !notice.contains(&workspace.root.display().to_string()),
        "the configured root is not echoed to a client that never sent it: {notice}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// `--discovery=explicit` with no `--project-path` is a detached file service,
/// not a refusal (acceptance: disabling exploration is not disabling the
/// service).
#[test]
fn explicit_discovery_without_projects_serves_the_workspace_detached() {
    let workspace = loose_workspace();
    let discovery = DiscoveryConfig::new(DiscoveryMode::Explicit, 8, 16, Vec::new())
        .expect("a valid explicit policy");
    let (client, handle) = session(&workspace.root, discovery);

    handshake(&client, Some(&[&workspace.root]));
    let notice = degrade_notice(&client);
    println!("DETACHED explicit notice: {notice}");
    assert!(
        notice.contains("discovery is `explicit` and no --project-path was given"),
        "the notice names the policy that produced the detached session: {notice}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

// ------------------------------------------------- context-missing false positives

/// A missing import and an unknown name are *context-missing*, not facts about
/// the code: in a detached session they must not be reported as deterministic
/// findings, while a real syntax error in the same file still is.
#[test]
fn context_missing_findings_are_suppressed_in_a_detached_session() {
    let workspace = loose_workspace();
    let (client, handle) = session(&workspace.root, DiscoveryConfig::default());
    handshake(&client, Some(&[&workspace.root]));
    let _ = degrade_notice(&client);

    // `nowhere` is imported from a package this session cannot load, and
    // `UnknownType` is declared nowhere. Both would be hard errors with the
    // project context; here they are context the session never had.
    let text = "import { nowhere } from 'no-such-package';\n\
                const value: UnknownType = nowhere;\n\
                const broken: number = ;\n";
    open(&client, &workspace.page, text);
    let items = diagnostics(&client, 2, &workspace.page);
    let reported = messages(&items);
    println!("DETACHED suppression diagnostics: {reported:#?}");

    for message in &reported {
        assert!(
            !message.contains("Cannot find name"),
            "an unknown name is context-missing, not a finding: {message}"
        );
        assert!(
            !message.to_lowercase().contains("cannot find module"),
            "an unloadable import is context-missing, not a finding: {message}"
        );
    }
    assert!(
        !items.is_empty(),
        "the syntax error in the same file is still reported: {reported:?}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

// ----------------------------------------------------- project-mode boundary

/// A valid project whose only optional manifest is absent still serves as a
/// **project** — a missing `oh-package.json5` must not be mistaken for "no
/// project here".
///
/// The protocol-level evidence is the absence of the *detached* notice: a
/// session that attached a project never explains a detached file service. This
/// fixture also has no SDK, so the one notice it may send is the SDK-context one
/// — an attached session's own degradation, never the detached one. The
/// field-level claim (`scope=attached`, `scope-source=workspace-root`) is pinned
/// where the report is built, in `project/scope.rs`.
#[test]
fn a_project_missing_only_oh_package_still_serves_as_a_project() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    std::fs::write(root.join("build-profile.json5"), "{ \"modules\": [] }\n").expect("manifest");

    let (client, handle) = session(&root, DiscoveryConfig::default());
    handshake(&client, Some(&[&root]));
    let notices = attached_notices(&client);
    assert!(
        notices
            .iter()
            .any(|notice| notice.contains("indexed no SDK package")),
        "an attached session's own degradation is the SDK context it never read: {notices:?}"
    );
    assert!(
        !notices
            .iter()
            .any(|notice| notice.contains("as a detached file service")),
        "a session that attached a project never explains a detached file service: {notices:?}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// A `build-profile.json5` that exists but cannot be parsed is reported at
/// `initialize`, never served as a detached session.
#[test]
fn a_corrupt_manifest_is_reported_rather_than_degraded() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    std::fs::write(root.join("build-profile.json5"), "{ this is not json5").expect("manifest");

    let (client, handle) = session(&root, DiscoveryConfig::default());
    client
        .sender
        .send(request(
            INITIALIZE_ID,
            "initialize",
            initialize_params(Some(&[&root])),
        ))
        .expect("send initialize");
    let error = receive_response(&client, INITIALIZE_ID)
        .response_result
        .expect_err("a broken manifest is an error, not a detached session");
    println!("CORRUPT manifest error: {error:?}");
    assert_eq!(
        error.code,
        lsp_server::ErrorCode::InternalError as i32,
        "the client sent a valid workspace; the broken manifest is the server's to report: {error:?}"
    );
    assert!(error.message.contains("build-profile.json5"), "{error:?}");
    assert!(error.message.contains("broken"), "{error:?}");
    assert!(
        error
            .message
            .contains("rather than served as a detached file service"),
        "the diagnosis says why a broken project is not silently degraded: {error:?}"
    );

    let outcome = handle.join().expect("the server thread must not panic");
    assert!(
        outcome.is_err(),
        "a refused initialize stops the session with that reason: {outcome:?}"
    );
}

// ------------------------------------------------- document lifecycle
/// Two independent loose documents share no implicit globals: a name declared
/// in one is not resolvable from the other.
#[test]
fn independent_documents_share_no_implicit_globals() {
    let workspace = loose_workspace();
    let other = workspace.root.join("pages/Other.ets");
    let (client, handle) = session(&workspace.root, DiscoveryConfig::default());
    handshake(&client, Some(&[&workspace.root]));
    let _ = degrade_notice(&client);

    open(&client, &workspace.page, "const shared = 1;\n");
    open(&client, &other, "const copy = shared;\n");

    // From `Other.ets`, `shared` is not a definition anywhere: the documents are
    // analysed independently.
    client
        .sender
        .send(request(
            4,
            "textDocument/definition",
            json!({
                "textDocument": { "uri": arkts_lsp::text::path_to_uri(&other) },
                "position": { "line": 0, "character": 13 },
            }),
        ))
        .expect("send definition");
    let definition = receive_response(&client, 4)
        .response_result
        .expect("definition answers");
    println!("DETACHED cross-document definition: {definition}");
    assert!(
        definition.is_null(),
        "no implicit cross-document global is visible: {definition}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// Closing a document retracts the diagnostics it produced: the next pull for
/// that URI reports nothing.
#[test]
fn closing_a_document_retracts_its_diagnostics() {
    let workspace = loose_workspace();
    let (client, handle) = session(&workspace.root, DiscoveryConfig::default());
    handshake(&client, Some(&[&workspace.root]));
    let _ = degrade_notice(&client);

    open(&client, &workspace.page, "const broken: number = ;\n");
    let before = diagnostics(&client, 2, &workspace.page);
    assert!(
        !before.is_empty(),
        "the open document reports its syntax error"
    );

    client
        .sender
        .send(did_close(&arkts_lsp::text::path_to_uri(&workspace.page)))
        .expect("send didClose");
    let after = diagnostics(&client, 3, &workspace.page);
    println!("DETACHED after close: {after:#?}");
    assert!(
        after.is_empty(),
        "a closed loose file has no diagnostics to report: {after:?}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

// ----------------------------------------------------------- detached baseline

/// The file-local capabilities the degrade statement promises answer for a loose
/// document with **no** project behind it: definition and hover within the file,
/// completion from the document's own text, and semantic tokens over the opened
/// range. None of these may need a project, and none may be refused.
#[test]
fn the_detached_baseline_answers_in_file_navigation_and_completion() {
    let workspace = loose_workspace();
    let (client, handle) = session(&workspace.root, DiscoveryConfig::default());
    handshake(&client, Some(&[&workspace.root]));
    let _ = degrade_notice(&client);

    // `base` is declared on line 0 and used twice on line 1; the use is the
    // query position, and the answer is the declaration in the same file.
    let text = "const base = 1;\nconst doubled = base + base;\n";
    open(&client, &workspace.page, text);
    let uri = arkts_lsp::text::path_to_uri(&workspace.page);
    let position = |id: i32, method: &str, line: u32, character: u32| {
        request(
            id,
            method,
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": line, "character": character },
            }),
        )
    };

    client
        .sender
        .send(position(2, "textDocument/definition", 1, 17))
        .expect("send definition");
    let definition = receive_response(&client, 2)
        .response_result
        .expect("in-file definition answers");
    println!("DETACHED in-file definition: {definition}");
    assert!(
        definition.to_string().contains(&uri),
        "definition resolves inside the opened file: {definition}"
    );

    client
        .sender
        .send(position(3, "textDocument/hover", 1, 17))
        .expect("send hover");
    let hover = receive_response(&client, 3)
        .response_result
        .expect("in-file hover answers");
    println!("DETACHED in-file hover: {hover}");
    assert!(!hover.is_null(), "hover on a use resolves: {hover}");

    client
        .sender
        .send(position(4, "textDocument/completion", 1, 17))
        .expect("send completion");
    let completion = receive_response(&client, 4)
        .response_result
        .expect("in-file completion answers rather than failing");
    let items = completion
        .get("items")
        .and_then(Value::as_array)
        .or_else(|| completion.as_array())
        .unwrap_or_else(|| panic!("completion is a list: {completion}"));
    println!("DETACHED in-file completion items: {}", items.len());
    assert!(
        items
            .iter()
            .any(|item| item["label"].as_str().is_some_and(|l| l.contains("base"))),
        "the document's own declaration is offered: {completion}"
    );

    client
        .sender
        .send(request(
            5,
            "textDocument/semanticTokens/full",
            json!({ "textDocument": { "uri": uri } }),
        ))
        .expect("send semantic tokens");
    let tokens = receive_response(&client, 5)
        .response_result
        .expect("semantic tokens answer");
    println!("DETACHED semantic tokens: {tokens}");
    assert!(
        tokens["data"]
            .as_array()
            .is_some_and(|data| !data.is_empty()),
        "semantic tokens cover the opened document: {tokens}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// The detached report is versioned like a project one: a client that holds the
/// current id is answered `Unchanged`, an edit produces a new id, and passing
/// the stale id back gets a full report rather than a silent `Unchanged`.
#[test]
fn a_detached_report_is_versioned_and_updates_when_the_document_changes() {
    let workspace = loose_workspace();
    let (client, handle) = session(&workspace.root, DiscoveryConfig::default());
    handshake(&client, Some(&[&workspace.root]));
    let _ = degrade_notice(&client);

    let uri = arkts_lsp::text::path_to_uri(&workspace.page);
    open(&client, &workspace.page, "const value = 1;\n");

    let report = |id: i32, previous: Option<&str>, client: &Connection| {
        client
            .sender
            .send(document_diagnostic_request(id, &uri, previous))
            .expect("send textDocument/diagnostic");
        receive_response(client, id)
            .response_result
            .expect("a document diagnostic report")
    };

    let first = report(2, None, &client);
    let first_id = first["resultId"]
        .as_str()
        .expect("a full report carries a result id")
        .to_owned();
    assert_eq!(
        first["kind"], "full",
        "the first pull is a full report: {first}"
    );

    // The same id the client holds: nothing changed, so nothing is re-sent.
    let unchanged = report(3, Some(&first_id), &client);
    assert_eq!(
        unchanged["kind"], "unchanged",
        "a current id is answered `Unchanged`: {unchanged}"
    );

    // A change to the text invalidates the report.
    client
        .sender
        .send(did_change(
            &uri,
            2,
            vec![lsp_types::TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "const value: number = ;\n".to_owned(),
            }],
        ))
        .expect("send didChange");
    let after = report(4, Some(&first_id), &client);
    let after_id = after["resultId"]
        .as_str()
        .expect("the changed report carries a result id")
        .to_owned();
    println!("DETACHED result ids: before={first_id} after={after_id}");
    assert_eq!(
        after["kind"], "full",
        "a stale id is re-answered in full: {after}"
    );
    assert_ne!(
        after_id, first_id,
        "an edited document has a new result id: {after}"
    );
    assert!(
        !after["items"].as_array().expect("items").is_empty(),
        "the edit's syntax error is in the report: {after}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// A detached session is a *file* service: it neither builds nor installs. No
/// `node_modules`/`oh_modules`, no `build`/`.hvigor`, no cargo `target` appears
/// in the workspace from opening and querying a loose file.
#[test]
fn a_detached_session_builds_and_installs_nothing_in_the_workspace() {
    let workspace = loose_workspace();
    let (client, handle) = session(&workspace.root, DiscoveryConfig::default());
    handshake(&client, Some(&[&workspace.root]));
    let _ = degrade_notice(&client);

    open(
        &client,
        &workspace.page,
        "const value = 1;\nconst other = value;\n",
    );
    let _ = diagnostics(&client, 2, &workspace.page);

    // The build/install artifacts a project-mode session could produce.
    for artifact in [
        "node_modules",
        "oh_modules",
        "build",
        ".hvigor",
        "hvigor",
        "oh-package-lock.json5",
        "target",
    ] {
        assert!(
            !workspace.root.join(artifact).exists(),
            "a detached session must not create {artifact} (acceptance: no build, no install)"
        );
    }

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// The answers that describe a whole project are **bounded to the documents the
/// session holds** in a detached session: not guessed, and not refused either.
/// References, prepare-rename and rename all answer, and every location they
/// return is in the opened file; a workspace pull plans the open buffers and
/// nothing else. This is the behaviour the degrade statement promises.
#[test]
fn project_wide_answers_are_bounded_to_the_documents_the_session_holds() {
    let workspace = loose_workspace();
    let (client, handle) = session(&workspace.root, DiscoveryConfig::default());
    handshake(&client, Some(&[&workspace.root]));
    let _ = degrade_notice(&client);

    let uri = arkts_lsp::text::path_to_uri(&workspace.page);
    open(
        &client,
        &workspace.page,
        "const base = 1;\nconst doubled = base + base;\n",
    );
    let at = |id: i32, method: &str| {
        request(
            id,
            method,
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": 1, "character": 17 },
            }),
        )
    };

    // Declaration plus the two uses on line 1 — all in the one open document.
    client
        .sender
        .send(request(
            2,
            "textDocument/references",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": 1, "character": 17 },
                "context": { "includeDeclaration": true },
            }),
        ))
        .expect("send references");
    let locations = receive_response(&client, 2)
        .response_result
        .expect("references answers");
    println!("DETACHED references: {locations}");
    let locations = locations.as_array().expect("a location list");
    assert_eq!(locations.len(), 3, "declaration + two uses: {locations:?}");
    assert!(
        locations
            .iter()
            .all(|location| location["uri"] == json!(uri)),
        "every reference is in the document the session holds: {locations:?}"
    );

    client
        .sender
        .send(at(3, "textDocument/prepareRename"))
        .expect("send prepareRename");
    let prepare = receive_response(&client, 3)
        .response_result
        .expect("prepareRename answers for an in-file symbol");
    println!("DETACHED prepareRename: {prepare}");
    assert_eq!(prepare["placeholder"], json!("base"), "{prepare}");

    client
        .sender
        .send(request(
            4,
            "textDocument/rename",
            json!({
                "textDocument": { "uri": uri },
                "position": { "line": 1, "character": 17 },
                "newName": "renamed",
            }),
        ))
        .expect("send rename");
    let rename = receive_response(&client, 4)
        .response_result
        .expect("rename answers");
    println!("DETACHED rename: {rename}");
    let changes = rename["changes"].clone();
    let edited: Vec<&String> = changes
        .as_object()
        .expect("a per-file changes map")
        .keys()
        .collect();
    assert_eq!(
        edited,
        vec![&uri],
        "the rename edits only the open file: {changes}"
    );

    client
        .sender
        .send(request(
            5,
            "workspace/diagnostic",
            json!({ "previousResultIds": [] }),
        ))
        .expect("send workspace/diagnostic");
    let workspace_report = receive_response(&client, 5)
        .response_result
        .expect("workspace/diagnostic answers with the open buffers");
    println!("DETACHED workspace/diagnostic: {workspace_report}");
    let items = workspace_report["items"]
        .as_array()
        .expect("a per-document item list");
    assert_eq!(
        items.len(),
        1,
        "the plan is the one open document, not the project: {workspace_report}"
    );
    assert_eq!(items[0]["uri"], json!(uri), "{workspace_report}");

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

// ---------------------------------------- an attached project with no usable SDK

/// `build-profile.json5` + one module: the smallest manifest set the real
/// project loader accepts, the same shape `r1_server_preload.rs` drives.
const ATTACHED_BUILD_PROFILE: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n";
const ATTACHED_MODULE_MANIFEST: &str = "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n";

/// The **attached** session with no discoverable SDK ( made this
/// state reachable: before it, no installation was a startup error, so an
/// attached session's `Full` profile always ran over an SDK model that had
/// observed an ambient surface).
///
/// Two claims, at the protocol edge:
///
/// * the session must not accuse the file of names it cannot prove unbound — an
///   SDK global this session never observed is context-missing, not a finding.
///   The unresolved-name report is gated on having observed an ambient surface
///   and this session observed none, so it stays silent;
/// * the session must say that it indexed no SDK package, because the findings
///   the *shared* pipeline still produces in that state are missing context
///   rather than facts about the project: a bare `@ohos.*` specifier is
///   `NotFound` for a model with no package, exactly as
///   `unit_diagnostics.rs` pins for `SdkModel::empty()`, and the notice is what
///   keeps that from reading as a statement about the code.
#[test]
fn an_attached_project_without_a_discoverable_sdk_accuses_no_ambient_names() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("source root");
    std::fs::write(root.join("build-profile.json5"), ATTACHED_BUILD_PROFILE).expect("manifest");
    std::fs::write(
        root.join("entry/src/main/module.json5"),
        ATTACHED_MODULE_MANIFEST,
    )
    .expect("module manifest");

    // `console` is an SDK global, `UnknownType` and the imports are context this
    // session has no way to resolve, and the last line is a real syntax error so
    // the report cannot be empty for the wrong reason.
    let page = ets.join("pages/Index.ets");
    let text = "import { nowhere } from 'no-such-package';\n\
                import { UIAbility } from '@ohos.app.ability.UIAbility';\n\
                const value: UnknownType = 1;\n\
                console.log(value);\n\
                const broken: number = ;\n";
    std::fs::write(&page, text).expect("page");

    let (client, handle) = session(&root, DiscoveryConfig::default());
    handshake(&client, Some(&[&root]));
    let notices = attached_notices(&client);
    assert!(
        !notices
            .iter()
            .any(|notice| notice.contains("as a detached file service")),
        "this session attached a project: {notices:?}"
    );
    let notice = notices
        .iter()
        .find(|notice| notice.contains("indexed no SDK package"))
        .unwrap_or_else(|| panic!("the session names the missing SDK context: {notices:?}"));
    assert!(
        notice.contains("hapx toolchain"),
        "and how to give the session that context: {notice}"
    );

    open(&client, &page, text);
    let items = diagnostics(&client, 2, &page);
    let reported = messages(&items);
    println!("ATTACHED-NO-SDK diagnostics: {reported:#?}");

    for message in &reported {
        assert!(
            !message.contains("Cannot find name"),
            "an unobserved SDK global is context-missing, not a finding: {message}"
        );
    }
    assert!(
        reported
            .iter()
            .any(|message| message.contains("cannot resolve module '@ohos.app.ability.UIAbility'")),
        "the shared pipeline's own contract for a model with no package, announced by the \
         notice above rather than presented silently: {reported:?}"
    );
    assert!(
        !items.is_empty(),
        "the syntax error in the same file is still reported: {reported:?}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

// ------------------------------------------- client discovery configuration

/// Write a minimal project-level manifest for `root`.
fn write_project(root: &Path) {
    std::fs::create_dir_all(root).expect("project dir");
    std::fs::write(
        root.join("build-profile.json5"),
        "{ modules: [{ name: 'entry', srcPath: './entry' }] }\n",
    )
    .expect("manifest");
    std::fs::create_dir_all(root.join("entry/src/main/ets")).expect("module dir");
    std::fs::write(
        root.join("entry/src/main/module.json5"),
        "{ module: { name: 'entry', type: 'entry' } }\n",
    )
    .expect("module manifest");
}

/// A client configuration supplies the discovery mode the command line left
/// unset: `explicit` with no `--project-path` is a detached
/// session even when a project sits in the workspace.
#[test]
fn a_client_configuration_supplies_an_unset_discovery_mode() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    write_project(&root.join("app"));

    let (client, handle) = session_with_preferences(&root, DiscoveryPreferences::default());
    handshake_with_options(
        &client,
        Some(&[&root]),
        Some(json!({ "hapx": { "discovery": { "mode": "explicit" } } })),
    );

    let notice = degrade_notice(&client);
    println!("CLIENT-MODE detached notice: {notice}");
    assert!(
        notice.contains("discovery is `explicit` and no --project-path was given"),
        "the client's mode reached the resolution: {notice}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// A client can select the explicit static grammar on an ordinary project
/// `.ets` source. A static-only array-creation diagnostic proves the
/// initialize option reached the parse configuration.
#[test]
fn a_client_language_mode_selects_static_ets_for_an_ets_document() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let project = root.join("app");
    write_project(&project);
    let page = project.join("entry/src/main/ets/Page.ets");

    let (client, handle) = session_with_preferences(&root, DiscoveryPreferences::default());
    handshake_with_options(
        &client,
        Some(&[&root]),
        Some(json!({ "hapx": { "languageMode": "ets-static" } })),
    );
    open(&client, &page, "let values: int[] = new int[];\n");
    let diagnostics = diagnostics(&client, 2, &page);
    assert!(
        messages(&diagnostics)
            .iter()
            .any(|message| message.contains("Expression to initialize array element is missing")),
        "static ETS must report the empty array dimension: {diagnostics:?}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// A command-line value is never overridden by a client configuration.
#[test]
fn the_command_line_wins_over_a_client_discovery_configuration() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    write_project(&root.join("app"));

    // The command line pins `auto` and depth 8; the client asks for `explicit`
    // and depth 0. The project must still be found.
    let (client, handle) = session_with_preferences(
        &root,
        DiscoveryPreferences::new(Some(DiscoveryMode::Auto), Some(8), None).unwrap(),
    );
    handshake_with_options(
        &client,
        Some(&[&root]),
        Some(json!({ "hapx": { "discovery": { "mode": "explicit", "scanDepth": 0 } } })),
    );

    let notices = attached_notices(&client);
    println!("CLI-WINS attached notices: {notices:?}");
    assert!(
        !notices.iter().any(|notice| notice.contains("detached")),
        "the command line's auto mode won: {notices:?}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// A client-supplied depth is effective when the command line did not name one.
#[test]
fn a_client_scan_depth_bounds_the_search() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    write_project(&root.join("nested/app"));

    let (client, handle) = session_with_preferences(&root, DiscoveryPreferences::default());
    handshake_with_options(
        &client,
        Some(&[&root]),
        Some(json!({ "hapx": { "discovery": { "scanDepth": 0 } } })),
    );

    let notice = degrade_notice(&client);
    println!("CLIENT-DEPTH detached notice: {notice}");
    assert!(
        notice.contains("scan depth 0"),
        "the client's depth is the one that ran: {notice}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// Invalid client values are refused at `initialize`, with the key named, not
/// silently approximated.
#[test]
fn an_invalid_client_discovery_configuration_is_refused() {
    for (options, needle) in [
        (
            json!({ "hapx": { "discovery": { "mode": "sometimes" } } }),
            "not a discovery mode",
        ),
        (
            json!({ "hapx": { "discovery": { "maxProjects": 0 } } }),
            "max-projects",
        ),
        (
            json!({ "hapx": { "discovery": { "scanDepth": "deep" } } }),
            "scanDepth",
        ),
        (
            json!({ "hapx": { "discovery": { "maxProject": 4 } } }),
            "maxProject",
        ),
        // Top-level shape errors must be forwarded without a second
        // "initializationOptions.hapx.discovery:" prefix ( review
        // 1732), and the client must be told the offending shape.
        (json!(4), "initializationOptions must be an object"),
        (
            json!({ "hapx": 4 }),
            "initializationOptions.hapx must be an object",
        ),
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        let (client, handle) = session_with_preferences(&root, DiscoveryPreferences::default());
        client
            .sender
            .send(request(
                INITIALIZE_ID,
                "initialize",
                initialize_params_with_options(Some(&[&root]), Some(options)),
            ))
            .expect("send initialize");
        let error = receive_response(&client, INITIALIZE_ID)
            .response_result
            .expect_err("an invalid client discovery value is refused");
        println!("INVALID client discovery: {error:?}");
        assert_eq!(
            error.code,
            lsp_server::ErrorCode::InvalidParams as i32,
            "the client sent the bad value: {error:?}"
        );
        assert!(error.message.contains(needle), "{needle:?}: {error:?}");
        assert!(
            !error.message.contains("discovery: initializationOptions"),
            "the boundary must not prefix an already path-qualified shape error: {error:?}"
        );

        let outcome = handle.join().expect("the server thread must not panic");
        assert!(outcome.is_err(), "a refused initialize stops the session");
    }
}

/// A bounded discovery tells an attached client that its workspace-wide
/// answers are bounded too.
#[test]
fn a_bounded_discovery_sends_a_coverage_notice_to_an_attached_session() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    write_project(&root.join("a-app"));
    write_project(&root.join("b-app"));

    let (client, handle) = session_with_preferences(&root, DiscoveryPreferences::default());
    handshake_with_options(
        &client,
        Some(&[&root]),
        Some(json!({ "hapx": { "discovery": { "maxProjects": 1 } } })),
    );

    let notices = attached_notices(&client);
    println!("BOUNDED attached notices: {notices:?}");
    assert!(
        notices
            .iter()
            .any(|notice| notice.contains("discovery coverage is truncated")),
        "a session whose search was cut short says its answers are bounded: {notices:?}"
    );
    assert!(
        notices
            .iter()
            .any(|notice| notice.contains("workspace-wide answers")),
        "the notice names what is bounded: {notices:?}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

// --------------------------------------- workspace root precedence

/// Complete the handshake with a fully-formed params object.
fn handshake_params(client: &Connection, params: Value) -> Value {
    client
        .sender
        .send(request(INITIALIZE_ID, "initialize", params))
        .expect("send initialize");
    let result = receive_response(client, INITIALIZE_ID)
        .response_result
        .unwrap_or_else(|error| panic!("the workspace must initialize: {error:?}"));
    client
        .sender
        .send(notify("initialized", lsp_types::InitializedParams {}))
        .expect("send initialized");
    result
}

fn assert_attached(client: &Connection, what: &str) {
    let notices = attached_notices(client);
    assert!(
        !notices
            .iter()
            .any(|notice| notice.contains("as a detached file service")),
        "{what}: {notices:?}"
    );
}

/// `workspaceFolders` is the first source; `rootUri` and `rootPath` are only
/// read when it yields nothing usable.
#[test]
fn workspace_folders_win_over_root_uri_and_root_path() {
    let temp = tempfile::tempdir().expect("tempdir");
    let folder = temp.path().join("folder-workspace");
    std::fs::create_dir_all(&folder).expect("folder root");
    let uri_project = temp.path().join("uri-project");
    write_project(&uri_project);
    let path_project = temp.path().join("path-project");
    write_project(&path_project);
    let configured = temp.path().join("configured");
    std::fs::create_dir_all(&configured).expect("configured root");

    let (client, handle) = session(&configured, DiscoveryConfig::default());
    handshake_params(
        &client,
        json!({
            "capabilities": {},
            "workspaceFolders": [{ "uri": uri_of(&folder).as_str(), "name": "folder" }],
            "rootUri": uri_of(&uri_project).as_str(),
            "rootPath": path_project.to_string_lossy(),
        }),
    );

    let notice = degrade_notice(&client);
    assert!(
        notice.contains(&folder.display().to_string()),
        "the usable folder is the workspace, not rootUri: {notice}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// An empty or unusable `workspaceFolders` list falls through to `rootUri`
/// rather than leaving the session rootless.
#[test]
fn an_empty_workspace_folders_list_falls_back_to_root_uri() {
    for folders in [
        json!([]),
        json!([{ "uri": "untitled:Untitled-1", "name": "x" }]),
    ] {
        let temp = tempfile::tempdir().expect("tempdir");
        let configured = temp.path().join("configured");
        std::fs::create_dir_all(&configured).expect("configured root");
        let uri_project = temp.path().join("uri-project");
        write_project(&uri_project);

        let (client, handle) = session(&configured, DiscoveryConfig::default());
        handshake_params(
            &client,
            json!({
                "capabilities": {},
                "workspaceFolders": folders,
                "rootUri": uri_of(&uri_project).as_str(),
            }),
        );
        assert_attached(
            &client,
            "rootUri is the fallback for an unusable folders list",
        );

        shutdown_session(&client);
        handle.join().expect("server thread").expect("clean exit");
    }
}

/// `rootPath` is the last protocol source before the configured roots.
#[test]
fn root_path_is_read_when_the_folders_and_root_uri_are_empty() {
    let temp = tempfile::tempdir().expect("tempdir");
    let configured = temp.path().join("configured");
    std::fs::create_dir_all(&configured).expect("configured root");
    let path_project = temp.path().join("path-project");
    write_project(&path_project);

    let (client, handle) = session(&configured, DiscoveryConfig::default());
    handshake_params(
        &client,
        json!({
            "capabilities": {},
            "workspaceFolders": [],
            "rootUri": Value::Null,
            "rootPath": path_project.to_string_lossy(),
        }),
    );
    assert_attached(&client, "rootPath is the last protocol source");

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// With no usable workspace at all, the configured root is the workspace.
#[test]
fn no_usable_workspace_falls_back_to_the_configured_root() {
    let temp = tempfile::tempdir().expect("tempdir");
    let configured = temp.path().join("configured");
    write_project(&configured);

    let (client, handle) = session(&configured, DiscoveryConfig::default());
    handshake_params(
        &client,
        json!({
            "capabilities": {},
            "workspaceFolders": [],
            "rootUri": Value::Null,
            "rootPath": Value::Null,
        }),
    );
    assert_attached(&client, "the configured root is the compatibility fallback");

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// A runtime `workspace/didChangeWorkspaceFolders` adds a discovered project
/// and removes one without losing the open overlay: the removed root's context
/// is retired, its open document migrates to detached, and the session still
/// answers from the exact unsaved text.
#[test]
fn a_workspace_folder_change_replans_and_preserves_open_text() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let a = root.join("a");
    let b = root.join("b");
    write_project(&a);
    write_project(&b);
    let a_file = a.join("entry/src/main/ets/main.ets");
    let b_file = b.join("entry/src/main/ets/main.ets");
    std::fs::write(&a_file, "export const diskA = 1;\n").expect("a source");
    std::fs::write(&b_file, "export const diskB = 1;\n").expect("b source");

    let config = ServerConfig::new(
        root.clone(),
        root.join(".hapx-sdk"),
        root.join(".hapx-cache"),
    );
    let (server, client) = Connection::memory();
    let handle = std::thread::spawn(move || arkts_lsp::server::run_connection(server, config));
    client
        .sender
        .send(request(
            INITIALIZE_ID,
            "initialize",
            initialize_params(Some(&[&a])),
        ))
        .expect("send initialize");
    let _ = receive_response(&client, INITIALIZE_ID);
    client
        .sender
        .send(notify("initialized", lsp_types::InitializedParams {}))
        .expect("send initialized");

    let a_uri = uri_of(&a_file);
    let b_uri = uri_of(&b_file);
    client
        .sender
        .send(did_open(
            a_uri.as_str(),
            1,
            "export const overlayOnly = 1;\n",
        ))
        .expect("open a");
    client
        .sender
        .send(did_open(b_uri.as_str(), 1, "export const diskB = 1;\n"))
        .expect("open b");
    let status = receive_response(&client, {
        client
            .sender
            .send(request(2, "arkts/workspaceStatus", json!({})))
            .expect("status");
        2
    });
    assert!(
        status
            .response_result
            .as_ref()
            .is_ok_and(
                |value| value["contexts"]
                    .as_array()
                    .is_some_and(|contexts| contexts.iter().any(|context| {
                        context["root"] == a.display().to_string() && context["mode"] == "project"
                    }))
            ),
        "the first folder is a loaded project: {status:?}"
    );

    client
        .sender
        .send(notify(
            "workspace/didChangeWorkspaceFolders",
            json!({"event":{"added":[{"uri": uri_of(&b).as_str(),"name":"b"}],"removed":[]}}),
        ))
        .expect("add b");
    let status = receive_response(&client, {
        client
            .sender
            .send(request(3, "arkts/workspaceStatus", json!({})))
            .expect("status");
        3
    });
    let contexts = status.response_result.expect("status result");
    assert!(
        contexts["contexts"]
            .as_array()
            .is_some_and(|contexts| contexts
                .iter()
                .any(|context| context["root"] == b.display().to_string()
                    && context["mode"] == "project")),
        "the added folder is planned as a project: {contexts}"
    );

    client
        .sender
        .send(did_open(b_uri.as_str(), 1, "export const overlayB = 1;\n"))
        .expect("open b");
    client
        .sender
        .send(notify(
            "workspace/didChangeWorkspaceFolders",
            json!({"event":{"added":[],"removed":[{"uri": uri_of(&a).as_str(),"name":"a"}]}}),
        ))
        .expect("remove a");

    client
        .sender
        .send(request(
            4,
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri": a_uri.as_str()}}),
        ))
        .expect("symbols");
    let symbols = receive_response(&client, 4);
    assert!(
        symbols.response_result.as_ref().is_ok_and(|value| {
            value.to_string().contains("overlayOnly") && !value.to_string().contains("diskA")
        }),
        "the removed root's overlay migrated to detached text: {symbols:?}"
    );

    let status = receive_response(&client, {
        client
            .sender
            .send(request(5, "arkts/workspaceStatus", json!({})))
            .expect("status");
        5
    });
    let contexts = status.response_result.expect("status result");
    assert!(
        !contexts["contexts"]
            .as_array()
            .is_some_and(|contexts| contexts
                .iter()
                .any(|context| context["root"] == a.display().to_string()
                    && context["mode"] == "project")),
        "the removed root's project context is retired: {contexts}"
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// `arkts.unloadProject` releases one project at runtime while its
/// peer keeps serving, and the same root is resumed by `arkts.reloadProject`.
///
/// The unloaded root is paused rather than forgotten: a file request there is
/// answered by the detached service and does not silently load the project
/// again. Unloading twice is idempotent, and the status reports the pause with
/// the command that lifts it.
#[test]
fn explicit_unload_and_reload_round_trip_through_execute_command() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let a = root.join("a");
    let b = root.join("b");
    write_project(&a);
    write_project(&b);
    let a_file = a.join("entry/src/main/ets/main.ets");
    let b_file = b.join("entry/src/main/ets/main.ets");
    std::fs::write(&a_file, "export const diskA = 1;\n").expect("a source");
    std::fs::write(&b_file, "export const diskB = 1;\n").expect("b source");

    let config = ServerConfig::new(
        root.clone(),
        root.join(".hapx-sdk"),
        root.join(".hapx-cache"),
    );
    let (server, client) = Connection::memory();
    let handle = std::thread::spawn(move || arkts_lsp::server::run_connection(server, config));
    client
        .sender
        .send(request(
            INITIALIZE_ID,
            "initialize",
            initialize_params(Some(&[&a, &b])),
        ))
        .expect("send initialize");
    let _ = receive_response(&client, INITIALIZE_ID);
    client
        .sender
        .send(notify("initialized", lsp_types::InitializedParams {}))
        .expect("send initialized");

    let a_uri = uri_of(&a_file);
    let b_uri = uri_of(&b_file);
    client
        .sender
        .send(did_open(
            a_uri.as_str(),
            1,
            "export const overlayOnly = 1;\n",
        ))
        .expect("open a");
    client
        .sender
        .send(did_open(b_uri.as_str(), 1, "export const diskB = 1;\n"))
        .expect("open b");

    let unload = |id: i32, arguments: Value| {
        request(
            id,
            "workspace/executeCommand",
            json!({"command": "arkts.unloadProject", "arguments": arguments}),
        )
    };

    client
        .sender
        .send(unload(2, json!([{"uri": a_uri.as_str()}])))
        .expect("unload a");
    let report = receive_response(&client, 2)
        .response_result
        .expect("unload succeeds");
    assert_eq!(report["root"], a.display().to_string());
    assert_eq!(report["alreadyUnloaded"], false, "{report}");
    assert_eq!(report["releasedContexts"], 1, "{report}");
    assert_eq!(report["migratedDocuments"], 1, "{report}");
    assert_eq!(report["remainingContexts"], 1, "{report}");

    // B is untouched by A's unload.
    client
        .sender
        .send(request(
            3,
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri": b_uri.as_str()}}),
        ))
        .expect("b symbols");
    let b_symbols = receive_response(&client, 3);
    assert!(
        b_symbols
            .response_result
            .as_ref()
            .is_ok_and(|value| value.to_string().contains("diskB")),
        "B keeps answering: {b_symbols:?}"
    );

    // A is detached: its exact unsaved text is served, and the disk edit is not
    // re-read by a project load.
    client
        .sender
        .send(request(
            4,
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri": a_uri.as_str()}}),
        ))
        .expect("a symbols");
    let a_symbols = receive_response(&client, 4);
    assert!(
        a_symbols.response_result.as_ref().is_ok_and(|value| {
            value.to_string().contains("overlayOnly") && !value.to_string().contains("diskA")
        }),
        "A serves its detached overlay: {a_symbols:?}"
    );

    let status = receive_response(&client, {
        client
            .sender
            .send(request(5, "arkts/workspaceStatus", json!({})))
            .expect("status");
        5
    });
    let status = status.response_result.expect("status result");
    assert!(
        status["pausedProjects"]
            .as_array()
            .is_some_and(|paused| paused
                .iter()
                .any(|paused| paused["root"] == a.display().to_string()
                    && paused["resumeCommand"] == "arkts.reloadProject")),
        "the pause is reported with its resume command: {status}"
    );
    assert!(
        status["contexts"]
            .as_array()
            .is_some_and(|contexts| contexts
                .iter()
                .any(|context| context["root"] == b.display().to_string()
                    && context["mode"] == "project")),
        "B is still a loaded project: {status}"
    );

    // Repeating the unload is a no-op with the same root.
    client
        .sender
        .send(unload(6, json!([{"uri": a_uri.as_str()}])))
        .expect("unload a again");
    let repeated = receive_response(&client, 6)
        .response_result
        .expect("repeated unload succeeds");
    assert_eq!(repeated["alreadyUnloaded"], true, "{repeated}");
    assert_eq!(repeated["releasedContexts"], 0, "{repeated}");

    // The explicit reload is the resume entry: it lifts the pause, reloads the
    // project and answers with the ordinary reload report.
    client
        .sender
        .send(request(
            7,
            "workspace/executeCommand",
            json!({"command": "arkts.reloadProject", "arguments": [{"uri": a_uri.as_str()}]}),
        ))
        .expect("resume a");
    let resumed = receive_response(&client, 7);
    assert!(
        resumed.response_result.is_ok(),
        "the resume answers with the reload report: {resumed:?}"
    );
    let status = receive_response(&client, {
        client
            .sender
            .send(request(8, "arkts/workspaceStatus", json!({})))
            .expect("status");
        8
    });
    let status = status.response_result.expect("status result");
    assert!(
        status["pausedProjects"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "the pause is lifted: {status}"
    );
    assert!(
        status["contexts"]
            .as_array()
            .is_some_and(|contexts| contexts
                .iter()
                .any(|context| context["root"] == a.display().to_string()
                    && context["mode"] == "project")),
        "A is loaded again: {status}"
    );
    client
        .sender
        .send(request(
            9,
            "textDocument/documentSymbol",
            json!({"textDocument":{"uri": a_uri.as_str()}}),
        ))
        .expect("a symbols after resume");
    let resumed_symbols = receive_response(&client, 9);
    assert!(
        resumed_symbols
            .response_result
            .as_ref()
            .is_ok_and(|value| value.to_string().contains("overlayOnly")),
        "the overlay survives the round trip: {resumed_symbols:?}"
    );

    // The owner hint is required when several projects are loaded: the command
    // refuses to guess which one the caller meant.
    client
        .sender
        .send(unload(10, json!([])))
        .expect("unload without a hint");
    let refused = receive_response(&client, 10);
    assert_eq!(
        refused.response_result.expect_err("ambiguous unload").code,
        lsp_server::ErrorCode::InvalidParams as i32
    );

    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}
