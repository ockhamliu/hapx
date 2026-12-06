// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Process-level end-to-end tests for `hapx serve lsp --experimental`.
//!
//! These tests spawn the real `hapx` binary over real pipes and drive the
//! experimental native backend with framed JSON-RPC messages. They are
//! hermetic: a fresh `tempdir` roots `HAPX_DATA_DIR` (toolchain store) and
//! `HAPX_CACHE_DIR` (language-server cache), a fake `api-6.0-ide-1.0` toolchain
//! carries only an SDK identity file — no Node, no `standardIndex.js` — and the
//! project fixture is a minimal HarmonyOS project. A successful native session
//! in that setup is itself evidence that hapx did not fall back to the DevEco
//! broker, which cannot run without a Node executable and an ace-server entry.
//!
//! Covered here:
//!
//! - the full `initialize → initialized → shutdown → exit` lifecycle over
//!   pipes, with `serverInfo.name == "arkts-lsp"`;
//! - the advertised capabilities equal a directly embedded native
//!   `arkts_lsp` session's, so the CLI passes configuration through unchanged;
//! - stdout carries only framed LSP messages, and a rejected invocation writes
//!   zero bytes to stdout before exiting non-zero with an actionable stderr
//!   reason;
//! - `--project-path` is optional and repeatable; without it the working
//!   directory is the workspace root, and a directory that is not a project is
//!   served as a detached file service rather than refused;
//! - the default command (no `--experimental`) still runs the DevEco broker.

#[path = "support/native.rs"]
pub mod native;

use native::*;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    thread,
};

use arkts_lsp::{ServerConfig, base_db::FsLoaderIo};
use lsp_server::{Connection, ErrorCode, Message, Notification, Request, RequestId};
use serde_json::{Value, json};

fn normalized(path: &Path) -> String {
    arkts_lsp::text::normalize_path_spelling(
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf()),
    )
    .display()
    .to_string()
}

/// The `initialize` result a *directly embedded* native session produces for
/// the same configuration. Used to prove the CLI does not rewrite the
/// handshake: the process and the embedder must advertise identical
/// capabilities.
fn direct_native_initialize(config: ServerConfig) -> Value {
    let (server, client) = Connection::memory();
    let handle = thread::Builder::new()
        .name("arkts-lsp-embedder".to_owned())
        .spawn(move || {
            arkts_lsp::server::run_connection_with_io(server, config, Arc::new(FsLoaderIo))
        })
        .expect("failed to spawn the embedded native server");

    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(1),
            "initialize".to_owned(),
            json!({ "processId": null, "rootUri": null, "capabilities": {} }),
        )))
        .expect("send initialize to the embedded server");
    let result = loop {
        match client.receiver.recv_timeout(MESSAGE_TIMEOUT) {
            Ok(Message::Response(response)) if response.id == RequestId::from(1) => {
                break response
                    .response_result
                    .expect("the embedded server must initialize");
            }
            Ok(_) => {}
            Err(error) => panic!("the embedded server never answered initialize: {error:?}"),
        }
    };

    client
        .sender
        .send(Message::Notification(Notification::new(
            "initialized".to_owned(),
            json!({}),
        )))
        .expect("send initialized to the embedded server");
    // A clean end is a `shutdown` request followed by `exit`; drive it so the
    // embedder thread joins instead of leaking.
    client
        .sender
        .send(Message::Request(Request::new(
            RequestId::from(2),
            "shutdown".to_owned(),
            Value::Null,
        )))
        .expect("send shutdown to the embedded server");
    loop {
        match client.receiver.recv_timeout(MESSAGE_TIMEOUT) {
            Ok(Message::Response(response)) if response.id == RequestId::from(2) => break,
            Ok(_) => {}
            Err(error) => panic!("the embedded server never answered shutdown: {error:?}"),
        }
    }
    client
        .sender
        .send(Message::Notification(Notification::new(
            "exit".to_owned(),
            Value::Null,
        )))
        .expect("send exit to the embedded server");
    handle
        .join()
        .expect("the embedded server thread panicked")
        .expect("the embedded session ended with an error");

    result
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

/// `initialize → initialized → shutdown → exit` over real pipes, with the
/// native identity and the embedded session's capabilities.
#[test]
fn native_process_completes_the_stdio_lifecycle() {
    let workspace = NativeWorkspace::new();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[&workspace.project],
    );

    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "capabilities": {},
    }));
    let result = response
        .response_result
        .expect("the native server must initialize");
    assert_eq!(
        result["serverInfo"]["name"],
        json!("arkts-lsp"),
        "the experimental backend is the native ArkTS server, not the broker"
    );

    let embedded = direct_native_initialize(workspace.server_config());
    assert_eq!(
        result["capabilities"], embedded["capabilities"],
        "hapx must advertise exactly the native server's capabilities"
    );
    assert_eq!(
        result["serverInfo"]["version"],
        embedded["serverInfo"]["version"]
    );

    process.initialized();

    // A real request proves the session serves protocol traffic beyond the
    // handshake: `documentSymbol` is a synchronous native query.
    process.did_open(
        &workspace.file_uri(),
        "function greet(name: string): string {\n  return `hello ${name}`;\n}\n",
    );
    process.send(Message::Request(Request::new(
        RequestId::from(2),
        "textDocument/documentSymbol".to_owned(),
        json!({ "textDocument": { "uri": workspace.file_uri() } }),
    )));
    let symbols = process
        .expect_response(2)
        .response_result
        .expect("documentSymbol must answer");
    assert!(
        symbols.as_array().is_some(),
        "documentSymbol must return an array, got {symbols}"
    );

    process.shutdown_and_exit(3);
    assert!(
        process.stdout_bytes() > 0,
        "a live session must have written frames"
    );
}

/// The working directory is the workspace root when no `--project-path` is
/// given, and it is used **as given**: a session started in a subdirectory no
/// longer searches upward for a project.
/// A subdirectory with nothing below it therefore initializes as a **detached**
/// file service, and the client is told why.
#[test]
fn native_serves_a_subdirectory_working_directory_with_its_enclosing_project() {
    let workspace = NativeWorkspace::new();
    let nested = workspace.project.join("entry/src/main/ets/pages");
    let project = workspace.project.canonicalize().unwrap();
    let mut process = start_hapx(
        &nested,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--verbose"],
        &[],
    );

    let result = process
        .initialize(json!({ "capabilities": {} }))
        .response_result
        .expect("a subdirectory working directory initializes");
    assert_eq!(result["serverInfo"]["name"], json!("arkts-lsp"));

    // A cwd that only names a subdirectory is a compatibility workspace entry:
    // the workspace host resolves the enclosing project and serves it.
    process.initialized();
    process.expect_stderr_contains("scope=attached");
    process.expect_stderr_contains(&project.display().to_string());
    process.expect_stderr_contains("workspace-source=configured");
    process.expect_stderr_contains("mode=auto");

    let status = request(&mut process, 2, "arkts/workspaceStatus", json!({}));
    assert!(
        status["contexts"].as_array().is_some_and(|contexts| {
            contexts.iter().any(|context| {
                context["root"] == project.display().to_string() && context["mode"] == "project"
            })
        }),
        "the configured subdirectory resolves to its enclosing project: {status}"
    );

    process.shutdown_and_exit(3);
}

/// Several `--project-path` values are accepted: the plan hands
/// the whole set to the discovery policy and the session serves the first
/// (deterministically ordered) one — no rejection and no partial initialize.
#[test]
fn native_accepts_several_project_paths() {
    let workspace = NativeWorkspace::new();
    let second = workspace.parent.join("second");
    write_project(&second);

    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--verbose"],
        &[&workspace.project, &second],
    );

    let result = process
        .initialize(json!({ "capabilities": {} }))
        .response_result
        .expect("several explicit projects are accepted");
    assert_eq!(result["serverInfo"]["name"], json!("arkts-lsp"));

    // The session serves one of two discovered projects, so it sends the
    // bounded-coverage notice; the full resolution report is read
    // where an operator reads it: the verbose stderr line. Both explicit roots
    // reached the policy and the first one is the one served.
    process.initialized();
    process.expect_stderr_contains("explicit-projects=2");
    process.expect_stderr_contains("scope=attached");

    process.shutdown_and_exit(2);
}

#[test]
fn native_reports_a_missing_project_path() {
    let workspace = NativeWorkspace::new();
    let missing = workspace.parent.join("does-not-exist");
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[&missing],
    );

    let status = process.wait_for_exit();
    assert!(!status.success());
    assert_eq!(process.stdout_bytes(), 0);
    process.expect_stderr_contains("not an existing directory");
}

/// A workspace whose `build-profile.json5` exists but cannot be used is still
/// reported — at `initialize`, as an error — and never silently served as a
/// detached session.
#[test]
fn native_reports_a_corrupt_manifest_instead_of_serving_detached() {
    let workspace = NativeWorkspace::new();
    let broken = workspace.parent.join("broken");
    std::fs::create_dir_all(&broken).unwrap();
    std::fs::write(broken.join("build-profile.json5"), "{ this is not json5").unwrap();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[&broken],
    );

    let error = process
        .initialize(json!({ "capabilities": {} }))
        .response_result
        .expect_err("a broken manifest is refused rather than degraded");
    // The client's params are well-formed — it named a directory that exists.
    // What cannot be used is on this side, so the refusal is an internal error,
    // exactly as the same manifest is answered inside the server.
    assert_eq!(error.code, ErrorCode::InternalError as i32, "{error:?}");
    assert!(error.message.contains("build-profile.json5"), "{error:?}");
    let status = process.wait_for_exit();
    assert!(
        !status.success(),
        "an initialize the server refuses exits non-zero"
    );
    process.expect_clean_framing();
}

#[test]
fn native_reports_a_missing_toolchain() {
    let workspace = NativeWorkspace::new();
    // Remove the only registered toolchain: resolution must fail, and the
    // error must still name the requested exact toolchain name.
    std::fs::remove_dir_all(workspace.data_dir.join("toolchains/api-6.0-ide-1.0")).unwrap();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[&workspace.project],
    );

    let status = process.wait_for_exit();
    assert!(!status.success());
    assert_eq!(process.stdout_bytes(), 0);
    process.expect_stderr_contains("api-6.0");
}

