//! Protocol end-to-end over the real server dispatcher with an in-memory
//! connection (channel C deliverable 6, the in-process half).
//!
//! This drives `arkts_lsp::server::run_connection_with_io` exactly as the stdio
//! transport does — `initialize`, `didOpen`, completion/definition/hover,
//! pull diagnostics, a watched-file notification, `shutdown`/`exit` — with a
//! temporary project on disk (for `ProjectModel` discovery) and a recording
//! in-memory provider for every load. No schema registry is loaded here (the
//! caller supplied no DevEco root), so the configuration answers are the honest
//! no-schema ones; the real-schema flow is the opt-in `#[ignore]`d process test
//! and the hapx process test.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::ServerConfig;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp_test_support::coords::{position_after, position_of};
use arkts_lsp_test_support::protocol::{
    did_open, initialize_request_with_capabilities, initialized, notify, receive_response,
    receive_result, recv_until, request, shutdown_session, spawn_server_with_io,
    watched_files_client_capabilities,
};
use lsp_server::{Connection, Message};

const BUILD_PROFILE: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n";
const MODULE_MANIFEST: &str = "{\n  \"name\": \"entry\",\n  \"type\": \"entry\",\n  \"srcEntry\": \"./ets/pages/Index.ets\"\n}\n";
const PAGE: &str = "const title = $r('app.string.app_name');\n";
const ELEMENT: &str =
    "{\n  \"string\": [\n    { \"name\": \"app_name\", \"value\": \"App\" }\n  ]\n}\n";

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    io: Arc<MemLoaderIo>,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let ets = root.join("entry/src/main/ets/pages");
    let resources = root.join("entry/src/main/resources/base/element");
    std::fs::create_dir_all(&ets).expect("ets dir");
    std::fs::create_dir_all(&resources).expect("resources dir");
    std::fs::write(root.join("build-profile.json5"), BUILD_PROFILE).expect("build profile");
    std::fs::write(root.join("entry/src/main/module.json5"), MODULE_MANIFEST).expect("manifest");
    std::fs::write(ets.join("Index.ets"), PAGE).expect("page");
    std::fs::write(resources.join("string.json"), ELEMENT).expect("element");
    // A `.jsonc` file under the resource root: the load must not publish it as
    // a configuration document, so the closed-document boundary in
    // `a_jsonc_document_is_not_routed_to_the_configuration_pipeline` has a real
    // file to disprove.
    std::fs::write(resources.join("extra.jsonc"), "{ }").expect("closed jsonc");

    let io = Arc::new(MemLoaderIo::new());
    io.add_file(ets.join("Index.ets"), PAGE)
        .add_file(resources.join("string.json"), ELEMENT)
        .add_file(resources.join("extra.jsonc"), "{ }");
    Fixture {
        _temp: temp,
        root,
        io,
    }
}

fn open_as(connection: &Connection, uri: &str, language_id: &str, text: &str) {
    connection
        .sender
        .send(notify(
            "textDocument/didOpen",
            serde_json::json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": 1,
                    "text": text,
                }
            }),
        ))
        .expect("send didOpen");
    // The notification is fire-and-forget; a request behind it is the barrier
    // that proves the server applied it (messages are processed in order).
}

fn start(fixture: &Fixture) -> (Connection, std::thread::JoinHandle<anyhow::Result<()>>) {
    let config = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    );
    let (client, handle) = spawn_server_with_io(config, fixture.io.clone());
    // This session needs the post-handshake watcher registration, so its client
    // advertises dynamic registration (the server's gate).
    client
        .sender
        .send(initialize_request_with_capabilities(
            &fixture.root,
            watched_files_client_capabilities(),
        ))
        .expect("initialize");
    let response = receive_response(&client, 1);
    let result = response.response_result.expect("initialize succeeds");
    // The JSON/JSON5 family is advertised: completion (with the two triggers),
    // hover, definition and pull diagnostics.
    assert!(
        result["capabilities"]["completionProvider"]["triggerCharacters"]
            .as_array()
            .is_some_and(|chars| {
                chars.iter().any(|c| c == ".") && chars.iter().any(|c| c == "\"")
            }),
        "completion triggers: {result}"
    );
    assert_eq!(
        result["capabilities"]["hoverProvider"],
        serde_json::json!(true)
    );
    assert_eq!(
        result["capabilities"]["definitionProvider"],
        serde_json::json!(true)
    );
    assert!(
        result["capabilities"]["diagnosticProvider"].is_object(),
        "pull diagnostics: {result}"
    );
    client.sender.send(initialized()).expect("initialized");
    (client, handle)
}

