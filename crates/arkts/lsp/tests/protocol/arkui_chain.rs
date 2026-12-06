//! The ArkUI editor closure **through the real protocol** (closure plan P0-E,
//! in-memory layer).
//!
//! The hermetic feature test (`arkui_sdk_chain.rs`) drives the features
//! directly. This file drives the production dispatcher through an in-memory
//! `lsp_server` connection over the **same** shared fixture
//! ([`arkts_lsp_test_support::arkui`]): `initialize` → `didOpen` the page →
//! `textDocument/definition`/`hover` on every chain segment and on both
//! same-named `Center` members. It pins the protocol projection — the JSON
//! `Location`s and the markdown hover body — so a feature that answers
//! correctly in-process but not through the wire is caught here.
//!
//! The SDK declaration is never `didOpen`-ed: the answer comes from the
//! initialize-time preload, not from an editor that happened to open the file.

use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::arkui::{
    ARKUI_PAGE, COMMON_DTS, COMMON_DTS_REL, ENUMS_DTS, ENUMS_DTS_REL, TEXT_DTS, TEXT_DTS_REL, arkui,
};
use arkts_lsp_test_support::coords::{offset_of_any, position_at, position_of};
use arkts_lsp_test_support::protocol::{
    INITIALIZE_ID, await_preload, await_sdk_warmup, definition_request, hover_request,
    initialize_request, initialized, receive_response, receive_result, send_did_open,
    shutdown_session, spawn_server_with_io,
};
use arkts_lsp_test_support::sdk_fixture::Materialized;
use lsp_server::Connection;

// ------------------------------------------------------------------ harness

struct Harness {
    connection: Connection,
    handle: JoinHandle<anyhow::Result<()>>,
    io: std::sync::Arc<MemLoaderIo>,
    fixture: Materialized,
}

impl Harness {
    fn start() -> Harness {
        let fixture = arkui()
            .materialize()
            .expect("the ArkUI fixture materializes");
        let io = fixture.mem_io();
        let config = ServerConfig::new(
            fixture.project_root.clone(),
            fixture.sdk_root.clone(),
            fixture.cache_root.clone(),
        );
        let (connection, handle) = spawn_server_with_io(config, io.clone());
        let harness = Harness {
            connection,
            handle,
            io,
            fixture,
        };
        harness
            .connection
            .sender
            .send(initialize_request(&harness.fixture.project_root))
            .expect("send initialize");
        let response = receive_response(&harness.connection, INITIALIZE_ID);
        assert!(
            response.response_result.is_ok(),
            "initialize answers capabilities: {:?}",
            response.response_result
        );
        harness
            .connection
            .sender
            .send(initialized())
            .expect("send initialized");
        // The preload is stepped in production: `initialize` returns
        // while the build is still in flight, so a test that asserts a query
        // performs no provider read must wait for that build first — otherwise
        // the reads it counts are the build's own.
        let passed = await_preload(&harness.connection);
        // SDK preparation now runs autonomously after the project preload.
        // Count query IO only after both startup phases finish.
        await_sdk_warmup(&harness.connection, &passed);
        let page = harness.fixture.page_path();
        send_did_open(&harness.connection, &page, ARKUI_PAGE);
        harness
    }

    fn page_uri(&self) -> String {
        path_to_uri(&self.fixture.page_path())
    }

    fn sdk_uri(&self, rel: &str) -> String {
        path_to_uri(&self.fixture.sdk_path(rel))
    }

    fn definition(&self, id: i32, position: lsp_types::Position) -> serde_json::Value {
        self.connection
            .sender
            .send(definition_request(id, &self.page_uri(), position))
            .expect("send definition");
        receive_result(&self.connection, id)
    }

    fn hover(&self, id: i32, position: lsp_types::Position) -> serde_json::Value {
        self.connection
            .sender
            .send(hover_request(id, &self.page_uri(), position))
            .expect("send hover");
        receive_result(&self.connection, id)
    }

    fn shutdown(self) -> anyhow::Result<()> {
        shutdown_session(&self.connection);
        self.handle
            .join()
            .expect("the server thread does not panic")
    }
}