#[test]
fn native_reports_an_sdk_without_its_identity_file() {
    let workspace = NativeWorkspace::new();
    std::fs::remove_file(workspace.sdk_root().join("sdk-pkg.json")).unwrap();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[&workspace.project],
    );

    let status = process.wait_for_exit();
    assert!(!status.success());
    assert_eq!(process.stdout_bytes(), 0);
    process.expect_stderr_contains("sdk-pkg.json");
}

/// `--verbose` reports the resolved plan on stderr only, and the session still
/// runs to completion.
#[test]
fn native_verbose_plan_goes_to_stderr() {
    let workspace = NativeWorkspace::new();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--verbose"],
        &[&workspace.project],
    );

    let result = process
        .initialize(json!({ "capabilities": {} }))
        .response_result
        .expect("verbose mode must still initialize");
    assert_eq!(result["serverInfo"]["name"], json!("arkts-lsp"));

    process.initialized();
    process.shutdown_and_exit(2);
    process.expect_stderr_contains("native arkts-lsp");
    process.expect_stderr_contains(&format!("sdk{}default", std::path::MAIN_SEPARATOR));
    process.expect_clean_framing();
}

/// Without `--experimental` the command is still the DevEco broker: the same
/// hermetic toolchain that lets the native server start cannot start a broker
/// backend, and the initialize response is an error rather than a native
/// success.
#[test]
fn the_default_command_still_runs_the_deveco_broker() {
    let workspace = NativeWorkspace::new();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &[],
        &[&workspace.project],
    );

    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "capabilities": {},
    }));
    let error = response
        .response_result
        .expect_err("the broker has no ace-server entry to start");
    assert_eq!(error.code, ErrorCode::InternalError as i32);
    assert!(
        error.message.contains("ArkTS language server not found"),
        "unexpected broker error: {}",
        error.message
    );

    let status = process.wait_for_exit();
    assert!(
        !status.success(),
        "a failed broker initialize must exit non-zero"
    );
    process.expect_clean_framing();
}

// ---------------------------------------------------------------------------
// The closure plan's ArkUI page through `hapx serve lsp --experimental`
// ---------------------------------------------------------------------------

/// Write the shared ArkUI SDK tree into the hermetic toolchain's `sdk/default`,
/// so the `--experimental` native server resolves the same declarations the
/// in-memory, stdio and real-SDK layers use.
fn write_arkui_sdk(data_dir: &Path) {
    let sdk = data_dir.join("toolchains/api-6.0-ide-1.0/ide/sdk/default");
    for (rel, text) in arkts_lsp_test_support::arkui::SDK_FILES.iter().copied() {
        let path = sdk.join(rel);
        std::fs::create_dir_all(path.parent().expect("a parent directory")).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

/// Write the closure plan's full page into the hermetic project.
fn write_arkui_project(root: &Path) {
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
        arkts_lsp_test_support::arkui::ARKUI_PAGE,
    )
    .unwrap();
}

/// The locations a `textDocument/definition` answer carries, accepting both the
/// scalar and the array shape the server may serialize.
fn definition_locations(value: Value) -> Vec<lsp_types::Location> {
    if value.is_array() {
        return serde_json::from_value(value).expect("a definition location array");
    }
    vec![serde_json::from_value(value).expect("a definition location")]
}

/// The range of the `name` token inside the first occurrence of `declaration`.
fn declaration_range(source: &str, declaration: &str, name: &str) -> lsp_types::Range {
    let base = arkts_lsp_test_support::coords::offset_of_any(source, declaration, 0);
    let at = base
        + declaration
            .find(name)
            .expect("the name is in the declaration");
    lsp_types::Range {
        start: arkts_lsp_test_support::coords::position_at(source, at),
        end: arkts_lsp_test_support::coords::position_at(source, at + name.len()),
    }
}

/// The range of `name` inside the first `needle` after `anchor`.
fn member_range_after(source: &str, anchor: &str, needle: &str, name: &str) -> lsp_types::Range {
    let base = arkts_lsp_test_support::coords::offset_of_any(source, anchor, 0);
    let at = base
        + source[base..]
            .find(needle)
            .expect("the needle follows the anchor");
    let within = source[at..].find(name).expect("the name is in the needle");
    lsp_types::Range {
        start: arkts_lsp_test_support::coords::position_at(source, at + within),
        end: arkts_lsp_test_support::coords::position_at(source, at + within + name.len()),
    }
}

/// The closure plan's page over the real `hapx serve lsp --experimental`
/// process: the whole chain and both `Center` members answer their declared
/// locations, and hover carries the declaration shape. This is the
/// hapx-native layer of P0-E; the SDK is the shared hermetic fixture, so the
/// answers are the same ones the in-memory and stdio layers pin.
#[test]
fn the_hapx_native_process_closes_the_arkui_editor_chain() {
    use arkts_lsp_test_support::arkui::{
        ARKUI_PAGE, COMMON_DTS, COMMON_DTS_REL, ENUMS_DTS, ENUMS_DTS_REL, TEXT_DTS, TEXT_DTS_REL,
    };
    use arkts_lsp_test_support::coords::position_of;

    let workspace = NativeWorkspace::new();
    write_arkui_sdk(&workspace.data_dir);
    write_arkui_project(&workspace.project);
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[&workspace.project],
    );
    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "capabilities": {},
    }));
    assert!(
        response.response_result.is_ok(),
        "the native backend initializes: {:?}",
        response.response_result
    );
    process.initialized();

    let page_uri = workspace.file_uri();
    process.did_open(&page_uri, ARKUI_PAGE);

    let sdk_root = workspace.sdk_root();
    let uri_of = |rel: &str| {
        url::Url::from_file_path(sdk_root.join(rel))
            .expect("an absolute SDK path")
            .to_string()
    };
    let text_uri = uri_of(TEXT_DTS_REL);
    let common_uri = uri_of(COMMON_DTS_REL);
    let enums_uri = uri_of(ENUMS_DTS_REL);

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
    let mut id = 2;
    for (needle, source, declaration, rel) in targets {
        let expected_uri = if rel == TEXT_DTS_REL {
            &text_uri
        } else {
            &common_uri
        };
        process.send(Message::Request(Request::new(
            RequestId::from(id),
            "textDocument/definition".to_owned(),
            json!({
                "textDocument": { "uri": page_uri },
                "position": position_of(ARKUI_PAGE, needle, 0),
            }),
        )));
        let response = process.expect_response(id);
        let result = response.response_result.expect("definition answers");
        let locations = definition_locations(result);
        assert_eq!(
            locations.first(),
            Some(&lsp_types::Location {
                uri: expected_uri.parse().expect("valid URI"),
                range: declaration_range(source, declaration, needle),
            }),
            "`{needle}` targets its declared member through hapx"
        );
        id += 1;
    }

    let vertical = member_range_after(ENUMS_DTS, "declare enum VerticalAlign", "Center,", "Center");
    let horizontal = member_range_after(
        ENUMS_DTS,
        "declare enum HorizontalAlign",
        "Center,",
        "Center",
    );
    for (occurrence, range) in [(0usize, vertical), (1, horizontal)] {
        process.send(Message::Request(Request::new(
            RequestId::from(id),
            "textDocument/definition".to_owned(),
            json!({
                "textDocument": { "uri": page_uri },
                "position": position_of(ARKUI_PAGE, "Center", occurrence),
            }),
        )));
        let response = process.expect_response(id);
        let result = response.response_result.expect("definition answers");
        let locations = definition_locations(result);
        assert_eq!(
            locations.first(),
            Some(&lsp_types::Location {
                uri: enums_uri.parse().expect("valid URI"),
                range,
            }),
            "`Center` #{occurrence} targets its own enum member through hapx"
        );
        id += 1;
    }

    // Hover carries the declared call shape.
    process.send(Message::Request(Request::new(
        RequestId::from(id),
        "textDocument/hover".to_owned(),
        json!({
            "textDocument": { "uri": page_uri },
            "position": position_of(ARKUI_PAGE, "Text", 0),
        }),
    )));
    let response = process.expect_response(id);
    let result = response.response_result.expect("hover answers");
    let hover: lsp_types::Hover = serde_json::from_value(result).expect("a hover result");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("hover is markdown: {hover:?}");
    };
    for required in ["TextInterface", "TextAttribute", "text.d.ts"] {
        assert!(
            markup.value.contains(required),
            "the `Text` hover must contain {required:?}, got {:?}",
            markup.value
        );
    }
    id += 1;

    process.shutdown_and_exit(id);
}

// ---------------------------------------------------------------------------
// Auto-import through the real `hapx serve lsp --experimental`
// ---------------------------------------------------------------------------

