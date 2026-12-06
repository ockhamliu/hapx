//!  at the protocol boundary: an app-resource identity answers
//! `textDocument/references`, `textDocument/prepareRename` and
//! `textDocument/rename` through the real server session.
//!
//! One in-memory connection drives `initialize` → `initialized` → `didOpen`
//! and then the three requests against a hermetic HarmonyOS project: an
//! element file with a `base` and a `dark` variant, an ETS page that uses the
//! identity through `$r`, and a `module.json5` whose `description` uses it
//! through `$string:`. The project is materialized on disk only so the
//! production project discovery can read its manifests; every source and
//! resource read is served by the recording provider.
//!
//! Pinned here:
//!
//! * **discovery** — `references` answers both variants and both uses, one of
//!   which lives in a document the client never opened;
//! * **agreement** — `prepareRename` advertises exactly the name token the
//!   rename rewrites, and `rename` returns one edit per occurrence;
//! * **zero query IO** — none of the three requests reads the provider;
//! * **failure** — a dynamic `$r` call whose prefix could spell the identity
//!   turns `rename` into `RequestFailed` instead of a partial edit;
//! * **cleanup** — `shutdown` + `exit` returns `Ok` from the server thread.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::ServerConfig;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::protocol::{
    INITIALIZE_ID, await_preload, definition_request, initialize_request, initialized,
    prepare_rename_request, receive_response, references_request, rename_request, send_did_open,
    shutdown_session, spawn_server_with_io,
};
use lsp_server::Connection;

const PAGE: &str = "const title = $r('app.string.title');\nexport const page = title;\n";
const DYNAMIC_PAGE: &str = "export const dynamic = $r(`app.string.${name}`);\n";
const ELEMENT: &str =
    "{\n  \"string\": [\n    { \"name\": \"title\", \"value\": \"Entry\" }\n  ]\n}\n";
const DARK_ELEMENT: &str =
    "{\n  \"string\": [\n    { \"name\": \"title\", \"value\": \"Dark\" }\n  ]\n}\n";
const MANIFEST: &str = r#"{
  "name": "entry",
  "srcEntry": "./ets/pages/Index.ets",
  "description": "$string:title"
}
"#;

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    page: PathBuf,
    element: PathBuf,
    dark: PathBuf,
    io: Arc<MemLoaderIo>,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let entry = root.join("entry");
    let ets = entry.join("src/main/ets");
    std::fs::create_dir_all(ets.join("pages")).expect("source root");
    let resources = entry.join("src/main/resources");
    std::fs::create_dir_all(resources.join("base/element")).expect("base resources");
    std::fs::create_dir_all(resources.join("dark/element")).expect("dark resources");
    let page = ets.join("pages/Index.ets");
    let manifest = entry.join("src/main/module.json5");
    let element = resources.join("base/element/string.json");
    let dark = resources.join("dark/element/string.json");
    std::fs::write(
        root.join("build-profile.json5"),
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n",
    )
    .expect("build profile");
    std::fs::write(&manifest, MANIFEST).expect("manifest");
    std::fs::write(&page, PAGE).expect("page");
    std::fs::write(&element, ELEMENT).expect("element");
    std::fs::write(&dark, DARK_ELEMENT).expect("dark element");

    let io = Arc::new(MemLoaderIo::new());
    io.add_file(&page, PAGE)
        .add_file(&manifest, MANIFEST)
        .add_file(&element, ELEMENT)
        .add_file(&dark, DARK_ELEMENT);
    Fixture {
        _temp: temp,
        root,
        page,
        element,
        dark,
        io,
    }
}

fn position(text: &str, byte: usize) -> lsp_types::Position {
    let line_start = text[..byte].rfind('\n').map(|index| index + 1).unwrap_or(0);
    let line = text[..byte].matches('\n').count() as u32;
    lsp_types::Position {
        line,
        character: text[line_start..byte].encode_utf16().count() as u32,
    }
}

/// The caret after the first `app.string.title` reference.
fn caret() -> lsp_types::Position {
    position(
        PAGE,
        PAGE.find("app.string.title").expect("the use") + "app.string.title".len(),
    )
}