#[test]
fn startup_warms_sdk_without_a_completion_and_first_completion_reuses_it() {
    let harness = Harness::start();
    let stats = |id| {
        harness
            .connection
            .sender
            .send(arkts_lsp_test_support::protocol::request(
                id,
                "arkts/runtimeStats",
                serde_json::json!({"level":"detailed"}),
            ))
            .expect("send stats");
        receive_result(&harness.connection, id)
    };
    let before = stats(801);
    assert_eq!(before["analysis"]["export_catalog_builds"]["value"], 1);
    let reads = harness.io.log().len();
    let mut position = position_of(ARKUI_PAGE, "Text", 0);
    position.character += 3;
    harness
        .connection
        .sender
        .send(arkts_lsp_test_support::protocol::request(
            802,
            "textDocument/completion",
            serde_json::json!({
                "textDocument":{"uri":harness.page_uri()},
                "position":position,"context":{"triggerKind":1}
            }),
        ))
        .expect("send first completion");
    let completion = receive_result(&harness.connection, 802);
    let items = completion["items"].as_array().expect("completion list");
    assert!(items.iter().any(|item| item["label"] == "Text"));
    assert_eq!(
        stats(803)["analysis"]["export_catalog_builds"]["value"],
        1,
        "the foreground uses the catalog built during startup"
    );
    assert_eq!(harness.io.log().len(), reads, "no second SDK preparation");
    // The reload must be a real change for the revision/warmup assertions: an
    // unchanged rediscovery now moves nothing. A manifest edit
    // moves the project model identity, so the reload commits and re-warms.
    let manifest = harness.fixture.path("entry/src/main/module.json5");
    let text = std::fs::read_to_string(&manifest).expect("the module manifest");
    std::fs::write(&manifest, format!("{text}\n")).expect("rewrite the module manifest");
    harness
        .connection
        .sender
        .send(arkts_lsp_test_support::protocol::request(
            804,
            "arkts/reloadProject",
            serde_json::Value::Null,
        ))
        .expect("reload SDK/project identity");
    let _ = receive_result(&harness.connection, 804);
    await_sdk_warmup(&harness.connection, &[]);
    assert!(
        stats(805)["revision"].as_u64().expect("new revision")
            > before["revision"].as_u64().expect("old revision")
    );
    harness.shutdown().expect("clean shutdown");
}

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

/// The first location of a definition answer, as a URI + range. The server may
/// serialize one location as a scalar or as a one-element array, so both shapes
/// are accepted.
fn first_location(value: &serde_json::Value) -> (String, lsp_types::Range) {
    let first = match value {
        serde_json::Value::Array(array) => array
            .first()
            .unwrap_or_else(|| panic!("definition answers a location")),
        serde_json::Value::Object(_) => value,
        other => panic!("definition answers a location, got {other:?}"),
    };
    let uri = first["uri"].as_str().expect("a URI string").to_string();
    let range: lsp_types::Range =
        serde_json::from_value(first["range"].clone()).expect("a range object");
    (uri, range)
}

fn markdown(value: &serde_json::Value) -> String {
    let contents = &value["contents"];
    assert_eq!(contents["kind"], "markdown", "hover is markdown: {value:?}");
    contents["value"]
        .as_str()
        .unwrap_or_else(|| panic!("hover carries a markdown string, got {value:?}"))
        .to_string()
}

// -------------------------------------------------------------------- tests

/// **Contract (P0-E).** Every chain attribute and both same-named enum members
/// answer their declared member through the wire, and hover carries the
/// declaration shape — with no provider read after the preload.
#[test]
fn the_protocol_closes_the_arkui_chain() {
    let harness = Harness::start();
    let reads_before = harness.io.log().len();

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
        let answer = harness.definition(100 + index as i32, position_of(ARKUI_PAGE, needle, 0));
        let (uri, range) = first_location(&answer);
        assert_eq!(uri, harness.sdk_uri(rel), "`{needle}` targets {rel}");
        assert_eq!(
            range,
            declaration_range(source, declaration, needle),
            "`{needle}` targets its declared name token"
        );
    }

    // The two `Center` members are distinct declarations.
    let vertical = member_range_after(ENUMS_DTS, "declare enum VerticalAlign", "Center,", "Center");
    let horizontal = member_range_after(
        ENUMS_DTS,
        "declare enum HorizontalAlign",
        "Center,",
        "Center",
    );
    let (uri, range) =
        first_location(&harness.definition(200, position_of(ARKUI_PAGE, "Center", 0)));
    assert_eq!(uri, harness.sdk_uri(ENUMS_DTS_REL));
    assert_eq!(range, vertical, "`VerticalAlign.Center` is its own member");
    let (uri, range) =
        first_location(&harness.definition(201, position_of(ARKUI_PAGE, "Center", 1)));
    assert_eq!(uri, harness.sdk_uri(ENUMS_DTS_REL));
    assert_eq!(
        range, horizontal,
        "`HorizontalAlign.Center` is its own member"
    );

    // Hover: the component's declared call shape, a member's owner-qualified
    // signature, and the enum member's owner.
    let text_hover = markdown(&harness.hover(300, position_of(ARKUI_PAGE, "Text", 0)));
    for required in [
        "TextInterface",
        "(content?: string | Resource, value?: TextOptions): TextAttribute",
        "text.d.ts",
    ] {
        assert!(
            text_hover.contains(required),
            "the `Text` hover must contain {required:?}, got {text_hover:?}"
        );
    }
    let member_hover = markdown(&harness.hover(301, position_of(ARKUI_PAGE, "fontSize", 0)));
    for required in ["TextAttribute", "fontSize", "text.d.ts"] {
        assert!(
            member_hover.contains(required),
            "the `fontSize` hover must contain {required:?}, got {member_hover:?}"
        );
    }
    let enum_hover = markdown(&harness.hover(302, position_of(ARKUI_PAGE, "Center", 0)));
    assert!(
        enum_hover.contains("VerticalAlign.Center"),
        "the enum member hover is owner-qualified, got {enum_hover:?}"
    );

    assert_eq!(
        harness.io.log().len(),
        reads_before,
        "the chain queries read no provider after the preload: {:?}",
        harness
            .io
            .log()
            .into_iter()
            .skip(reads_before)
            .collect::<Vec<_>>()
    );
    harness.shutdown().expect("the session shuts down cleanly");
}