/// The SDK declaration + kit barrel the auto-import below inserts, written into
/// the hermetic toolchain's `sdk/default` (the shared `SdkFixture`'s shape).
fn write_import_sdk(data_dir: &Path) {
    use arkts_lsp_test_support::sdk_fixture::{
        ABILITY_DECLARATION, ABILITY_DECLARATION_REL, EXAMPLE_KIT, EXAMPLE_KIT_REL,
    };
    let sdk = data_dir.join("toolchains/api-6.0-ide-1.0/ide/sdk/default");
    for (rel, text) in [
        (ABILITY_DECLARATION_REL, ABILITY_DECLARATION),
        (EXAMPLE_KIT_REL, EXAMPLE_KIT),
    ] {
        let path = sdk.join(rel);
        std::fs::create_dir_all(path.parent().expect("a parent directory")).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

/// **Auto-import through the real `hapx serve lsp --experimental` process**: the
/// client asks for completion on an unbound SDK name, applies the item's
/// `textEdit` and `additionalTextEdits`, sends the result back as a
/// `didChange`, and the inserted import resolves with `textDocument/definition`
/// into the SDK declaration. The acceptance criterion is the definition, not a
/// label.
#[test]
fn the_hapx_native_process_applies_an_auto_import_and_navigates_it() {
    use arkts_lsp_test_support::coords::{offset_at, position_at, position_of};
    use arkts_lsp_test_support::sdk_fixture::{
        ABILITY_DECLARATION, ABILITY_DECLARATION_REL, EXAMPLE_KIT_NAME,
    };

    const PAGE: &str = "const probe = abi";
    const PAGE_REL: &str = "entry/src/main/ets/pages/Index.ets";

    let workspace = NativeWorkspace::new();
    write_import_sdk(&workspace.data_dir);
    let page = workspace.project.join(PAGE_REL);
    std::fs::create_dir_all(page.parent().unwrap()).unwrap();
    std::fs::write(&page, PAGE).unwrap();

    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[&workspace.project],
    );
    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "capabilities": {},
    }));
    assert!(
        response.response_result.is_ok(),
        "the native backend initializes: {:?}",
        response.response_result
    );
    process.initialized();

    let page_uri = workspace.file_uri();
    process.did_open(&page_uri, PAGE);

    process.send(Message::Request(Request::new(
        RequestId::from(10),
        "textDocument/completion".to_owned(),
        json!({
            "textDocument": { "uri": page_uri },
            "position": position_at(PAGE, PAGE.len()),
        }),
    )));
    let response = process.expect_response(10);
    let list: lsp_types::CompletionList =
        serde_json::from_value(response.response_result.expect("a completion result"))
            .expect("a completion list");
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
    assert_eq!(
        import.new_text,
        format!("import {{ ability }} from '{EXAMPLE_KIT_NAME}';\n")
    );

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
        format!("import {{ ability }} from '{EXAMPLE_KIT_NAME}';\nconst probe = ability")
    );

    process.send(Message::Notification(Notification::new(
        "textDocument/didChange".to_owned(),
        json!({
            "textDocument": { "uri": page_uri, "version": 2 },
            "contentChanges": [{ "text": applied }],
        }),
    )));
    process.send(Message::Request(Request::new(
        RequestId::from(11),
        "textDocument/definition".to_owned(),
        json!({
            "textDocument": { "uri": page_uri },
            "position": position_of(&applied, "ability", 1),
        }),
    )));
    let response = process.expect_response(11);
    let locations = definition_locations(response.response_result.expect("a definition result"));
    assert_eq!(locations.len(), 1, "the applied import resolves");
    assert_eq!(
        locations[0].uri.as_str(),
        page_uri.as_str(),
        "the use site enters the local import binding created by the kit barrel"
    );

    process.send(Message::Request(Request::new(
        RequestId::from(12),
        "textDocument/definition".to_owned(),
        json!({
            "textDocument": { "uri": page_uri },
            "position": position_of(&applied, "ability", 0),
        }),
    )));
    let response = process.expect_response(12);
    let locations = definition_locations(response.response_result.expect("a definition result"));
    assert_eq!(locations.len(), 1, "the import binding resolves");
    let declaration = arkts_lsp::text::uri_to_path(locations[0].uri.as_str())
        .expect("the SDK declaration URI is a file URI");
    assert!(
        declaration.ends_with(ABILITY_DECLARATION_REL),
        "the import binding reaches the SDK declaration, got {}",
        declaration.display()
    );

    process.shutdown_and_exit(13);
    process.expect_clean_framing();
    let _ = ABILITY_DECLARATION;
}

/// The SDK declaration policy over the real `hapx serve lsp --experimental`
/// process (see `docs/arkts-lsp-design.md`): stdout stays pure
/// JSON-RPC, an open SDK declaration publishes **nothing**, and it stays
/// parsed, outlined and navigable.
///
/// The fixture SDK carries the exact declaration shapes the real
/// `common.d.ts` needed (`type`-named members, optional method signatures,
/// bodyless method overload groups) **plus** a deliberately diagnosable
/// duplicate member. That combination is what makes the empty report a
/// statement about the SDK-ownership policy: the same text in a project file
/// would publish a 3005, so a report that is empty here cannot be explained by
/// the text being clean. The page also imports a sibling `@ohos.*` declaration
/// so `textDocument/definition` has a real cross-file answer to give, and
/// hover is asked *inside* the SDK file.
#[test]
fn native_process_publishes_no_diagnostics_for_sdk_declarations_and_keeps_them_navigable() {
    let workspace = NativeWorkspace::new();
    write_sdk_declarations(&workspace);
    let page = workspace.project.join("entry/src/main/ets/pages/Index.ets");
    std::fs::write(&page, SDK_PAGE).unwrap();

    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[&workspace.project],
    );
    process
        .initialize(json!({ "capabilities": {} }))
        .response_result
        .expect("the native server must initialize");
    process.initialized();

    let page_uri = url::Url::from_file_path(page.canonicalize().unwrap())
        .unwrap()
        .to_string();
    let common_uri = url::Url::from_file_path(
        workspace
            .sdk_root()
            .join("openharmony/ets/component/common.d.ts"),
    )
    .unwrap()
    .to_string();
    let probe_uri = arkts_lsp::text::path_to_uri(
        &workspace
            .sdk_root()
            .join("openharmony/ets/api/@ohos.probe.d.ts"),
    );

    process.did_open(&page_uri, SDK_PAGE);
    process.did_open(&common_uri, SDK_COMMON_DECLARATION);

    // The pull report for the open SDK declaration: a full report with no
    // items (never an "unchanged" answer on the first pull, so an editor that
    // held stale diagnostics publishes an empty set).
    process.send(Message::Request(Request::new(
        RequestId::from(2),
        "textDocument/diagnostic".to_owned(),
        json!({ "textDocument": { "uri": common_uri } }),
    )));
    let report = process
        .expect_response(2)
        .response_result
        .expect("textDocument/diagnostic answers");
    assert_eq!(
        report["kind"],
        json!("full"),
        "the first pull of an SDK declaration is a full report: {report}"
    );
    assert!(
        report["resultId"].is_string(),
        "the empty report still carries a stable result id: {report}"
    );
    assert_eq!(
        report["items"],
        json!([]),
        "an SDK declaration publishes no diagnostic, though its text holds a duplicate member"
    );

    // A repeat pull is `Unchanged`.
    process.send(Message::Request(Request::new(
        RequestId::from(3),
        "textDocument/diagnostic".to_owned(),
        json!({
            "textDocument": { "uri": common_uri },
            "previousResultId": report["resultId"],
        }),
    )));
    let repeat = process
        .expect_response(3)
        .response_result
        .expect("the repeat pull answers");
    assert_eq!(repeat["kind"], json!("unchanged"), "{repeat}");

    // Navigation still works, in both directions: from the project page into
    // the SDK declaration, and inside the SDK declaration itself.
    let use_site = position_of_in(SDK_PAGE, "probe", 2);
    process.send(Message::Request(Request::new(
        RequestId::from(4),
        "textDocument/definition".to_owned(),
        json!({ "textDocument": { "uri": page_uri }, "position": use_site }),
    )));
    let definition = process
        .expect_response(4)
        .response_result
        .expect("definition answers");
    // LSP allows `Location | Location[]`; the native server answers the single
    // location shape for a one-result navigation.
    let locations: Vec<Value> = match &definition {
        Value::Array(locations) => locations.clone(),
        Value::Object(_) => vec![definition.clone()],
        other => panic!("a location or a list of them, got {other}"),
    };
    assert_eq!(locations.len(), 1, "{definition}");
    assert_eq!(locations[0]["uri"], json!(probe_uri), "{definition}");

    let inside = position_of_in(SDK_COMMON_DECLARATION, "drawBehind", 0);
    process.send(Message::Request(Request::new(
        RequestId::from(5),
        "textDocument/hover".to_owned(),
        json!({ "textDocument": { "uri": common_uri }, "position": inside }),
    )));
    let hover = process
        .expect_response(5)
        .response_result
        .expect("hover inside the SDK declaration answers");
    assert!(
        serde_json::to_string(&hover)
            .expect("hover serializes")
            .contains("drawBehind"),
        "hover renders the declaration's own signature: {hover}"
    );

    process.shutdown_and_exit(6);
    assert!(
        process.stdout_bytes() > 0,
        "the session did write protocol frames"
    );
    process.expect_clean_framing();
}

/// The page the process test drives: one import and one use site of the SDK
/// declaration (`probe` occurs once in the import clause, once inside the
/// specifier, then at the use site).
const SDK_PAGE: &str = "import { probe } from '@ohos.probe';\nconst total = probe;\n";

/// The SDK's `component/common.d.ts` fixture: the declaration shapes the real
/// file needed, plus a real duplicate member so the empty report means
/// something.
const SDK_COMMON_DECLARATION: &str = "\
declare class DrawModifier {
  drawBehind?(drawContext: number): void;
  drawContent?(drawContext: number): void;
  invalidate(): void;
}
declare class CommonMethod<T> {
  type: number;
  width(value: number): T;
  width(value: string): T;
}
declare class Dup {
  x: number;
  x: string;
}
";

/// The sibling `@ohos.*` declaration the page imports.
const SDK_PROBE_DECLARATION: &str = "export declare const probe: number;\n";

/// Add the two declaration files to the workspace's toolchain SDK.
fn write_sdk_declarations(workspace: &NativeWorkspace) {
    let ets = workspace.sdk_root().join("openharmony/ets");
    let component = ets.join("component");
    std::fs::create_dir_all(&component).unwrap();
    std::fs::write(component.join("common.d.ts"), SDK_COMMON_DECLARATION).unwrap();
    let api = ets.join("api");
    std::fs::create_dir_all(&api).unwrap();
    std::fs::write(api.join("@ohos.probe.d.ts"), SDK_PROBE_DECLARATION).unwrap();
}

/// The LSP position of the `occurrence`-th plain `needle` in `source`.
fn position_of_in(source: &str, needle: &str, occurrence: usize) -> Value {
    let mut seen = 0usize;
    let mut offset = 0usize;
    for (index, _) in source.match_indices(needle) {
        if seen == occurrence {
            offset = index;
            break;
        }
        seen += 1;
    }
    assert_eq!(
        seen, occurrence,
        "{needle} #{occurrence} not found in {source:?}"
    );
    position_at_offset(source, offset)
}

/// The LSP position of a byte offset in `source`.
fn position_at_offset(source: &str, offset: usize) -> Value {
    let mut line = 0u32;
    let mut line_start = 0usize;
    for (index, byte) in source.bytes().enumerate().take(offset) {
        if byte == b'\n' {
            line += 1;
            line_start = index + 1;
        }
    }
    json!({ "line": line, "character": (offset - line_start) as u32 })
}