struct Session {
    connection: Connection,
    handle: std::thread::JoinHandle<anyhow::Result<()>>,
}

fn start(fixture: &Fixture) -> Session {
    let config = ServerConfig::new(
        fixture.root.clone(),
        fixture.root.join("sdk"),
        fixture.root.join("cache"),
    );
    let (connection, handle) = spawn_server_with_io(config, fixture.io.clone());
    connection
        .sender
        .send(initialize_request(&fixture.root))
        .expect("send initialize");
    let response = receive_response(&connection, INITIALIZE_ID);
    let result = response
        .response_result
        .as_ref()
        .expect("initialize answers capabilities");
    assert!(
        result["capabilities"]["definitionProvider"]
            .as_bool()
            .is_some_and(|advertised| advertised),
        "the routed Definition capability is advertised: {result}"
    );
    connection.sender.send(initialized()).expect("initialized");
    await_preload(&connection);
    Session { connection, handle }
}

fn finish(session: Session) {
    shutdown_session(&session.connection);
    session
        .handle
        .join()
        .expect("server thread")
        .expect("clean exit");
}

// ------------------------------------------------------------------- success

#[test]
fn a_static_resource_argument_answers_every_visible_variant() {
    let fixture = fixture();
    let locale_dir = fixture.root.join("entry/src/main/resources/en_US/element");
    std::fs::create_dir_all(&locale_dir).expect("locale resources");
    let locale = locale_dir.join("string.json");
    std::fs::write(&locale, ELEMENT).expect("locale element");
    fixture.io.add_file(&locale, ELEMENT);
    let session = start(&fixture);
    send_did_open(&session.connection, &fixture.page, PAGE);
    let page_uri = path_to_uri(&fixture.page);

    session
        .connection
        .sender
        .send(definition_request(
            2,
            &page_uri,
            position(
                PAGE,
                PAGE.find("app.string.title")
                    .expect("the resource argument"),
            ),
        ))
        .expect("resource definition");
    let response = receive_response(&session.connection, 2)
        .response_result
        .expect("resource definition answer");
    let response: lsp_types::GotoDefinitionResponse =
        serde_json::from_value(response).expect("a Definition response");
    let lsp_types::GotoDefinitionResponse::Array(locations) = response else {
        panic!("all visible variants produce the array shape: {response:?}");
    };
    assert_eq!(locations.len(), 3, "{locations:?}");
    assert_eq!(locations[0].uri.as_str(), path_to_uri(&fixture.element));
    assert_eq!(
        locations[0].range,
        lsp_types::Range::new(
            position(ELEMENT, ELEMENT.find("title").expect("title")),
            position(
                ELEMENT,
                ELEMENT.find("title").expect("title") + "title".len()
            ),
        )
    );
    assert_eq!(locations[1].uri.as_str(), path_to_uri(&fixture.dark));
    assert_eq!(locations[1].range, locations[0].range);
    assert_eq!(locations[2].uri.as_str(), path_to_uri(&locale));
    assert_eq!(locations[2].range, locations[0].range);
    finish(session);
}

#[test]
fn dynamic_and_missing_resource_arguments_have_no_definition() {
    const MIXED_PAGE: &str =
        "const dynamic = $r(`app.string.${name}`);\nconst missing = $r('app.string.missing');\n";

    let fixture = fixture();
    let mixed = fixture.root.join("entry/src/main/ets/pages/Mixed.ets");
    std::fs::write(&mixed, MIXED_PAGE).expect("mixed page");
    fixture.io.add_file(&mixed, MIXED_PAGE);
    let session = start(&fixture);
    send_did_open(&session.connection, &mixed, MIXED_PAGE);
    let mixed_uri = path_to_uri(&mixed);

    for (id, needle) in (3..).zip(["app.string.${name}", "app.string.missing"]) {
        session
            .connection
            .sender
            .send(definition_request(
                id,
                &mixed_uri,
                position(
                    MIXED_PAGE,
                    MIXED_PAGE.find(needle).expect("dynamic or missing"),
                ),
            ))
            .expect("unresolved resource definition");
        let response = receive_response(&session.connection, id)
            .response_result
            .expect("definition answer");
        assert_eq!(
            response,
            serde_json::Value::Null,
            "{needle} has no static resource target"
        );
    }
    finish(session);
}