/// The whole flow: `$r` features over the wire in ETS, configuration routing
/// for a `.json`, pull diagnostics with a stable result id and an `unchanged`
/// repeat, then a watched-file notification and a clean shutdown.
#[test]
fn the_server_serves_the_config_and_resource_flow_over_the_protocol() {
    let fixture = fixture();
    let (client, handle) = start(&fixture);
    let mut id = 2;

    // -- ETS `$r` completion and definition ---------------------------------
    let page = fixture.root.join("entry/src/main/ets/pages/Index.ets");
    let page_uri = arkts_lsp_test_support::protocol::path_uri(&page.to_string_lossy());
    open_as(&client, &page_uri, "ets", PAGE);
    {
        let params = serde_json::json!({
            "textDocument": { "uri": page_uri },
            "position": serde_json::to_value(position_after(PAGE, "app_name", 0))
                .expect("position"),
            "context": { "triggerKind": 1 },
        });
        client
            .sender
            .send(request(id, "textDocument/completion", params))
            .expect("completion");
        let result = receive_result(&client, id);
        id += 1;
        let labels: Vec<&str> = result["items"]
            .as_array()
            .expect("items")
            .iter()
            .filter_map(|item| item["label"].as_str())
            .collect();
        assert!(
            labels.contains(&"app_name"),
            "the $r resource candidate reaches the client: {labels:?}"
        );
    }
    {
        let params = serde_json::json!({
            "textDocument": { "uri": page_uri },
            "position": serde_json::to_value(position_of(PAGE, "app.string.app_name", 0)).expect("position"),
        });
        client
            .sender
            .send(request(id, "textDocument/definition", params))
            .expect("definition");
        let result = receive_result(&client, id);
        id += 1;
        let array = result.as_array().cloned().unwrap_or_else(|| vec![result]);
        assert_eq!(array.len(), 1, "one app_name declaration: {array:?}");
        assert!(
            array[0]["uri"]
                .as_str()
                .is_some_and(|uri| uri.ends_with("/base/element/string.json")),
            "{array:?}"
        );
    }

    // -- A `.json` document routes to the configuration pipeline ------------
    let element = fixture
        .root
        .join("entry/src/main/resources/base/element/string.json");
    let element_uri = arkts_lsp_test_support::protocol::path_uri(&element.to_string_lossy());
    open_as(&client, &element_uri, "json", "{ }");
    {
        let params = serde_json::json!({
            "textDocument": { "uri": element_uri },
            "position": { "line": 0, "character": 2 },
            "context": { "triggerKind": 1 },
        });
        client
            .sender
            .send(request(id, "textDocument/completion", params))
            .expect("config completion");
        let result = receive_result(&client, id);
        id += 1;
        // A configuration `CompletionList` (never `null`, never an ArkTS
        // array), honestly incomplete because no schema is loaded here.
        assert!(result["items"].is_array(), "{result}");
        assert_eq!(
            result["isIncomplete"],
            serde_json::json!(true),
            "no schema is an honest incompleteness: {result}"
        );
    }
    let first_id = {
        let params = serde_json::json!({ "textDocument": { "uri": element_uri } });
        client
            .sender
            .send(request(id, "textDocument/diagnostic", params))
            .expect("diagnostic");
        let result = receive_result(&client, id);
        id += 1;
        assert_eq!(result["kind"], serde_json::json!("full"), "{result}");
        result["resultId"]
            .as_str()
            .expect("a full report carries a result id")
            .to_string()
    };
    {
        let params = serde_json::json!({
            "textDocument": { "uri": element_uri },
            "previousResultId": first_id,
        });
        client
            .sender
            .send(request(id, "textDocument/diagnostic", params))
            .expect("diagnostic again");
        let result = receive_result(&client, id);
        id += 1;
        assert_eq!(
            result["kind"],
            serde_json::json!("unchanged"),
            "the same document at the same schema/index revision is unchanged: {result}"
        );
    }

    // -- A watched-file notification updates the published inputs -----------
    fixture.io.set_text(&element, "{\n  \"string\": []\n}\n");
    client
        .sender
        .send(notify(
            "workspace/didChangeWatchedFiles",
            serde_json::json!({
                "changes": [{ "uri": element_uri, "type": 2 }]
            }),
        ))
        .expect("watched files");
    // A following request is the barrier: the batch was applied before it was
    // served, and the declaration is gone from the index.
    let params = serde_json::json!({
        "textDocument": { "uri": page_uri },
        "position": serde_json::to_value(position_of(PAGE, "app.string.app_name", 0)).expect("position"),
    });
    client
        .sender
        .send(request(id, "textDocument/definition", params))
        .expect("definition after the batch");
    let result = receive_result(&client, id);
    let _ = id;
    assert!(
        result.is_null(),
        "the deleted declaration no longer answers: {result}"
    );

    // -- Shutdown and exit ---------------------------------------------------
    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// A `.jsonc` document is not a HarmonyOS configuration route:
/// neither the `.jsonc` path nor the editor's built-in `jsonc` language id
/// reaches the configuration pipeline, the watcher registration does not ask
/// for `**/*.jsonc`, and a closed `.jsonc` under a resource root is not
/// published by the load. The unclaimed answer is the same conservative empty
/// result an unknown extension gets, so a `.jsonc` buffer cannot obtain a
/// HarmonyOS schema.
///
/// [`DocumentKind::Other`]: arkts_lsp::text::DocumentKind::Other
#[test]
fn a_jsonc_document_is_not_routed_to_the_configuration_pipeline() {
    let fixture = fixture();
    let (client, handle) = start(&fixture);
    let mut id = 2;

    // -- The post-handshake registration does not name `**/*.jsonc` ----------
    let registration = recv_until(&client, |message| {
        matches!(
            message,
            Message::Request(request) if request.method == "client/registerCapability"
        )
    });
    let Message::Request(registration) = registration else {
        unreachable!("the predicate matched a request");
    };
    let params: lsp_types::RegistrationParams =
        serde_json::from_value(registration.params).expect("registration params");
    let globs: Vec<String> = params.registrations[0]
        .register_options
        .as_ref()
        .and_then(|options| {
            serde_json::from_value::<lsp_types::DidChangeWatchedFilesRegistrationOptions>(
                options.clone(),
            )
            .ok()
        })
        .expect("watcher options")
        .watchers
        .iter()
        .map(|watcher| match &watcher.glob_pattern {
            lsp_types::GlobPattern::String(glob) => glob.clone(),
            other => panic!("expected a plain glob, got {other:?}"),
        })
        .collect();
    assert!(
        !globs.iter().any(|glob| glob == "**/*.jsonc"),
        "a `.jsonc` buffer belongs to the editor's built-in JSONC support, not \
         to this server's configuration watcher: {globs:?}"
    );
    assert!(
        globs.iter().any(|glob| glob == "**/*.json5"),
        "the HarmonyOS manifests stay watched: {globs:?}"
    );
    assert!(
        globs.iter().any(|glob| glob == "**/*.json"),
        "the resource documents stay watched: {globs:?}"
    );

    // -- Open `.jsonc` under both declarations a client may send ------------
    let reference = "{\n  \"name\": \"$string:app_name\"\n}\n";
    for (file, language_id) in [("module.jsonc", "json5"), ("feature.jsonc", "jsonc")] {
        let path = fixture.root.join("entry/src/main").join(file);
        let uri = arkts_lsp_test_support::protocol::path_uri(&path.to_string_lossy());
        open_as(&client, &uri, language_id, reference);
        let position =
            serde_json::to_value(position_of(reference, "app_name", 0)).expect("position");

        // Completion is the unclaimed-document answer, never the configuration
        // list an open `.json5`/`.json` buffer gets.
        let params = serde_json::json!({
            "textDocument": { "uri": uri },
            "position": position,
            "context": { "triggerKind": 1 },
        });
        client
            .sender
            .send(request(id, "textDocument/completion", params))
            .expect("completion");
        let result = receive_result(&client, id);
        id += 1;
        assert_eq!(
            result,
            serde_json::json!({ "isIncomplete": false, "items": [] }),
            "{language_id}: a `.jsonc` buffer gets no configuration completion: {result}"
        );

        // Hover and definition stay empty: no resource reference is resolved.
        for method in ["textDocument/hover", "textDocument/definition"] {
            let params = serde_json::json!({
                "textDocument": { "uri": uri },
                "position": position,
            });
            client
                .sender
                .send(request(id, method, params))
                .expect("hover/definition");
            let result = receive_result(&client, id);
            id += 1;
            assert!(
                result.is_null(),
                "{language_id}: `{method}` must not resolve a `$string:name` reference \
                 in `.jsonc`: {result}"
            );
        }

        // Pull diagnostics answer the unclaimed full report: no result id and
        // no schema/syntax item, so the buffer cannot be mistaken for a
        // configuration document.
        let params = serde_json::json!({ "textDocument": { "uri": uri } });
        client
            .sender
            .send(request(id, "textDocument/diagnostic", params))
            .expect("diagnostic");
        let result = receive_result(&client, id);
        id += 1;
        assert_eq!(result["kind"], serde_json::json!("full"), "{result}");
        assert!(
            result["resultId"].is_null(),
            "an unclaimed report carries no configuration result id: {result}"
        );
        assert_eq!(
            result["items"],
            serde_json::json!([]),
            "an unclaimed `.jsonc` reports no schema/syntax item: {result}"
        );
    }

    // -- A broken `.jsonc` is not diagnosed as a configuration document -----
    let broken = fixture.root.join("entry/src/main/broken.jsonc");
    let broken_uri = arkts_lsp_test_support::protocol::path_uri(&broken.to_string_lossy());
    open_as(&client, &broken_uri, "json5", "{ \"a\": 1\n");
    let params = serde_json::json!({ "textDocument": { "uri": broken_uri } });
    client
        .sender
        .send(request(id, "textDocument/diagnostic", params))
        .expect("diagnostic");
    let result = receive_result(&client, id);
    id += 1;
    assert_eq!(
        result["items"],
        serde_json::json!([]),
        "the configuration JSON5 syntax stage must not run on `.jsonc`: {result}"
    );

    // -- A closed `.jsonc` under a resource root answers nothing ------------
    // The fixture wrote it on disk; the load classifies resource files through
    // `DocumentKind`, so it was never published and no query reads it.
    let on_disk = fixture
        .root
        .join("entry/src/main/resources/base/element/extra.jsonc");
    let on_disk_uri = arkts_lsp_test_support::protocol::path_uri(&on_disk.to_string_lossy());
    let params = serde_json::json!({
        "textDocument": { "uri": on_disk_uri },
        "position": { "line": 0, "character": 2 },
        "context": { "triggerKind": 1 },
    });
    client
        .sender
        .send(request(id, "textDocument/completion", params))
        .expect("closed completion");
    let result = receive_result(&client, id);
    let _ = id;
    assert_eq!(
        result,
        serde_json::json!({ "isIncomplete": false, "items": [] }),
        "a closed `.jsonc` is not published by the load and answers the empty list: {result}"
    );

    // -- Cleanup ------------------------------------------------------------
    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// A document-scoped request for a non-`file:` URI is answered with an empty
/// result, never a panic or an error that ends the session.
#[test]
fn a_non_file_uri_is_answered_empty_over_the_protocol() {
    let fixture = fixture();
    let (client, handle) = start(&fixture);
    let uri = "untitled:Untitled-1";
    open_as(&client, uri, "json", "{ }");
    let params = serde_json::json!({
        "textDocument": { "uri": uri },
        "position": { "line": 0, "character": 2 },
        "context": { "triggerKind": 1 },
    });
    client
        .sender
        .send(request(2, "textDocument/completion", params))
        .expect("completion");
    let result = receive_result(&client, 2);
    assert_eq!(
        result["items"].as_array().map(Vec::len),
        Some(0),
        "{result}"
    );
    assert_eq!(result["isIncomplete"], serde_json::json!(false));

    // The session is still alive: a real request behind it is answered.
    let page = fixture.root.join("entry/src/main/ets/pages/Index.ets");
    let page_uri = arkts_lsp_test_support::protocol::path_uri(&page.to_string_lossy());
    client
        .sender
        .send(did_open(&page_uri, 1, PAGE))
        .expect("page open");
    client
        .sender
        .send(request(
            3,
            "textDocument/hover",
            serde_json::json!({
                "textDocument": { "uri": page_uri },
                "position": serde_json::to_value(position_of(PAGE, "app.string.app_name", 0)).expect("position"),
            }),
        ))
        .expect("hover");
    let response = receive_response(&client, 3);
    assert!(
        response.response_result.is_ok(),
        "the session survived the hostile URI"
    );
    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}

/// The fixture's resource root is a real directory; a sanity check that the
/// helper paths line up with what discovery built.
#[test]
fn the_fixture_project_is_discovered_with_its_module() {
    let fixture = fixture();
    let project = arkts_lsp::project::model::ProjectModel::discover(&fixture.root)
        .expect("the fixture project discovers");
    assert_eq!(project.modules.len(), 1);
    assert_eq!(project.modules[0].name, "entry");
    assert!(
        Path::new(&fixture.root)
            .join("entry/src/main/resources")
            .is_dir()
    );
}

/// The three routed capabilities over the protocol, one route each: a source
/// symbol (navigation core), a `$r` resource reference (the resource half) and
/// a `.json5` `$string:name` reference (the configuration pipeline).
///
/// These are the protocol's exact shapes, not label subsets: scalar definition
/// (and `null` for the unclaimed document pinned by the sibling `.jsonc` test),
/// the Markdown hover rendering with its range, and the completion list's
/// labels, item projections and `isIncomplete`. `features::routing` supplies
/// the route, Definition/Hover source-resource precedence, and the completion
/// merge; every semantic value still comes from its owning module. The order
/// of the resource items is the owner's and is pinned here so a merge that
/// prepends or reverses them fails.
#[test]
fn definition_hover_and_completion_keep_their_protocol_shapes() {
    const PAGE_WITH_SYMBOL: &str = "const title = $r('app.string.app_name');\nconst value = 1;\nvalue;\nconst other = $r('app.');\nvale\n";
    const CONFIG: &str = "{\n  \"name\": \"$string:app_name\"\n}\n";

    let fixture = fixture();
    let (client, handle) = start(&fixture);
    let page = fixture.root.join("entry/src/main/ets/pages/Index.ets");
    let page_uri = arkts_lsp_test_support::protocol::path_uri(&page.to_string_lossy());
    let element = fixture
        .root
        .join("entry/src/main/resources/base/element/string.json");
    let element_uri = arkts_lsp_test_support::protocol::path_uri(&element.to_string_lossy());
    let element_path = arkts_lsp::text::normalize_path_spelling(&element)
        .to_string_lossy()
        .into_owned();
    open_as(&client, &page_uri, "ets", PAGE_WITH_SYMBOL);
    let mut id = 2;

    // -- Source symbol: definition, hover and scope completion ---------------
    let params = serde_json::json!({
        "textDocument": { "uri": page_uri },
        "position": serde_json::to_value(position_of(PAGE_WITH_SYMBOL, "value", 1)).expect("position"),
    });
    client
        .sender
        .send(request(id, "textDocument/definition", params))
        .expect("symbol definition");
    // Every non-empty definition answer is the array shape, including one
    // location: that is the reference server's declaration-target identity
    // (`document_definition` in `features/routing.rs`).
    assert_eq!(
        receive_result(&client, id),
        serde_json::json!([{
            "uri": page_uri,
            "range": {
                "start": { "line": 1, "character": 6 },
                "end": { "line": 1, "character": 11 },
            },
        }]),
        "a single source declaration is the array shape"
    );
    id += 1;

    let params = serde_json::json!({
        "textDocument": { "uri": page_uri },
        "position": serde_json::to_value(position_of(PAGE_WITH_SYMBOL, "value", 0)).expect("position"),
    });
    client
        .sender
        .send(request(id, "textDocument/hover", params))
        .expect("symbol hover");
    // The inferred type of a lowered top-level expression joins the
    // declaration headline (`const value: 1`), the rendering
    // `tests/features/type_ide.rs` pins; `type:` is not a second block.
    assert_eq!(
        receive_result(&client, id),
        serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": "```ets\nconst value: 1\n```\n\ndeclared at line 1, character 6",
            },
            "range": {
                "start": { "line": 1, "character": 6 },
                "end": { "line": 1, "character": 11 },
            },
        }),
        "the source hover rendering is the owner's, unchanged"
    );
    id += 1;

    let params = serde_json::json!({
        "textDocument": { "uri": page_uri },
        "position": serde_json::to_value(position_after(PAGE_WITH_SYMBOL, "vale", 0))
            .expect("position"),
        "context": { "triggerKind": 1 },
    });
    client
        .sender
        .send(request(id, "textDocument/completion", params))
        .expect("scope completion");
    assert_eq!(
        receive_result(&client, id),
        serde_json::json!({
            "isIncomplete": false,
            "items": [{
                "detail": "const",
                "filterText": "value",
                "kind": 21,
                "label": "value: 1",
                "textEdit": {
                    "newText": "value",
                    "range": {
                        "end": { "line": 4, "character": 4 },
                        "start": { "line": 4, "character": 0 },
                    },
                },
            }],
        }),
        "the scope candidate and the real completeness verdict"
    );
    id += 1;

    // -- Resource reference: definition, hover and resource completion ------
    let params = serde_json::json!({
        "textDocument": { "uri": page_uri },
        "position": serde_json::to_value(position_of(PAGE_WITH_SYMBOL, "app.string.app_name", 0)).expect("position"),
    });
    client
        .sender
        .send(request(id, "textDocument/definition", params))
        .expect("resource definition");
    assert_eq!(
        receive_result(&client, id),
        serde_json::json!([{
            "uri": element_uri,
            "range": {
                "start": { "line": 2, "character": 15 },
                "end": { "line": 2, "character": 23 },
            },
        }]),
        "the resource half names the declaration file"
    );
    id += 1;

    let params = serde_json::json!({
        "textDocument": { "uri": page_uri },
        "position": serde_json::to_value(position_of(PAGE_WITH_SYMBOL, "app.string.app_name", 0)).expect("position"),
    });
    client
        .sender
        .send(request(id, "textDocument/hover", params))
        .expect("resource hover");
    assert_eq!(
        receive_result(&client, id),
        serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": format!(
                    "### app.string.app_name\n\n- kind: `string`\n- value kind: `string`\n- base value: `App`\n- declared in: `{}`\n- variant: base\n",
                    element_path
                ),
            },
            "range": {
                "start": { "line": 0, "character": 17 },
                "end": { "line": 0, "character": 38 },
            },
        }),
        "the resource hover is the one renderer's markdown"
    );
    id += 1;

    let resource_position = arkts_lsp_test_support::coords::position_at(
        PAGE_WITH_SYMBOL,
        arkts_lsp_test_support::coords::offset_of_any(PAGE_WITH_SYMBOL, "app.", 1) + 4,
    );
    let params = serde_json::json!({
        "textDocument": { "uri": page_uri },
        "position": serde_json::to_value(resource_position).expect("position"),
        "context": { "triggerKind": 1 },
    });
    client
        .sender
        .send(request(id, "textDocument/completion", params))
        .expect("resource completion");
    let resources = receive_result(&client, id);
    id += 1;
    let labels: Vec<&str> = resources["items"]
        .as_array()
        .expect("resource items")
        .iter()
        .filter_map(|item| item["label"].as_str())
        .collect();
    assert_eq!(
        labels,
        vec![
            "string", "color", "float", "integer", "boolean", "intarray", "strarray", "plural",
            "pattern", "theme", "media", "profile",
        ],
        "the resource candidates keep the owner's order: {resources}"
    );
    assert_eq!(
        resources["isIncomplete"],
        serde_json::json!(false),
        "a complete resource surface does not make the merged list incomplete: {resources}"
    );

    // -- Configuration document: definition, hover and completion -----------
    let module = fixture.root.join("entry/src/main/module.json5");
    let module_uri = arkts_lsp_test_support::protocol::path_uri(&module.to_string_lossy());
    open_as(&client, &module_uri, "json5", CONFIG);
    let params = serde_json::json!({
        "textDocument": { "uri": module_uri },
        "position": serde_json::to_value(position_of(CONFIG, "app_name", 0)).expect("position"),
    });
    client
        .sender
        .send(request(id, "textDocument/definition", params))
        .expect("config definition");
    assert_eq!(
        receive_result(&client, id),
        serde_json::json!([{
            "uri": element_uri,
            "range": {
                "start": { "line": 2, "character": 15 },
                "end": { "line": 2, "character": 23 },
            },
        }]),
        "a `.json5` `$string:name` value resolves to the same resource declaration"
    );
    id += 1;

    let params = serde_json::json!({
        "textDocument": { "uri": module_uri },
        "position": serde_json::to_value(position_of(CONFIG, "app_name", 0)).expect("position"),
    });
    client
        .sender
        .send(request(id, "textDocument/hover", params))
        .expect("config hover");
    assert_eq!(
        receive_result(&client, id),
        serde_json::json!({
            "contents": {
                "kind": "markdown",
                "value": format!(
                    "### app.string.app_name\n\n- kind: `string`\n- value kind: `string`\n- base value: `App`\n- declared in: `{}`\n- variant: base\n",
                    element_path
                ),
            },
            "range": {
                "start": { "line": 1, "character": 11 },
                "end": { "line": 1, "character": 27 },
            },
        }),
        "the configuration pipeline answers the same shared rendering"
    );
    id += 1;

    let params = serde_json::json!({
        "textDocument": { "uri": module_uri },
        "position": serde_json::to_value(position_of(CONFIG, "app_name", 0)).expect("position"),
        "context": { "triggerKind": 1 },
    });
    client
        .sender
        .send(request(id, "textDocument/completion", params))
        .expect("config completion");
    assert_eq!(
        receive_result(&client, id),
        serde_json::json!({
            "isIncomplete": false,
            "items": [{
                "detail": "1 declaration",
                "insertTextFormat": 1,
                "kind": 12,
                "label": "app_name",
                "sortText": "app_name",
                "textEdit": {
                    "newText": "app_name",
                    "range": {
                        "start": { "line": 1, "character": 19 },
                        "end": { "line": 1, "character": 27 },
                    },
                },
            }],
        }),
        "the configuration pipeline's own list and completeness verdict"
    );

    // -- Cleanup ------------------------------------------------------------
    shutdown_session(&client);
    handle.join().expect("server thread").expect("clean exit");
}