// ---------------------------------------------------------------------------
// Opt-in: a real DevEco installation and a real HarmonyOS project
// ---------------------------------------------------------------------------
//
// These tests are `#[ignore]`d on purpose: they are the only part of the suite
// that reads a *user's* installation, so they never run in the default gates
// and never fail on a machine that has none. Every path arrives through the
// environment — no user path is baked into the repository — and nothing in
// them writes to the installation or to the project.

/// An opt-in directory from the environment, checked to exist.
fn opt_in_dir(variable: &str) -> PathBuf {
    let value = std::env::var(variable)
        .unwrap_or_else(|_| panic!("{variable} must name a directory to run this test"));
    let path = PathBuf::from(&value);
    assert!(path.is_dir(), "{variable}={value} is not a directory");
    path
}

/// The whole P0 chain against a real installation: the installed Hvigor/Ohpm
/// and element schemas drive completion and validation, `$r('app.type.name')`
/// and `$type:name` reach their declarations (including a qualifier variant)
/// while those declaration files stay closed, and the session ends cleanly.
///
/// ```text
/// HAPX_E2E_DATA_DIR="$HOME/Library/Application Support/hapx" \
/// HAPX_E2E_TOOLCHAIN=api-26.0.0.105 \
/// HAPX_E2E_PROJECT="$HOME/Code/MyApplication" \
///   cargo test -p hapx --test lsp_native_process -- --ignored --nocapture \
///     the_real_installation_serves_config_schemas_and_resource_links_over_stdio
/// ```
#[test]
#[ignore = "opt-in: reads a real hapx toolchain store and a real HarmonyOS project"]
fn the_real_installation_serves_config_schemas_and_resource_links_over_stdio() {
    let project = opt_in_dir("HAPX_E2E_PROJECT");
    let data_dir = opt_in_dir("HAPX_E2E_DATA_DIR");
    let toolchain = std::env::var("HAPX_E2E_TOOLCHAIN")
        .expect("HAPX_E2E_TOOLCHAIN must name a registered toolchain, e.g. api-26.0.0.105");
    let cache = tempfile::tempdir().expect("a cache tempdir");
    let state = tempfile::tempdir().expect("a state tempdir");

    let mut process = start_hapx_with_toolchain(
        &project,
        &data_dir,
        cache.path(),
        state.path(),
        &toolchain,
        &["--experimental"],
        &[&project],
    );
    process
        .initialize(json!({ "processId": null, "rootUri": null, "capabilities": {} }))
        .response_result
        .expect("the native backend initializes against the real installation");
    process.initialized();
    let mut id = 2;

    // -- A. The installed element-resource schema drives completion ----------
    let string_rel = "entry/src/main/resources/base/element/string.json";
    let string_uri = uri_in(&project, string_rel);
    let string_source = std::fs::read_to_string(project.join(string_rel)).expect("string.json");
    process.did_open_as(&string_uri, "json", &string_source);

    // The real file is valid: the installed schema must not invent a problem.
    let clean = pull_diagnostics(&mut process, id, &string_uri);
    id += 1;
    assert!(
        clean.is_empty(),
        "the real element resource file validates cleanly: {clean:#?}"
    );

    // A half-written buffer at the same URI still completes from the schema.
    did_change(&mut process, &string_uri, 2, "{ }");
    let completion = request(
        &mut process,
        id,
        "textDocument/completion",
        json!({
            "textDocument": { "uri": string_uri },
            "position": { "line": 0, "character": 2 },
            "context": { "triggerKind": 1 },
        }),
    );
    id += 1;
    let (items, incomplete) = completion_items(&completion);
    let found = labels(&items);
    for kind in [
        "boolean", "color", "float", "intarray", "integer", "pattern", "plural", "strarray",
        "string", "theme",
    ] {
        assert!(
            found.contains(&kind.to_owned()),
            "the installed element schema must offer `{kind}` at the root, got {found:?}"
        );
    }
    assert!(
        !incomplete,
        "a complete schema answer is not marked incomplete: {completion}"
    );

    // -- B. The same schema reports a real violation, then clears it ---------
    let broken = r#"{"color": [{"name": "brand"}]}"#;
    did_change(&mut process, &string_uri, 3, broken);
    let reported = pull_diagnostics(&mut process, id, &string_uri);
    id += 1;
    assert_eq!(
        reported.len(),
        1,
        "exactly one schema violation is reported: {reported:#?}"
    );
    let message = reported[0]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("value"),
        "the violation names the missing `value` property, got {message:?}"
    );
    assert_eq!(
        reported[0]["severity"],
        json!(1),
        "a missing required property is an error: {:#?}",
        reported[0]
    );
    assert_eq!(
        reported[0]["source"],
        json!("schema"),
        "a schema diagnostic is attributed to the schema: {:#?}",
        reported[0]
    );

    // Restoring the text clears the diagnostic: the overlay is re-analysed, and
    // no stale report survives.
    did_change(&mut process, &string_uri, 4, &string_source);
    let restored = pull_diagnostics(&mut process, id, &string_uri);
    id += 1;
    assert!(
        restored.is_empty(),
        "restoring the text clears the schema diagnostic: {restored:#?}"
    );

    // -- C. `$type:name` reaches closed declarations ------------------------
    // `module.json5` has no installed schema on purpose; references still work.
    let module_rel = "entry/src/main/module.json5";
    let module_uri = uri_in(&project, module_rel);
    let module_source = std::fs::read_to_string(project.join(module_rel)).expect("module.json5");
    process.did_open_as(&module_uri, "json5", &module_source);
    let module_diagnostics = pull_diagnostics(&mut process, id, &module_uri);
    id += 1;
    assert!(
        module_diagnostics.is_empty(),
        "a schema-less manifest reports no schema diagnostic: {module_diagnostics:#?}"
    );

    let string_decl = std::fs::read_to_string(project.join(string_rel)).expect("string.json");
    let definition = request(
        &mut process,
        id,
        "textDocument/definition",
        json!({
            "textDocument": { "uri": module_uri },
            "position": position_of_in(&module_source, "module_desc", 0),
        }),
    );
    id += 1;
    let locations = definition_locations(definition);
    assert_eq!(
        locations.len(),
        1,
        "`$string:module_desc` has one declaration in this project: {locations:#?}"
    );
    assert_eq!(
        locations[0].uri.as_str(),
        uri_in(&project, string_rel),
        "`$string:module_desc` resolves into the entry module's string.json"
    );
    assert_eq!(
        text_at(&string_decl, locations[0].range),
        "module_desc",
        "the location covers the declaration name"
    );

    // A resource declared in base and in a qualifier answers with both, base
    // first, and the hover does not pretend to know the current device.
    let color_rel = "entry/src/main/resources/base/element/color.json";
    let dark_rel = "entry/src/main/resources/dark/element/color.json";
    let definition = request(
        &mut process,
        id,
        "textDocument/definition",
        json!({
            "textDocument": { "uri": module_uri },
            "position": position_of_in(&module_source, "start_window_background", 0),
        }),
    );
    id += 1;
    let locations = definition_locations(definition);
    assert!(
        locations.len() >= 2,
        "`$color:start_window_background` is declared in base and dark: {locations:#?}"
    );
    assert_eq!(
        locations[0].uri.as_str(),
        uri_in(&project, color_rel),
        "the base declaration is offered first: {locations:#?}"
    );
    assert!(
        locations
            .iter()
            .any(|location| location.uri.as_str() == uri_in(&project, dark_rel)),
        "the dark qualifier declaration is offered too: {locations:#?}"
    );
    for location in &locations {
        assert_eq!(
            text_at(
                &std::fs::read_to_string(
                    url::Url::parse(location.uri.as_str())
                        .expect("a valid location URI")
                        .to_file_path()
                        .expect("a file URI")
                )
                .expect("a readable declaration"),
                location.range
            ),
            "start_window_background",
            "every location covers the declaration name: {location:?}"
        );
    }

    let hover = request(
        &mut process,
        id,
        "textDocument/hover",
        json!({
            "textDocument": { "uri": module_uri },
            "position": position_of_in(&module_source, "start_window_background", 0),
        }),
    );
    id += 1;
    let markdown = hover_markdown(&hover);
    for required in ["start_window_background", "color"] {
        assert!(
            markdown.contains(required),
            "the hover names {required:?}, got {markdown:?}"
        );
    }
    assert!(
        !markdown.contains("current device"),
        "the hover must not claim which qualifier the current device uses: {markdown:?}"
    );

    // A profile reference is a file, answered at the start of that file.
    let definition = request(
        &mut process,
        id,
        "textDocument/definition",
        json!({
            "textDocument": { "uri": module_uri },
            "position": position_of_in(&module_source, "main_pages", 0),
        }),
    );
    id += 1;
    let locations = definition_locations(definition);
    assert_eq!(
        locations.len(),
        1,
        "`$profile:main_pages` has one declaration: {locations:#?}"
    );
    assert_eq!(
        locations[0].uri.as_str(),
        uri_in(
            &project,
            "entry/src/main/resources/base/profile/main_pages.json"
        )
    );
    assert_eq!(
        (
            locations[0].range.start.line,
            locations[0].range.start.character
        ),
        (0, 0),
        "a file-backed declaration is answered at its start: {locations:#?}"
    );

    // -- D. `$media:name` reaches the media file ----------------------------
    let layered_rel = "entry/src/main/resources/base/media/layered_image.json";
    let layered_uri = uri_in(&project, layered_rel);
    let layered_source =
        std::fs::read_to_string(project.join(layered_rel)).expect("layered_image.json");
    process.did_open_as(&layered_uri, "json", &layered_source);
    let definition = request(
        &mut process,
        id,
        "textDocument/definition",
        json!({
            "textDocument": { "uri": layered_uri },
            "position": position_of_in(&layered_source, "background", 1),
        }),
    );
    id += 1;
    let locations = definition_locations(definition);
    // The visibility rule is "current module, then AppScope": this project
    // declares `background` in the entry module *and* in `AppScope`, and
    // `entry`'s declaration is offered first. Sibling modules (`share`,
    // `static`) are dependencies and must not appear at all — that is P1 and
    // fails closed.
    assert!(
        !locations.is_empty(),
        "`$media:background` has a declaration: {locations:#?}"
    );
    assert_eq!(
        locations[0].uri.as_str(),
        uri_in(
            &project,
            "entry/src/main/resources/base/media/background.png"
        ),
        "the entry module's media declaration is first: {locations:#?}"
    );
    assert!(
        locations.iter().all(|location| {
            location
                .uri
                .as_str()
                .starts_with(&uri_in(&project, "entry/"))
                || location
                    .uri
                    .as_str()
                    .starts_with(&uri_in(&project, "AppScope/"))
        }),
        "only the current module and AppScope may answer: {locations:#?}"
    );
    assert!(
        locations.iter().any(|location| location
            .uri
            .as_str()
            .starts_with(&uri_in(&project, "AppScope/"))),
        "the AppScope declaration is visible from the module: {locations:#?}"
    );

    // -- E. `$r('app.type.name')` in ETS ------------------------------------
    // The declaration files above stay closed for the whole session: every
    // answer below comes from the index, not from an open document.
    let page_rel = "entry/src/main/ets/pages/Index.ets";
    let page_uri = uri_in(&project, page_rel);
    let page_source = std::fs::read_to_string(project.join(page_rel)).expect("Index.ets");
    process.did_open_as(&page_uri, "ets", &page_source);

    let definition = request(
        &mut process,
        id,
        "textDocument/definition",
        json!({
            "textDocument": { "uri": page_uri },
            "position": position_of_in(&page_source, "page_text_font_size", 0),
        }),
    );
    id += 1;
    let locations = definition_locations(definition);
    assert!(
        !locations.is_empty(),
        "`$r('app.float.page_text_font_size')` has a declaration"
    );
    assert_eq!(
        locations[0].uri.as_str(),
        uri_in(&project, "entry/src/main/resources/base/element/float.json")
    );
    let float_source =
        std::fs::read_to_string(project.join("entry/src/main/resources/base/element/float.json"))
            .expect("float.json");
    assert_eq!(
        text_at(&float_source, locations[0].range),
        "page_text_font_size",
        "the `$r` definition covers the declaration name"
    );

    let hover = request(
        &mut process,
        id,
        "textDocument/hover",
        json!({
            "textDocument": { "uri": page_uri },
            "position": position_of_in(&page_source, "page_text_font_size", 0),
        }),
    );
    id += 1;
    let markdown = hover_markdown(&hover);
    for required in ["page_text_font_size", "50fp"] {
        assert!(
            markdown.contains(required),
            "the `$r` hover carries {required:?}, got {markdown:?}"
        );
    }

    // Segment-aware completion inside the literal.
    let prefix_end = arkts_lsp_test_support::coords::offset_of_any(&page_source, "$r('app.", 0)
        + "$r('app.".len();
    let completion = request(
        &mut process,
        id,
        "textDocument/completion",
        json!({
            "textDocument": { "uri": page_uri },
            "position": position_at_offset(&page_source, prefix_end),
            "context": { "triggerKind": 1 },
        }),
    );
    id += 1;
    let (items, _) = completion_items(&completion);
    let found = labels(&items);
    for kind in ["float", "string"] {
        assert!(
            found.contains(&kind.to_owned()),
            "`$r('app.` offers the visible `{kind}` kind, got {found:?}"
        );
    }

    process.shutdown_and_exit(id);
}