#[test]
fn references_and_rename_answer_a_resource_identity_end_to_end() {
    let fixture = fixture();
    let session = start(&fixture);
    send_did_open(&session.connection, &fixture.page, PAGE);
    let page_uri = path_to_uri(&fixture.page);

    let before = fixture.io.read_count();
    session
        .connection
        .sender
        .send(references_request(2, &page_uri, caret(), true))
        .expect("references");
    let references = receive_response(&session.connection, 2)
        .response_result
        .expect("references answer");
    let locations: Vec<lsp_types::Location> =
        serde_json::from_value(references).expect("locations");
    let mut uris: Vec<String> = locations
        .iter()
        .map(|location| location.uri.as_str().to_string())
        .collect();
    uris.sort();
    let mut expected = vec![
        path_to_uri(&fixture.element),
        path_to_uri(&fixture.dark),
        page_uri.clone(),
        path_to_uri(&Path::new(&fixture.root).join("entry/src/main/module.json5")),
    ];
    expected.sort();
    assert_eq!(uris, expected, "the two variants and the two uses");

    session
        .connection
        .sender
        .send(prepare_rename_request(3, &fixture.page, caret()))
        .expect("prepareRename");
    let prepared = receive_response(&session.connection, 3)
        .response_result
        .expect("prepareRename answer");
    let prepared: lsp_types::PrepareRenameResponse =
        serde_json::from_value(prepared).expect("a prepareRename response");
    let lsp_types::PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } = prepared
    else {
        panic!("expected a range and a placeholder");
    };
    assert_eq!(placeholder, "title");
    assert_eq!(
        range,
        lsp_types::Range::new(
            position(PAGE, PAGE.find("title')").expect("the name")),
            position(
                PAGE,
                PAGE.find("title')").expect("the name") + "title".len()
            )
        )
    );

    session
        .connection
        .sender
        .send(rename_request(4, &fixture.page, caret(), "renamed"))
        .expect("rename");
    let renamed = receive_response(&session.connection, 4)
        .response_result
        .expect("rename answer");
    let edit: lsp_types::WorkspaceEdit = serde_json::from_value(renamed).expect("a workspace edit");
    let touched = arkts_lsp_test_support::answers::touched_uris(&edit);
    assert_eq!(touched.len(), 4, "one file per occurrence: {touched:?}");
    for uri in &touched {
        let edits = arkts_lsp_test_support::answers::edits_for(&edit, uri);
        assert_eq!(edits.len(), 1, "one name segment per file: {uri}");
        assert_eq!(edits[0].new_text, "renamed");
    }

    assert_eq!(
        fixture.io.read_count(),
        before,
        "the three requests perform no provider read"
    );
    finish(session);
}

// ------------------------------------------------------------------- failure

#[test]
fn a_dynamic_reference_that_could_spell_the_identity_refuses_the_rename() {
    let fixture = fixture();
    let dynamic = fixture.root.join("entry/src/main/ets/pages/Dynamic.ets");
    std::fs::write(&dynamic, DYNAMIC_PAGE).expect("dynamic page");
    fixture.io.add_file(&dynamic, DYNAMIC_PAGE);
    let session = start(&fixture);
    send_did_open(&session.connection, &fixture.page, PAGE);
    send_did_open(&session.connection, &dynamic, DYNAMIC_PAGE);

    session
        .connection
        .sender
        .send(rename_request(5, &fixture.page, caret(), "renamed"))
        .expect("rename");
    let response = receive_response(&session.connection, 5);
    let error = response
        .response_result
        .expect_err("the dynamic call makes the edit set unprovable");
    assert_eq!(error.code, lsp_server::ErrorCode::RequestFailed as i32);
    assert!(
        error.message.contains("dynamic $r call"),
        "the refusal names the dynamic call: {}",
        error.message
    );
    finish(session);
}