/// Schema files whose bytes are *not* the verified ones. Redistributing
/// Huawei's schemas is not something hapx does, and a verification failure must
/// degrade honestly rather than answer from unverified bytes.
fn write_unverified_schemas(data_dir: &Path) {
    let root = data_dir.join("toolchains/api-6.0-ide-1.0/ide");
    let ohpm = root.join("tools/ohpm/resources/schemas");
    std::fs::create_dir_all(&ohpm).unwrap();
    std::fs::write(
        ohpm.join("oh-package-json5-schema-project.json"),
        r##"{"type":"object","properties":{"unverified-project-key":{"type":"string"}}}"##,
    )
    .unwrap();
    std::fs::write(
        ohpm.join("oh-package-json5-schema.json"),
        r##"{"type":"object","properties":{"unverified-module-key":{"type":"string"}}}"##,
    )
    .unwrap();
    let hvigor = root.join("tools/hvigor/hvigor-ohos-plugin/res/schemas");
    std::fs::create_dir_all(&hvigor).unwrap();
    for name in [
        "ohos-project-build-profile-schema.json",
        "ohos-module-build-profile-schema.json",
    ] {
        std::fs::write(
            hvigor.join(name),
            r##"{"type":"object","properties":{"unverified-build-key":{"type":"string"}}}"##,
        )
        .unwrap();
    }
}

/// A schema whose bytes do not match the recorded SHA-256, or whose JAR is
/// absent, must not become a source of answers: completion stays empty and
/// marked incomplete, no schema diagnostic is invented, and the syntax half
/// still reports real JSON5 errors. This is the honest degradation the plan
/// requires, proven over the real process rather than only in a unit test.
#[test]
fn native_process_degrades_honestly_when_a_schema_is_not_verified() {
    let workspace = NativeWorkspace::new();
    write_unverified_schemas(&workspace.data_dir);
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[&workspace.project],
    );
    process
        .initialize(json!({ "capabilities": {} }))
        .response_result
        .expect("the native server must initialize without a verified schema");
    process.initialized();
    let mut id = 2;

    let build_rel = "build-profile.json5";
    let build_uri = uri_in(&workspace.project, build_rel);
    let build_source =
        std::fs::read_to_string(workspace.project.join(build_rel)).expect("build-profile.json5");
    process.did_open_as(&build_uri, "json5", &build_source);

    // The unverified project schema offers nothing, and says so.
    let completion = request(
        &mut process,
        id,
        "textDocument/completion",
        json!({
            "textDocument": { "uri": build_uri },
            "position": { "line": 0, "character": 2 },
            "context": { "triggerKind": 1 },
        }),
    );
    id += 1;
    let (items, incomplete) = completion_items(&completion);
    assert!(
        items.is_empty(),
        "unverified schema bytes must not produce candidates: {items:#?}"
    );
    assert!(
        incomplete,
        "an unavailable schema is reported as incomplete, never as an empty success: {completion}"
    );

    // No schema diagnostic is invented for a document the server cannot judge.
    let diagnostics = pull_diagnostics(&mut process, id, &build_uri);
    id += 1;
    assert!(
        diagnostics
            .iter()
            .all(|item| item["source"] != json!("schema")),
        "no schema diagnostic without a verified schema: {diagnostics:#?}"
    );

    // The syntax half is independent of the schema and still works.
    did_change(&mut process, &build_uri, 2, r#"{"a": "unterminated}"#);
    let diagnostics = pull_diagnostics(&mut process, id, &build_uri);
    id += 1;
    assert!(
        diagnostics
            .iter()
            .any(|item| item["source"] == json!("json5")),
        "a real JSON5 syntax error is still reported: {diagnostics:#?}"
    );

    process.shutdown_and_exit(id);
}

// ---------------------------------------------------------------------------
// Debug-build protocol trace
// ---------------------------------------------------------------------------

/// Every trace file below `root`, with its name and parsed JSONL lines.
#[cfg(debug_assertions)]
fn trace_lines(root: &Path) -> Vec<(String, String, Vec<Value>)> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root)
        .unwrap_or_else(|error| panic!("the trace root {} is unreadable: {error}", root.display()))
    {
        let entry = entry.expect("a directory entry");
        let directory = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().expect("a file type").is_dir() {
            continue;
        }
        for file in std::fs::read_dir(entry.path()).expect("a project directory") {
            let file = file.expect("a trace file").path();
            let name = file
                .file_name()
                .expect("a trace file name")
                .to_string_lossy()
                .into_owned();
            let text = std::fs::read_to_string(&file).expect("a trace file is UTF-8");
            assert!(text.ends_with('\n'), "every trace line is complete");
            let lines: Vec<Value> = text
                .lines()
                .map(|line| serde_json::from_str(line).expect("one JSON object per line"))
                .collect();
            files.push((directory.clone(), name, lines));
        }
    }
    files
}

/// The native entry records its protocol through the same shared recorder: one
/// directory for the project it serves, both directions, initialize through
/// exit — and `--no-lsp-trace` switches it off.
#[cfg(debug_assertions)]
#[test]
fn the_native_process_records_its_protocol_below_the_hapx_log_directory() {
    let workspace = NativeWorkspace::new();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[&workspace.project],
    );

    let result = process
        .initialize(json!({ "processId": null, "rootUri": null, "capabilities": {} }))
        .response_result
        .expect("the native server must initialize");
    assert_eq!(result["serverInfo"]["name"], json!("arkts-lsp"));
    process.initialized();
    process.did_open(
        &workspace.file_uri(),
        "function greet(name: string): string {\n  return `hello ${name}`;\n}\n",
    );
    process.send(Message::Request(Request::new(
        RequestId::from(2),
        "textDocument/documentSymbol".to_owned(),
        json!({ "textDocument": { "uri": workspace.file_uri() } }),
    )));
    assert!(
        process
            .expect_response(2)
            .response_result
            .expect("documentSymbol must answer")
            .as_array()
            .is_some()
    );
    process.shutdown_and_exit(3);
    process.expect_clean_framing();

    let root = workspace.state_dir.join("logs").join("lsp-trace");
    let files = trace_lines(&root);
    assert_eq!(files.len(), 1, "one project, one directory: {files:?}");
    let (directory, name, lines) = &files[0];
    assert!(
        directory.starts_with("app-"),
        "the directory is named after the project root: {directory}"
    );
    let parsed = arkts_lsp::trace::managed_file(name)
        .unwrap_or_else(|| panic!("a managed session file name: {name}"));
    assert_eq!(
        lines[0]["session"],
        json!(parsed.session),
        "the file id is the line id"
    );
    assert!(
        lines.iter().all(|line| line["scope"] == json!("project")),
        "a native session has one project and no common sink: {lines:#?}"
    );

    let find = |event: &str, method: &str| {
        lines
            .iter()
            .find(|line| {
                line["event"] == json!(event) && line["message"]["method"] == json!(method)
            })
            .unwrap_or_else(|| panic!("no {event} record for {method}: {lines:#?}"))
    };
    let initialize = find("message", "initialize");
    assert_eq!(initialize["direction"], json!("client_to_server"));
    assert_eq!(initialize["boundary"], json!("client"));
    assert_eq!(initialize["message"]["jsonrpc"], json!("2.0"));
    assert_eq!(initialize["project"], json!(directory));

    let answered = lines
        .iter()
        .find(|line| line["event"] == json!("send") && line["message"]["id"] == json!(1))
        .unwrap_or_else(|| panic!("the initialize response: {lines:#?}"));
    assert_eq!(answered["direction"], json!("server_to_client"));
    assert_eq!(answered["outcome"], json!("sent"));
    assert_eq!(
        answered["message"]["result"]["serverInfo"]["name"],
        json!("arkts-lsp")
    );

    let symbols = lines
        .iter()
        .find(|line| line["event"] == json!("send") && line["message"]["id"] == json!(2))
        .unwrap_or_else(|| panic!("the documentSymbol response: {lines:#?}"));
    assert_eq!(symbols["direction"], json!("server_to_client"));
    assert_eq!(symbols["outcome"], json!("sent"));
    assert!(
        symbols["message"]["result"].as_array().is_some(),
        "the recorded response carries its result: {}",
        symbols["message"]
    );
    assert!(
        lines.iter().any(|line| line["event"] == json!("message")
            && line["message"]["method"] == json!("shutdown")),
        "the shutdown request is recorded"
    );
    assert!(
        lines
            .iter()
            .any(|line| line["event"] == json!("message")
                && line["message"]["method"] == json!("exit")),
        "the exit notification is recorded"
    );
    assert!(
        lines
            .iter()
            .any(|line| line["event"] == json!("stream_closed") && line["reason"] == json!("exit")),
        "the end of the client stream is recorded: {lines:#?}"
    );
    let end = lines
        .last()
        .filter(|line| line["event"] == json!("session"))
        .unwrap_or_else(|| panic!("the session end marker: {lines:#?}"));
    assert_eq!(end["phase"], json!("end"));
    assert_eq!(end["dropped"], json!(0));

    // The option is shared with the broker entry: a native session with the
    // trace switched off writes nothing at all.
    let disabled = workspace.parent.join("disabled-state");
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &disabled,
        &["--experimental", "--no-lsp-trace"],
        &[&workspace.project],
    );
    process
        .initialize(json!({ "capabilities": {} }))
        .response_result
        .expect("the native server serves with the trace off");
    process.initialized();
    process.shutdown_and_exit(2);
    assert!(
        !disabled.join("logs").exists(),
        "--no-lsp-trace must not create the trace directory"
    );
}

// ---------------------------------------------------------------------------
// Runtime memory statistics
// ---------------------------------------------------------------------------

/// One `arkts/runtimeStats` round trip, for a level or the session's own.
fn runtime_stats(process: &mut NativeProcess, id: i32, params: Value) -> Value {
    process.send(Message::Request(Request::new(
        RequestId::from(id),
        "arkts/runtimeStats".to_owned(),
        params,
    )));
    let response = process.expect_response(id);
    response
        .response_result
        .unwrap_or_else(|error| panic!("arkts/runtimeStats must answer: {error:?}"))
}

/// The summary line a notification carries, when it is a memory log (issue
fn memory_summary(notification: &Notification) -> Option<String> {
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

/// The **debug stdio entry** installs the mapped backing policy.
///
/// `run_stdio` uses `run_connection_with_stage_trace` under
/// `debug_assertions`, which used to call `dispatch::run` with a bare
/// `FsLoaderIo` and bypass the decorator. This test drives the real binary
/// over pipes, so it exercises exactly that entry rather than the in-memory
/// `run_connection_with_io` helper.
///
/// Debug-only: `env!("CARGO_BIN_EXE_hapx")` names the **dev**-profile
/// binary, and the entry this test exists to cover is compiled only under
/// `debug_assertions`. Run under `cargo test --release`, it would drive the
/// release entry and still pass — green while proving nothing about the debug
/// path. Compiling the test only where the path it covers exists makes that
/// gap explicit instead of a false positive; the release run reports the test
/// as absent.
#[cfg(debug_assertions)]
#[test]
fn native_process_debug_stdio_installs_the_mapped_backing_policy() {
    let workspace = NativeWorkspace::new();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &[
            "--experimental",
            "--no-lsp-trace",
            "--backing-policy",
            "trusted-files",
        ],
        &[&workspace.project],
    );

    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "capabilities": {},
    }));
    assert!(response.response_result.is_ok(), "{response:?}");
    process.initialized();
    process.expect_stderr_contains("backing-policy=trusted-files");

    let document = runtime_stats(&mut process, 2, json!({"level": "detailed"}));
    assert_eq!(
        document["backing"]["mode"],
        json!("trusted-files"),
        "the debug stdio entry must install the selected policy: {document}"
    );
    assert!(
        document["backing"]["mapped_files"]["value"]
            .as_u64()
            .unwrap()
            > 0,
        "the session mapped real project files: {document}"
    );
    assert!(
        document["backing"]["mapped_bytes"]["value"]
            .as_u64()
            .unwrap()
            > 0,
        "{document}"
    );
    process.shutdown_and_exit(3);
}

/// `immutable-generations` has no default root: omitting it is a startup
/// error, never a silent fallback to owned.
#[test]
fn native_process_refuses_an_immutable_policy_without_a_root() {
    let workspace = NativeWorkspace::new();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &[
            "--experimental",
            "--no-lsp-trace",
            "--backing-policy",
            "immutable-generations",
        ],
        &[&workspace.project],
    );
    process.expect_stderr_contains("requires at least one --backing-root");
    let status = process.wait_for_exit();
    assert!(!status.success(), "the invocation must not start");
    assert_eq!(
        process.stdout_bytes(),
        0,
        "a rejected invocation writes no protocol frame"
    );
}

/// An explicit `immutable-generations` root maps the readable text below it;
/// this is the positive counterpart to the missing-root refusal.
#[test]
fn native_process_maps_an_explicit_immutable_generation_root() {
    let workspace = NativeWorkspace::new();
    let root = workspace.project.canonicalize().unwrap();
    let root_arg = root.to_str().expect("the fixture path is UTF-8");
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &[
            "--experimental",
            "--no-lsp-trace",
            "--backing-policy",
            "immutable-generations",
            "--backing-root",
            root_arg,
        ],
        &[&workspace.project],
    );

    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "capabilities": {},
    }));
    assert!(response.response_result.is_ok(), "{response:?}");
    process.initialized();
    process.expect_stderr_contains("backing-policy=immutable-generations");

    let document = runtime_stats(&mut process, 2, json!({"level": "detailed"}));
    assert_eq!(document["backing"]["mode"], json!("immutable-generations"));
    assert!(
        document["backing"]["mapped_files"]["value"]
            .as_u64()
            .unwrap()
            > 0,
        "the explicit root maps the project text: {document}"
    );
    process.shutdown_and_exit(3);
}

/// Start a session from `cwd` with `--backing-policy=immutable-generations`
/// and `root_arg`, then assert that the preload **really mapped** project text.
///
/// The assertion is the point: a root the startup coverage check accepted but
/// the loader's literal prefix comparison did not would report
/// `mode=immutable-generations` with `mapped_files=0` — the silent no-op issue
///  exists to remove ( found exactly that for relative and
/// symlinked spellings).
fn expect_immutable_session_maps(workspace: &NativeWorkspace, cwd: &Path, root_arg: &str) {
    let mut process = start_hapx(
        cwd,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &[
            "--experimental",
            "--no-lsp-trace",
            "--backing-policy",
            "immutable-generations",
            "--backing-root",
            root_arg,
        ],
        &[&workspace.project],
    );

    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "capabilities": {},
    }));
    assert!(response.response_result.is_ok(), "{response:?}");
    process.initialized();
    process.expect_stderr_contains("backing-policy=immutable-generations");

    let document = runtime_stats(&mut process, 2, json!({"level": "detailed"}));
    assert_eq!(document["backing"]["mode"], json!("immutable-generations"));
    assert!(
        document["backing"]["mapped_files"]["value"]
            .as_u64()
            .unwrap()
            > 0,
        "the accepted root {root_arg:?} must map project text, not fall back to owned: {document}"
    );
    process.shutdown_and_exit(3);
}

/// `--backing-root .` from the project root is a relative spelling of the
/// project root: the startup check and the mapping must agree on its resolved
/// path, so the session maps.
#[test]
fn native_process_maps_a_dot_backing_root_from_the_project_root() {
    let workspace = NativeWorkspace::new();
    expect_immutable_session_maps(&workspace, &workspace.project, ".");
}

/// `--backing-root ..` from a project subdirectory resolves to the project
/// root and must map.
#[test]
fn native_process_maps_a_parent_backing_root_from_a_subdirectory() {
    let workspace = NativeWorkspace::new();
    let subdirectory = workspace.project.join("entry");
    assert!(subdirectory.is_dir(), "the fixture has an entry directory");
    expect_immutable_session_maps(&workspace, &subdirectory, "..");
}

/// A symlink to the project root is resolved once, before the policy is built,
/// and must map.
#[cfg(unix)]
#[test]
fn native_process_maps_a_symlinked_backing_root() {
    let workspace = NativeWorkspace::new();
    let link = workspace.parent.join("project-link");
    std::os::unix::fs::symlink(&workspace.project, &link).expect("create the symlink");
    let root_arg = link.to_str().expect("the fixture path is UTF-8");
    expect_immutable_session_maps(&workspace, &workspace.parent, root_arg);
}

/// A workspace the **client** declares in `initialize` can lie outside the
/// startup project root, and its files then take the owned fallback. That is
/// option A for ①: the startup coverage check is not repeated after
/// the handshake, and the fallback is counted, not silent. This session starts
/// without `--project-path` (cwd is the startup project) so the client's
/// `workspaceFolders` is the root `resolve_scope` serves.
#[test]
fn native_process_an_uncovered_client_workspace_is_owned_and_counted() {
    let workspace = NativeWorkspace::new();
    let foreign = workspace.parent.join("foreign");
    write_project(&foreign);
    let foreign_uri = url::Url::from_directory_path(foreign.canonicalize().unwrap())
        .expect("the foreign project path is absolute")
        .to_string();
    let root = workspace.project.canonicalize().unwrap();
    let root_arg = root.to_str().expect("the fixture path is UTF-8");

    let mut process = start_hapx(
        &workspace.project,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &[
            "--experimental",
            "--no-lsp-trace",
            "--backing-policy",
            "immutable-generations",
            "--backing-root",
            root_arg,
        ],
        &[],
    );

    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "workspaceFolders": [{ "uri": foreign_uri, "name": "foreign" }],
        "capabilities": {},
    }));
    assert!(response.response_result.is_ok(), "{response:?}");
    process.initialized();
    process.expect_stderr_contains("backing-policy=immutable-generations");

    let document = runtime_stats(&mut process, 2, json!({"level": "detailed"}));
    assert_eq!(
        document["backing"]["mode"],
        json!("immutable-generations"),
        "the policy is still the one the command line selected: {document}"
    );
    assert_eq!(
        document["backing"]["mapped_files"]["value"],
        json!(0),
        "no root covers the client workspace, so nothing may be mapped: {document}"
    );
    assert!(
        document["backing"]["owned_files"]["value"]
            .as_u64()
            .unwrap()
            > 0,
        "the client workspace's files must be published as owned: {document}"
    );
    let refusals = document["backing"]["refusals"]
        .as_array()
        .expect("the detailed backing section lists every refusal reason");
    let uncovered = refusals
        .iter()
        .find(|entry| entry["reason"] == json!("not-an-immutable-generation"))
        .expect("the uncovered reason is present");
    assert!(
        uncovered["count"]["value"].as_u64().unwrap() > 0,
        "the owned fallback is counted, not silent: {document}"
    );
    process.shutdown_and_exit(3);
}

/// A backing root **below** the project is refused: it covers only that
/// subtree and leaves the rest of the project owned, so the coverage is
/// incomplete. This pins the boundary against accepting a
/// subdirectory root merely because it maps *some* text.
#[test]
fn native_process_refuses_a_backing_root_below_the_project() {
    let workspace = NativeWorkspace::new();
    let entry = workspace.project.join("entry");
    assert!(entry.is_dir(), "the fixture has an entry directory");
    let root_arg = entry.to_str().expect("the fixture path is UTF-8");
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &[
            "--experimental",
            "--no-lsp-trace",
            "--backing-policy",
            "immutable-generations",
            "--backing-root",
            root_arg,
        ],
        &[&workspace.project],
    );

    process.expect_stderr_contains("does not cover the project root");
    let status = process.wait_for_exit();
    assert!(
        !status.success(),
        "a root below the project covers only that subtree and must not start"
    );
    assert_eq!(
        process.stdout_bytes(),
        0,
        "a rejected invocation writes no protocol frame"
    );
}

/// An `immutable-generations` root that does **not** cover the project root
/// maps none of the text the session reads, so the invocation is refused at
/// startup instead of running an `immutable-generations` session whose files
/// are all owned. The counter example is hapx's own store, which
/// sits beside the project and holds shard binaries, not readable source text.
#[test]
fn native_process_refuses_an_immutable_root_that_does_not_cover_the_project() {
    let workspace = NativeWorkspace::new();
    let root_arg = workspace
        .data_dir
        .to_str()
        .expect("the fixture path is UTF-8");
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &[
            "--experimental",
            "--no-lsp-trace",
            "--backing-policy",
            "immutable-generations",
            "--backing-root",
            root_arg,
        ],
        &[&workspace.project],
    );

    process.expect_stderr_contains("does not cover the project root");
    let status = process.wait_for_exit();
    assert!(
        !status.success(),
        "an immutable root that maps nothing must not start a session"
    );
    assert_eq!(
        process.stdout_bytes(),
        0,
        "a rejected invocation writes no protocol frame"
    );
}

/// A root **above** the project root is legal: it covers the project, so the
/// session maps the project's text. This is the boundary the coverage rule
/// must not reject.
#[test]
fn native_process_accepts_an_immutable_root_above_the_project() {
    let workspace = NativeWorkspace::new();
    let root_arg = workspace
        .parent
        .to_str()
        .expect("the fixture path is UTF-8");
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &[
            "--experimental",
            "--no-lsp-trace",
            "--backing-policy",
            "immutable-generations",
            "--backing-root",
            root_arg,
        ],
        &[&workspace.project],
    );

    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "capabilities": {},
    }));
    assert!(response.response_result.is_ok(), "{response:?}");
    process.initialized();
    process.expect_stderr_contains("backing-policy=immutable-generations");

    let document = runtime_stats(&mut process, 2, json!({"level": "detailed"}));
    assert_eq!(document["backing"]["mode"], json!("immutable-generations"));
    assert!(
        document["backing"]["mapped_files"]["value"]
            .as_u64()
            .unwrap()
            > 0,
        "an ancestor root covers the project root: {document}"
    );
    process.shutdown_and_exit(3);
}

/// A real `--memory-stats=basic` session samples its own process and logs its
/// summary through the **client's** log channel; the same session also answers
/// an explicit deep request.
#[test]
fn native_samples_memory_stats_and_answers_an_explicit_snapshot() {
    let workspace = NativeWorkspace::new();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &[
            "--experimental",
            "--memory-stats=basic",
            "--memory-stats-interval=200ms",
        ],
        &[&workspace.project],
    );

    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "capabilities": {},
    }));
    assert!(response.response_result.is_ok(), "{response:?}");
    process.initialized();

    // The session's own level is what the summary advertises.
    process.expect_stderr_contains("memory-stats=basic");
    process.expect_stderr_contains("memory-stats-interval=200ms");

    // The explicit request is available in a sampling session too, and `deep`
    // is a request level rather than the session's.
    let deep = runtime_stats(&mut process, 2, json!({"level": "deep"}));
    assert_eq!(deep["level"], json!("deep"));
    assert_eq!(deep["schema_version"], json!(1));
    assert_eq!(
        deep["consistency"]["atomicity"],
        json!("per_producer_atomic_sequence")
    );
    // The reading is this process, so the pid must be the child's, and the
    // platform reader `hapx` installs must have taken a real reading:
    // `process.rss_bytes` is measured on every platform this binary supports,
    // and a `deep` request reads the allocator's own statistics too.
    assert_eq!(
        deep["process"]["pid"]["value"].as_u64().unwrap(),
        u64::from(process.pid()),
        "{deep}"
    );
    if cfg!(any(target_os = "macos", target_os = "linux")) {
        assert_eq!(
            deep["process"]["rss_bytes"]["availability"],
            json!("measured"),
            "hapx installs the platform reader, so RSS is a measurement: {deep}"
        );
        assert!(
            deep["process"]["rss_bytes"]["value"].as_u64().unwrap() > 0,
            "{deep}"
        );
        assert_eq!(
            deep["process"]["heap_in_use_bytes"]["availability"],
            json!("measured"),
            "the allocator's own statistics are read at deep: {deep}"
        );
    }
    // The counted heap is a measurement in the shipped binary: `main.rs`
    // registers the accounting allocator, so a real session must never report
    // it `unavailable`.
    assert_eq!(
        deep["process"]["heap_tracked_live_bytes"]["availability"],
        json!("measured"),
        "the shipped binary registers the counting allocator: {deep}"
    );
    assert_eq!(
        deep["process"]["heap_tracked_peak_bytes"]["availability"],
        json!("measured"),
        "{deep}"
    );
    assert!(
        deep["process"]["heap_tracked_peak_bytes"]["value"]
            .as_u64()
            .unwrap()
            >= deep["process"]["heap_tracked_live_bytes"]["value"]
                .as_u64()
                .unwrap(),
        "a peak is never below the live total: {deep}"
    );
    assert!(
        deep["requests"]["workers"]["value"].as_u64().unwrap() >= 1,
        "{deep}"
    );

    // The periodic sampler logged at least one summary between the request and
    // here, on the client's own log channel.
    let notification = process.expect_notification_matching("a memory summary", |notification| {
        memory_summary(notification).is_some()
    });
    let line = memory_summary(&notification).expect("the frame is a memory summary");
    assert!(line.contains("level=basic"), "{line}");
    assert!(
        line.contains(&format!("pid={}", process.pid())),
        "the summary names this process: {line}"
    );
    // At `basic` the heap readings are gated with the rest of the heap fields,
    // so the summary says `unavailable` rather than inventing a number; the
    // `deep` request above is where the counted heap is measured.
    assert!(
        line.contains("heap_tracked_live_bytes=unavailable"),
        "a `basic` summary reports the heap as not read: {line}"
    );
    assert!(
        line.contains("rss_bytes=") && !line.contains("rss_bytes=unavailable"),
        "`basic` does read RSS through the platform reader: {line}"
    );
    assert!(
        line.len() <= 512,
        "the periodic line is bounded: {} bytes",
        line.len()
    );

    process.shutdown_and_exit(3);
    // The protocol channel carried the summary; the default sink writes no
    // summary to stderr.
    let stderr = process.stderr_text();
    assert!(
        !stderr.contains("hapx-lsp memory"),
        "a non-verbose session logs on the protocol channel only:\n{stderr}"
    );
}

/// A `--verbose` session writes the structured document, and the summary beside
/// it, to stderr instead of the client's log channel.
#[test]
fn a_verbose_session_writes_the_structured_memory_document_to_stderr() {
    let workspace = NativeWorkspace::new();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &[
            "--experimental",
            "--verbose",
            "--memory-stats=detailed",
            "--memory-stats-interval=200ms",
        ],
        &[&workspace.project],
    );

    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "capabilities": {},
    }));
    assert!(response.response_result.is_ok(), "{response:?}");
    process.initialized();
    process.expect_stderr_contains("memory-stats=detailed");
    process.expect_stderr_contains("hapx-lsp memory | ");

    process.shutdown_and_exit(3);
    let stderr = process.stderr_text();
    // The structured line is a whole document, distinguishable from the
    // summary line beside it by its JSON shape.
    let document = stderr
        .lines()
        .find(|line| line.starts_with('{') && line.contains("\"schema_version\""))
        .expect("the verbose sink writes the document")
        .to_owned();
    let document: Value = serde_json::from_str(&document).expect("a structured document");
    assert_eq!(document["level"], json!("detailed"));
    assert_eq!(
        document["process"]["heap_tracked_live_bytes"]["availability"],
        json!("measured"),
        "the document carries the counted heap of the shipped binary: {document}"
    );
}

/// `off` is the absence of the sampler: the summary says so and no memory line
/// is ever written, while an explicit snapshot is still available.
#[test]
fn off_writes_no_memory_line_and_still_answers_an_explicit_snapshot() {
    let workspace = NativeWorkspace::new();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental"],
        &[&workspace.project],
    );

    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "capabilities": {},
    }));
    assert!(response.response_result.is_ok(), "{response:?}");
    process.initialized();
    process.expect_stderr_contains("memory-stats=off");

    let document = runtime_stats(&mut process, 2, Value::Null);
    assert_eq!(
        document["level"],
        json!("basic"),
        "an explicit request reads at basic when the session is off"
    );

    process.shutdown_and_exit(3);
    let stderr = process.stderr_text();
    assert!(
        !stderr.contains("hapx-lsp memory | "),
        "off must not format or write a sample:\n{stderr}"
    );
}

/// A session interval without a level is refused before the plan is built: it
/// would be silently ignored otherwise, and a user who passes one means to
/// observe something.
#[test]
fn an_interval_without_a_level_is_refused_before_stdio() {
    let workspace = NativeWorkspace::new();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--memory-stats-interval=500ms"],
        &[&workspace.project],
    );
    let status = process.wait_for_exit();
    assert!(!status.success(), "a refused invocation exits non-zero");
    assert_eq!(process.stdout_bytes(), 0, "nothing reaches stdout");
    process.expect_stderr_contains("--memory-stats=basic");
}

/// `deep` is an explicit request level, not a session mode.
#[test]
fn deep_is_refused_as_a_session_level() {
    let workspace = NativeWorkspace::new();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--memory-stats=deep"],
        &[&workspace.project],
    );
    let status = process.wait_for_exit();
    assert!(!status.success(), "a refused invocation exits non-zero");
    assert_eq!(process.stdout_bytes(), 0, "nothing reaches stdout");
    process.expect_stderr_contains("unknown memory-stats level");
    process.expect_stderr_contains("requested explicitly");
}

/// Without `--experimental` the invocation runs the DevEco broker, whose
/// language server is another process: the memory options are refused before
/// anything starts, rather than ignored or answered with hapx's own numbers.
#[test]
fn the_broker_backend_refuses_the_native_memory_options() {
    let workspace = NativeWorkspace::new();
    // The whole option belongs to the native backend, so even its explicit
    // default is refused here: accepting `--memory-stats=off` on the broker
    // would still be accepting a declaration about a process this invocation is
    // not going to run.
    for options in [
        &["--memory-stats=basic"][..],
        &["--memory-stats=detailed", "--memory-stats-interval=750ms"][..],
        &["--memory-stats-interval=750ms"][..],
        &["--memory-stats=off"][..],
    ] {
        let mut process = start_hapx(
            &workspace.parent,
            &workspace.data_dir,
            &workspace.cache_dir,
            &workspace.state_dir,
            options,
            &[&workspace.project],
        );
        let status = process.wait_for_exit();
        assert!(!status.success(), "a refused invocation exits non-zero");
        assert_eq!(process.stdout_bytes(), 0, "nothing reaches stdout");
        // clap's own refusal names the flag the options require, exactly as it
        // does for every other native-only option.
        process.expect_stderr_contains("--experimental");
    }
}

/// `--verbose` keeps its existing meaning: it adds detail to what a session
/// already prints. It neither enables sampling nor triggers a deep read.
#[test]
fn verbose_does_not_start_the_sampler() {
    let workspace = NativeWorkspace::new();
    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--verbose"],
        &[&workspace.project],
    );

    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "capabilities": {},
    }));
    assert!(response.response_result.is_ok(), "{response:?}");
    process.initialized();
    process.expect_stderr_contains("memory-stats=off");
    // `--verbose` does print the resolved cache path; the point is that it did
    // not start the observation.
    process.expect_stderr_contains("cache ");

    let document = runtime_stats(&mut process, 2, Value::Null);
    assert_eq!(document["level"], json!("basic"));

    process.shutdown_and_exit(3);
    let stderr = process.stderr_text();
    assert!(
        !stderr.contains("hapx-lsp memory | "),
        "--verbose must not start the sampler:\n{stderr}"
    );
}

/// Reaching `--scan-depth` is an ordinary search boundary, not a truncation
/// A process-level probe: a project two levels below
/// the workspace root with `--scan-depth 0` stays **not found**, the session is
/// detached, and the verbose report says `coverage=complete` rather than
/// claiming a truncated search.
#[test]
fn native_reports_a_depth_boundary_as_complete_not_truncated() {
    let workspace = NativeWorkspace::new();
    let root = workspace.parent.join("shallow-workspace");
    let deep_project = root.join("nested/app");
    write_project(&deep_project);

    let mut process = start_hapx(
        &root,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--verbose", "--scan-depth", "0"],
        &[],
    );
    let root_uri = url::Url::from_directory_path(arkts_lsp::text::normalize_path_spelling(
        root.canonicalize().unwrap(),
    ))
    .expect("the workspace path is absolute")
    .to_string();
    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "workspaceFolders": [{ "uri": root_uri, "name": "ws" }],
        "capabilities": {},
    }));
    assert!(
        response.response_result.is_ok(),
        "a shallow workspace still initializes: {response:?}"
    );
    process.initialized();

    let notice = process.expect_log_message_containing("as a detached file service");
    assert!(
        notice.contains(&normalized(&root)),
        "the notice names the workspace: {notice}"
    );
    process.expect_stderr_contains("coverage=complete");
    process.expect_stderr_contains("discovered=0");
    let stderr = process.stderr();
    assert!(
        !stderr.contains("coverage=truncated"),
        "the depth boundary must not be reported as a truncated scan: {stderr}"
    );

    process.shutdown_and_exit(2);
}

/// In `auto`, an explicit project does not suppress automatic discovery: the
/// workspace project is still found beside it ( confirmed
/// contract). The verbose report names both roots, and the session serves the
/// explicit one first; both roots are hosted by this one process.
#[test]
fn native_auto_supplements_an_explicit_project_with_the_workspace() {
    let workspace = NativeWorkspace::new();
    let external = tempfile::tempdir().expect("external tempdir");
    let external_project = external.path().join("external-app");
    write_project(&external_project);

    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--verbose"],
        &[&external_project],
    );
    let root_uri = url::Url::from_directory_path(workspace.parent.canonicalize().unwrap())
        .expect("the workspace path is absolute")
        .to_string();
    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "workspaceFolders": [{ "uri": root_uri, "name": "ws" }],
        "capabilities": {},
    }));
    assert!(
        response.response_result.is_ok(),
        "explicit plus automatic discovery initializes: {response:?}"
    );
    process.initialized();

    process.expect_stderr_contains("explicit-projects=1");
    process.expect_stderr_contains("discovered=2");
    process.expect_stderr_contains("scope=attached");
    // Hosting every discovered project makes the enumeration's coverage the
    // session's coverage: two loaded contexts are no longer a partial answer.
    process.expect_stderr_contains("coverage=complete");

    process.shutdown_and_exit(2);
}

/// File-driven discovery crosses the initial scan budget: with `--scan-depth 0`
/// the workspace initializes detached, and a `didOpen` below the workspace
/// still loads the owning project's full context.
#[test]
fn native_did_open_reaches_a_project_below_the_scan_depth() {
    let workspace = NativeWorkspace::new();
    let root = workspace.parent.join("shallow-workspace");
    let deep_project = root.join("nested/app");
    write_project(&deep_project);

    let mut process = start_hapx(
        &root,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--scan-depth", "0"],
        &[],
    );
    let root_uri = url::Url::from_directory_path(root.canonicalize().unwrap())
        .expect("the workspace path is absolute")
        .to_string();
    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "workspaceFolders": [{ "uri": root_uri, "name": "ws" }],
        "capabilities": {},
    }));
    assert!(
        response.response_result.is_ok(),
        "the shallow workspace initializes: {response:?}"
    );
    process.initialized();
    process.expect_log_message_containing("as a detached file service");

    process.did_open(
        &uri_in(&deep_project, "entry/src/main/ets/pages/Index.ets"),
        "export const deep = 1;\n",
    );
    let status = request(&mut process, 2, "arkts/workspaceStatus", json!({}));
    let deep = normalized(&deep_project);
    assert!(
        status["contexts"].as_array().is_some_and(|contexts| {
            contexts
                .iter()
                .any(|context| context["root"] == deep.as_str() && context["mode"] == "project")
        }),
        "the opened file loads its owning project beyond the scan budget: {status}"
    );
    process.shutdown_and_exit(3);
}

/// One native process hosts two discovered projects and answers for both; the
/// host is the process itself, not a per-project child LSP.
#[test]
fn native_process_hosts_two_projects_without_a_per_project_server() {
    let workspace = NativeWorkspace::new();
    let second = workspace.parent.join("second-app");
    write_project(&second);

    let mut process = start_hapx(
        &workspace.parent,
        &workspace.data_dir,
        &workspace.cache_dir,
        &workspace.state_dir,
        &["--experimental", "--verbose"],
        &[],
    );
    let root_uri = url::Url::from_directory_path(workspace.parent.canonicalize().unwrap())
        .expect("the workspace path is absolute")
        .to_string();
    let response = process.initialize(json!({
        "processId": null,
        "rootUri": null,
        "workspaceFolders": [{ "uri": root_uri, "name": "ws" }],
        "capabilities": {},
    }));
    assert!(
        response.response_result.is_ok(),
        "the two-project workspace initializes: {response:?}"
    );
    process.initialized();
    process.expect_stderr_contains("discovered=2");

    process.did_open(
        &uri_in(&workspace.project, "entry/src/main/ets/pages/Index.ets"),
        "export const first = 1;\n",
    );
    process.did_open(
        &uri_in(&second, "entry/src/main/ets/pages/Index.ets"),
        "export const second = 2;\n",
    );
    let status = request(&mut process, 2, "arkts/workspaceStatus", json!({}));
    let expected = [normalized(&workspace.project), normalized(&second)];
    let project_roots: Vec<&str> = status["contexts"]
        .as_array()
        .expect("contexts")
        .iter()
        .filter(|context| context["mode"] == "project")
        .filter_map(|context| context["root"].as_str())
        .collect();
    assert!(
        expected
            .iter()
            .all(|root| project_roots.contains(&root.as_str())),
        "one process keeps both project contexts: {status}"
    );
    process.shutdown_and_exit(3);
}
