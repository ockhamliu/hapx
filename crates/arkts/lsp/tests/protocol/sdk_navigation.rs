//! The SDK-navigation closure **through the real protocol** (plan stage S3).
//!
//! A project that writes `import { X } from '@kit.ExampleKit'` must navigate
//! into the SDK declaration file, never back to the import site, and the SDK
//! declaration is never `didOpen`-ed — the editor does not hold it. This file
//! drives the production dispatcher through an in-memory `lsp_server`
//! connection (`spawn_server_with_io`) and asserts on exact protocol answers:
//!
//! * success — `initialize` → `initialized` → `didOpen` the project page →
//!   `textDocument/definition` on a kit import binding answers the SDK
//!   declaration, while its use site answers the local binding created by the
//!   barrel. A direct `@ohos.ability` import (no kit) answers the declaration
//!   at both positions, as does the other supported barrel shape.
//! * references — from the open page the answer is the whole kit chain (the
//!   SDK declaration token plus the barrel's two tokens and the page's two);
//!   the declaration itself only when the client asked for it, and the same set
//!   comes back from the declaration once the editor has followed the
//!   definition and opened it, as a real editor does;
//! * hover — the project use site round-trips and answers markdown;
//! * ambient — a page that imports nothing still navigates: `Text` and
//!   `Column` callees at the head of an ArkUI trailing block, and the
//!   `fontSize` attribute of that chain, answer locations inside the SDK's
//!   `component/*.d.ts` (plan S5's protocol layer);
//! * measurement — every query after the initialize-time preload performs
//!   **zero** provider reads, observed with the recording provider rather than
//!   argued from the source;
//! * refresh — a `didChange` that drops the import makes the old position answer
//!   `null`, and changing the text back restores the navigation;
//! * failure — a page importing a kit that does not exist never answers a
//!   fabricated SDK location and the session keeps serving;
//! * cleanup — `shutdown` + `exit` returns `Ok` from the server thread.
//!
//! Every fixture is the shared [`SdkFixture`]; it is materialized only so the
//! production project discovery can read the manifests from disk, while the
//! recording provider serves every source and SDK read at the same paths.

use std::sync::Arc;
use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::arkui::{COMMON_DTS_REL, arkui};
use arkts_lsp_test_support::coords::{
    location_in, offset_of_any, position_at, position_at_end, position_of, position_of_any,
};
use arkts_lsp_test_support::protocol::{
    INITIALIZE_ID, await_preload, await_sdk_warmup, definition_request, did_change, did_close,
    expect_ok_response, hover_request, initialize_request, initialized, receive_response,
    receive_result, references_request, send_did_open, shutdown_session, spawn_server_with_io,
    uri_of,
};
use arkts_lsp_test_support::sdk_fixture::{
    ABILITY_DECLARATION, ABILITY_DECLARATION_NAME, ABILITY_DECLARATION_REL, DIRECT_PAGE,
    EXAMPLE_KIT, EXAMPLE_KIT_NAME, EXAMPLE_KIT_REL, KIT_PAGE, MISSING_KIT_PAGE, Materialized,
    PAGE_REL, REEXPORT_KIT, SdkFixture,
};
use lsp_server::{Connection, Message};
use lsp_types::{HoverContents, MarkupKind, Position};

const RESOURCE_PAGE: &str = "const title = $r('app.string.title');\n";
const SHADOWED_RESOURCE_PAGE: &str = "\
function $r(value: string): string { return value; }
const title = $r('app.string.title');
";
const SDK_RESOURCE_DECLARATION: &str = "declare function $r(value: string): number;\n";
const RESOURCE_FILE_REL: &str = "entry/src/main/resources/base/element/string.json";
const RESOURCE_FILE: &str =
    "{\n  \"string\": [\n    { \"name\": \"title\", \"value\": \"Title\" }\n  ]\n}\n";

// ------------------------------------------------------------------ harness

/// One in-memory server session over a materialized fixture and its recording
/// provider, plus the list of URIs the client opened.
struct Harness {
    connection: Connection,
    handle: JoinHandle<anyhow::Result<()>>,
    io: Arc<MemLoaderIo>,
    fixture: Materialized,
    opened: Vec<String>,
}

impl Harness {
    /// Materialize `fixture`, publish the same table into a recording provider,
    /// and start the production server on an in-memory connection.
    fn start(fixture: SdkFixture) -> Harness {
        let fixture = fixture.materialize().expect("the fixture materializes");
        let io = fixture.mem_io();
        let config = ServerConfig::new(
            fixture.project_root.clone(),
            fixture.sdk_root.clone(),
            fixture.cache_root.clone(),
        );
        let (connection, handle) = spawn_server_with_io(config, io.clone());
        Harness {
            connection,
            handle,
            io,
            fixture,
            opened: Vec::new(),
        }
    }

    /// `initialize` → capabilities, then `initialized`. Wait for the project
    /// and autonomous SDK/catalog startup phases before measuring query IO.
    fn handshake(&self) {
        self.connection
            .sender
            .send(initialize_request(&self.fixture.project_root))
            .expect("send initialize");
        let response = receive_response(&self.connection, INITIALIZE_ID);
        assert!(
            response.response_result.is_ok(),
            "initialize answers capabilities: {:?}",
            response.response_result
        );
        self.connection
            .sender
            .send(initialized())
            .expect("send initialized");
        // The preload is stepped in production: `initialize` returns
        // while the build is still in flight, so a test that asserts a query
        // performs no provider read must wait for that build first — otherwise
        // the reads it counts are the build's own.
        let passed = await_preload(&self.connection);
        await_sdk_warmup(&self.connection, &passed);
    }

    /// Open the project page — **the only document this harness ever opens**.
    fn open_page(&mut self, text: &str) {
        let page = self.fixture.page_path();
        send_did_open(&self.connection, &page, text);
        self.opened.push(path_to_uri(&page));
    }

    /// Open the SDK declaration, the way a real editor does **after** it has
    /// followed a definition into it. Only the references test does this: the
    /// definition test above pins that the navigation needs no such open.
    fn open_declaration(&mut self) {
        let declaration = self.fixture.sdk_path(ABILITY_DECLARATION_REL);
        send_did_open(&self.connection, &declaration, ABILITY_DECLARATION);
        self.opened.push(path_to_uri(&declaration));
    }

    /// Close an open document, the way an editor does when the user closes the
    /// tab an SDK declaration was opened in.
    fn close_declaration(&mut self) {
        let declaration = self.fixture.sdk_path(ABILITY_DECLARATION_REL);
        let uri = path_to_uri(&declaration);
        self.connection
            .sender
            .send(did_close(&uri))
            .expect("send didClose");
        self.opened.retain(|opened| opened != &uri);
    }

    /// Open any SDK file by its SDK-relative path, the way Zed does after the
    /// user follows a definition into it: a `didOpen` carrying the buffer text
    /// and the `arkts` language identifier.
    fn open_sdk_file(&mut self, relative: &str, text: &str) {
        let path = self.fixture.sdk_path(relative);
        send_did_open(&self.connection, &path, text);
        self.opened.push(path_to_uri(&path));
    }

    /// Replace the whole page text at `version`.
    fn replace_page(&self, version: i32, text: &str) {
        let uri = path_to_uri(&self.fixture.page_path());
        let change = lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.to_string(),
        };
        self.connection
            .sender
            .send(did_change(&uri, version, vec![change]))
            .expect("send didChange");
    }

    /// Send one request and read its result.
    fn answer(&self, request: Message, id: i32) -> serde_json::Value {
        self.connection.sender.send(request).expect("send request");
        receive_result(&self.connection, id)
    }

    /// The URI of the canonical SDK declaration file.
    fn declaration_uri(&self) -> lsp_types::Uri {
        uri_of(&self.fixture.sdk_path(ABILITY_DECLARATION_REL))
    }

    /// The URI of the kit barrel that forwards the declaration.
    fn kit_uri(&self) -> lsp_types::Uri {
        uri_of(&self.fixture.sdk_path(EXAMPLE_KIT_REL))
    }

    /// The page URI as a `lsp_types::Uri`.
    fn page_uri(&self) -> lsp_types::Uri {
        uri_of(&self.fixture.page_path())
    }

    /// `shutdown` + `exit`, then join the server thread.
    fn shutdown(self) -> anyhow::Result<()> {
        shutdown_session(&self.connection);
        self.handle
            .join()
            .expect("the server thread does not panic")
    }

    /// The provider calls made since `watermark`, rendered for a failure message.
    fn reads_since(&self, watermark: usize) -> Vec<String> {
        self.io
            .log()
            .into_iter()
            .skip(watermark)
            .map(|op| format!("{}:{:?}", op.path().display(), op.ok()))
            .collect()
    }
}

/// The single location a definition answer carries; panics on `null` or a
/// multi-location answer (this file's queries all name one declaration).
fn one_location(value: &serde_json::Value) -> lsp_types::Location {
    let response: lsp_types::GotoDefinitionResponse = serde_json::from_value(value.clone())
        .unwrap_or_else(|error| panic!("a definition result: {error}: {value}"));
    match response {
        lsp_types::GotoDefinitionResponse::Scalar(location) => location,
        lsp_types::GotoDefinitionResponse::Array(mut locations) => {
            assert_eq!(locations.len(), 1, "exactly one location: {locations:?}");
            locations.pop().expect("one location")
        }
        other => panic!("expected locations, got {other:?}"),
    }
}

/// The locations a references answer carries.
fn locations(value: &serde_json::Value) -> Vec<lsp_types::Location> {
    serde_json::from_value(value.clone()).expect("a references result")
}

/// A module target spans its first source item through the document end.
fn module_location_in(uri: &str, text: &str, first: &str) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("a valid URI"),
        range: lsp_types::Range {
            start: position_of(text, first, 0),
            end: position_at_end(text),
        },
    }
}

fn resource_fixture_without_sdk_global() -> SdkFixture {
    SdkFixture::new()
        .sdk_file(
            "openharmony/ets/api/fixture.d.ts",
            "export declare const fixture: number;\n",
        )
        .project_file(PAGE_REL, RESOURCE_PAGE)
        .project_file(RESOURCE_FILE_REL, RESOURCE_FILE)
}

fn resource_fixture_with_sdk_global() -> SdkFixture {
    SdkFixture::new()
        .sdk_file(COMMON_DTS_REL, SDK_RESOURCE_DECLARATION)
        .project_file(PAGE_REL, RESOURCE_PAGE)
        .project_file(RESOURCE_FILE_REL, RESOURCE_FILE)
}

// ------------------------------------------------------------------- success

/// The import binding token of `@kit.ExampleKit` and the use site of the name
/// it binds both navigate to the declaration inside the SDK file. No SDK file is
/// opened, and neither query performs a provider read past the preload.
#[test]
fn a_kit_import_navigates_into_the_sdk_declaration() {
    let mut harness = Harness::start(SdkFixture::kit_import());
    harness.handshake();
    harness.open_page(KIT_PAGE);
    assert_eq!(
        harness.opened,
        vec![path_to_uri(&harness.fixture.page_path())],
        "the project page is the only document the client opens"
    );

    let declaration_uri = harness.declaration_uri();
    let expected = location_in(declaration_uri.as_str(), ABILITY_DECLARATION, "ability", 0);

    let reads = harness.io.read_count();
    let binding = harness.answer(
        definition_request(
            2,
            &path_to_uri(&harness.fixture.page_path()),
            position_of(KIT_PAGE, "ability", 0),
        ),
        2,
    );
    let use_site = harness.answer(
        definition_request(
            3,
            &path_to_uri(&harness.fixture.page_path()),
            position_of(KIT_PAGE, "ability", 1),
        ),
        3,
    );

    assert_eq!(
        one_location(&binding),
        expected,
        "the kit import binding enters the SDK declaration"
    );
    assert_eq!(
        one_location(&use_site),
        location_in(
            &path_to_uri(&harness.fixture.page_path()),
            KIT_PAGE,
            "ability",
            0,
        ),
        "the use site names the local binding created by the barrel import"
    );
    assert_eq!(
        harness.io.read_count(),
        reads,
        "the definitions read nothing past the preload: {:?}",
        harness.reads_since(reads)
    );

    let result = harness.shutdown();
    assert!(result.is_ok(), "the session shuts down cleanly: {result:?}");
}

/// The pre-kit path is unchanged: a direct `@ohos.ability` import navigates into
/// the same declaration file.
#[test]
fn a_direct_sdk_import_still_navigates_into_the_declaration() {
    let mut harness = Harness::start(SdkFixture::direct_import());
    harness.handshake();
    harness.open_page(DIRECT_PAGE);

    let expected = location_in(
        harness.declaration_uri().as_str(),
        ABILITY_DECLARATION,
        "ability",
        0,
    );
    // `DIRECT_PAGE` spells `ability` three times as a plain substring: the
    // import binding, the module specifier `@ohos.ability`, and the use site.
    // The caret must land on the first and the third, never the specifier
    // (which names no identifier).
    let reads = harness.io.read_count();
    for (id, occurrence) in [(2, 0), (3, 2)] {
        let value = harness.answer(
            definition_request(
                id,
                &path_to_uri(&harness.fixture.page_path()),
                position_of_any(DIRECT_PAGE, "ability", occurrence),
            ),
            id,
        );
        assert_eq!(
            one_location(&value),
            expected,
            "the direct import resolves into the declaration"
        );
    }
    assert_eq!(
        harness.io.read_count(),
        reads,
        "the definitions read nothing past the preload: {:?}",
        harness.reads_since(reads)
    );

    assert!(harness.shutdown().is_ok());
}

/// The SDK's ambient `$r` is a real symbol. Its answer remains the callee
/// declaration even when the same call also has a project resource target.
#[test]
fn an_sdk_resource_callee_prefers_its_symbol_to_the_resource() {
    let mut harness = Harness::start(resource_fixture_with_sdk_global());
    harness.handshake();
    harness.open_page(RESOURCE_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());

    let callee = harness.answer(
        definition_request(2, &page_uri, position_of(RESOURCE_PAGE, "$r", 0)),
        2,
    );
    let sdk_path = harness.fixture.sdk_path(COMMON_DTS_REL);
    let sdk_uri = path_to_uri(&sdk_path);
    assert_eq!(
        one_location(&callee),
        location_in(&sdk_uri, SDK_RESOURCE_DECLARATION, "$r", 0),
        "the SDK symbol owns the callee while the resource remains a file target"
    );

    let resource = harness.answer(
        definition_request(3, &page_uri, position_of(RESOURCE_PAGE, "string", 0)),
        3,
    );
    let resource_path = harness.fixture.project_root().join(RESOURCE_FILE_REL);
    let resource_uri = path_to_uri(&resource_path);
    assert_eq!(
        one_location(&resource),
        location_in(&resource_uri, RESOURCE_FILE, "title", 0),
        "the resource argument in the same call still reaches all visible variants"
    );

    let result = harness.shutdown();
    assert!(result.is_ok(), "the session shuts down cleanly: {result:?}");
}

/// Without an SDK symbol the callee keeps the historical whole-call resource
/// fallback, so this precedence change does not remove an otherwise available
/// navigation target.
#[test]
fn a_resource_callee_without_a_symbol_keeps_the_resource_fallback() {
    let mut harness = Harness::start(resource_fixture_without_sdk_global());
    harness.handshake();
    harness.open_page(RESOURCE_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());

    let callee = harness.answer(
        definition_request(2, &page_uri, position_of(RESOURCE_PAGE, "$r", 0)),
        2,
    );
    let resource_path = harness.fixture.project_root().join(RESOURCE_FILE_REL);
    let resource_uri = path_to_uri(&resource_path);
    assert_eq!(
        one_location(&callee),
        location_in(&resource_uri, RESOURCE_FILE, "title", 0),
        "the fallback remains when no symbol answers the callee"
    );

    let result = harness.shutdown();
    assert!(result.is_ok(), "the session shuts down cleanly: {result:?}");
}

/// A locally bound `$r` remains a project symbol; the resource parser's
/// shadowing refusal prevents a second target from being merged.
#[test]
fn a_shadowed_resource_callee_answers_only_its_project_symbol() {
    let fixture = arkui()
        .project_file(PAGE_REL, SHADOWED_RESOURCE_PAGE)
        .project_file(RESOURCE_FILE_REL, RESOURCE_FILE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(SHADOWED_RESOURCE_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());

    let callee = harness.answer(
        definition_request(
            2,
            &page_uri,
            position_of_any(SHADOWED_RESOURCE_PAGE, "$r", 1),
        ),
        2,
    );
    assert_eq!(
        one_location(&callee),
        location_in(&page_uri, SHADOWED_RESOURCE_PAGE, "$r", 0),
        "the project binding shadows the SDK global and resource identity"
    );

    let result = harness.shutdown();
    assert!(result.is_ok(), "the session shuts down cleanly: {result:?}");
}

/// The **other** barrel shape the SDK uses — a direct named re-export,
/// `export { ability } from '@ohos.ability';` — follows the same split as the
/// import-then-export form: the import binding enters the declaration and its
/// use site names the local binding.
#[test]
fn a_reexport_kit_barrel_also_navigates_into_the_declaration() {
    let mut harness = Harness::start(
        SdkFixture::new()
            .declaration(ABILITY_DECLARATION_NAME, ABILITY_DECLARATION)
            .kit(EXAMPLE_KIT_NAME, REEXPORT_KIT)
            .project_file(PAGE_REL, KIT_PAGE),
    );
    harness.handshake();
    harness.open_page(KIT_PAGE);

    let expected = location_in(
        harness.declaration_uri().as_str(),
        ABILITY_DECLARATION,
        "ability",
        0,
    );
    let reads = harness.io.read_count();
    for (id, occurrence, expected) in [
        (2, 0, expected),
        (
            3,
            1,
            location_in(
                &path_to_uri(&harness.fixture.page_path()),
                KIT_PAGE,
                "ability",
                0,
            ),
        ),
    ] {
        let value = harness.answer(
            definition_request(
                id,
                &path_to_uri(&harness.fixture.page_path()),
                position_of(KIT_PAGE, "ability", occurrence),
            ),
            id,
        );
        assert_eq!(
            one_location(&value),
            expected,
            "the re-export barrel resolves into the declaration"
        );
    }
    assert_eq!(
        harness.io.read_count(),
        reads,
        "the definitions read nothing past the preload: {:?}",
        harness.reads_since(reads)
    );

    assert!(harness.shutdown().is_ok());
}

const MULTI_KIT_PAGE: &str = "\
import { LengthMetrics } from '@kit.ExampleKit';
export const length = new LengthMetrics();
";
const MULTI_KIT_MIDDLE: &str = "export { LengthMetrics } from '@ohos.graphics';\n";
const MULTI_KIT_LEAF: &str = "\
/* header */
import type { Drawing } from './@ohos.graphics.drawing';
declare class LengthMetrics {
  drawing?: Drawing;
}
";
const MULTI_KIT_DEPENDENCY: &str = "export declare class Drawing {}\n";

/// A kit import survives both barrel shapes at once: the kit forwards an
/// imported binding, the next barrel uses a direct named re-export, and the
/// leaf declares the symbol. The specifier caret answers the kit's full module
/// span while the binding caret answers the leaf declaration.
#[test]
fn a_multi_hop_kit_import_keeps_its_declaration_and_module_targets_distinct() {
    let fixture = SdkFixture::new()
        .declaration("@ohos.arkui.node", MULTI_KIT_MIDDLE)
        .declaration("@ohos.graphics", MULTI_KIT_LEAF)
        .declaration("@ohos.graphics.drawing", MULTI_KIT_DEPENDENCY)
        .kit(EXAMPLE_KIT_NAME, EXAMPLE_KIT)
        .project_file(PAGE_REL, MULTI_KIT_PAGE);
    let kit = "/* kit header */\n\nimport { LengthMetrics } from '@ohos.arkui.node';\n\
               export { LengthMetrics };\n";
    let fixture = fixture.sdk_file(EXAMPLE_KIT_REL, kit);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(MULTI_KIT_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());
    let leaf_path = harness
        .fixture
        .sdk_path("openharmony/ets/api/@ohos.graphics.d.ts");
    let leaf_uri = path_to_uri(&leaf_path);
    let kit_uri = path_to_uri(&harness.fixture.sdk_path(EXAMPLE_KIT_REL));

    let binding = harness.answer(
        definition_request(
            2,
            &page_uri,
            position_of(MULTI_KIT_PAGE, "LengthMetrics", 0),
        ),
        2,
    );
    assert_eq!(
        one_location(&binding),
        location_in(&leaf_uri, MULTI_KIT_LEAF, "LengthMetrics", 0),
        "the import binding reaches the leaf declaration through both hops",
    );

    let specifier = harness.answer(
        definition_request(3, &page_uri, position_of(MULTI_KIT_PAGE, "ExampleKit", 0)),
        3,
    );
    assert_eq!(
        one_location(&specifier),
        module_location_in(&kit_uri, kit, "import"),
        "the kit specifier names the complete kit source span",
    );

    assert!(harness.shutdown().is_ok());
}

/// References close the kit chain in **both directions**: from the open page the
/// answer is the SDK declaration token plus both barrel tokens, and — once the
/// editor has followed the definition and opened the declaration, as a real
/// editor does — the declaration's own caret answers the same set.
///
/// The declaration is part of the answer exactly when the client asked for it,
/// and neither direction reads the provider past the preload.
#[test]
fn references_close_the_kit_chain_from_either_end() {
    let mut harness = Harness::start(SdkFixture::kit_import());
    harness.handshake();
    harness.open_page(KIT_PAGE);

    let page_uri = harness.page_uri();
    let declaration_uri = harness.declaration_uri();
    let kit_uri = harness.kit_uri();
    let binding = location_in(page_uri.as_str(), KIT_PAGE, "ability", 0);
    let use_site = location_in(page_uri.as_str(), KIT_PAGE, "ability", 1);
    let declaration = location_in(declaration_uri.as_str(), ABILITY_DECLARATION, "ability", 0);
    let barrel_binding = location_in(kit_uri.as_str(), EXAMPLE_KIT, "ability", 0);
    // `EXAMPLE_KIT` spells `ability` three times as a plain substring, and the
    // middle one is the **string literal** `'@ohos.ability'`, which names no
    // reference at all. The forwarded-name occurrence is the export-list token,
    // so it is the third substring and the second identifier.
    let barrel_export = location_in(kit_uri.as_str(), EXAMPLE_KIT, "ability", 2);

    let reads = harness.io.read_count();
    // From the open page: the whole chain, declaration first, then the page's
    // own tokens and the barrel's import binding and export-list name.
    let from_page = locations(&harness.answer(
        references_request(
            2,
            page_uri.as_str(),
            position_of(KIT_PAGE, "ability", 1),
            true,
        ),
        2,
    ));
    assert_eq!(
        from_page,
        vec![
            declaration.clone(),
            binding.clone(),
            use_site.clone(),
            barrel_binding.clone(),
            barrel_export.clone(),
        ],
        "the page's references are the whole kit chain"
    );

    // Without the declaration the set is the same minus the SDK token.
    let without_declaration = locations(&harness.answer(
        references_request(
            3,
            page_uri.as_str(),
            position_of(KIT_PAGE, "ability", 1),
            false,
        ),
        3,
    ));
    assert_eq!(
        without_declaration,
        vec![
            binding.clone(),
            use_site.clone(),
            barrel_binding.clone(),
            barrel_export.clone(),
        ],
        "the declaration is answered only when requested"
    );

    // The editor follows the definition and opens the declaration. From the
    // declaration's caret the same chain comes back — the definition above
    // pins that this open is not what makes the navigation work.
    harness.open_declaration();
    let from_declaration = locations(&harness.answer(
        references_request(
            4,
            declaration_uri.as_str(),
            position_of(ABILITY_DECLARATION, "ability", 0),
            true,
        ),
        4,
    ));
    assert_eq!(
        from_declaration,
        vec![
            declaration,
            binding,
            use_site,
            barrel_binding,
            barrel_export
        ],
        "the declaration's references are the whole kit chain"
    );
    assert_eq!(
        harness.io.read_count(),
        reads,
        "references read nothing past the preload: {:?}",
        harness.reads_since(reads)
    );

    assert!(harness.shutdown().is_ok());
}

/// Hover over the project use site round-trips through the dispatcher and
/// answers markdown. The *content* contract (that it describes the SDK symbol)
/// is pinned elsewhere; this test only closes the request path.
#[test]
fn hover_over_the_project_use_site_answers_markdown() {
    let mut harness = Harness::start(SdkFixture::kit_import());
    harness.handshake();
    harness.open_page(KIT_PAGE);

    let reads = harness.io.read_count();
    let value = harness.answer(
        hover_request(
            2,
            &path_to_uri(&harness.fixture.page_path()),
            position_of(KIT_PAGE, "ability", 1),
        ),
        2,
    );
    let hover: Option<lsp_types::Hover> =
        serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("a hover: {error}"));
    let hover = hover.unwrap_or_else(|| panic!("a hover answer: {value}"));
    let HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover contents: {:?}", hover.contents);
    };
    assert_eq!(markup.kind, MarkupKind::Markdown, "the hover is markdown");
    assert!(
        !markup.value.is_empty(),
        "the hover has content: {markup:?}"
    );
    assert_eq!(
        harness.io.read_count(),
        reads,
        "hover reads nothing past the preload: {:?}",
        harness.reads_since(reads)
    );

    assert!(harness.shutdown().is_ok());
}

const CONTEXTUAL_PAGE: &str = "\
const duration = 99;
const explicit: UiOptions = { duration: 1 };
configure({
  duration: 2,
  nested: { left: 3 },
  items: [{ top: 4 }],
  placement: { top: 5 }
});
select({ alpha: 6 });
paint({ color: 7 });
const genericItems: Array<ClassItem> = [{ top: 8 }]
const suffixItems: ClassItem[] = [{ top: 9 }];
";

const CONTEXTUAL_DECLARATION: &str = "\
interface UiOptions {
  duration?: number;
  nested?: Nested;
  items?: Item[];
  placement?: Placement | Length;
}
interface Nested {
  left?: number;
}
interface Item {
  top?: number;
}
class ClassItem {
  top?: number;
}
interface Placement {
  top?: number;
}
interface SignatureA {
  alpha?: number;
}
interface SignatureB {
  beta?: number;
}
interface PaintOptions {
  color?: number;
}
type Optional<T> = T | undefined;
type Length = string | number;
declare function configure(options: UiOptions): void;
declare function select(options: SignatureA): void;
declare function select(options: SignatureB): void;
declare function paint(options: PaintOptions): void;
declare function paint(options: Optional<PaintOptions>): void;
";

/// Definition follows the same proven contextual key member Hover does for
/// call arguments, explicit written types, nested objects, arrays and
/// structured union alternatives.
#[test]
fn contextual_object_key_definitions_use_call_written_and_nested_contexts() {
    let fixture = SdkFixture::new()
        .sdk_file(COMMON_DTS_REL, CONTEXTUAL_DECLARATION)
        .project_file(PAGE_REL, CONTEXTUAL_PAGE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(CONTEXTUAL_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());
    let sdk_uri = path_to_uri(&harness.fixture.sdk_path(COMMON_DTS_REL));

    for (request_id, token, page_occurrence, declaration_occurrence) in [
        (2, "duration", 1, 0),
        (3, "duration", 2, 0),
        (4, "left", 0, 0),
        (5, "top", 0, 0),
        (6, "top", 1, 2),
        (7, "alpha", 0, 0),
        (8, "color", 0, 0),
        (9, "top", 2, 1),
        (10, "top", 3, 1),
    ] {
        let answer = harness.answer(
            definition_request(
                request_id,
                &page_uri,
                position_of(CONTEXTUAL_PAGE, token, page_occurrence),
            ),
            request_id,
        );
        assert_eq!(
            one_location(&answer),
            location_in(
                sdk_uri.as_str(),
                CONTEXTUAL_DECLARATION,
                token,
                declaration_occurrence,
            ),
            "{token} occurrence {page_occurrence} uses its contextual declaration"
        );
    }

    assert!(harness.shutdown().is_ok());
}

const CUSTOM_COMPONENT_PAGE: &str = "\
import { ContextCard } from '../components/ContextCard';

@Entry
@Component
struct ContextPage {
  build() {
    ContextCard({ label: 'inside' });
  }
}
";

const CUSTOM_COMPONENT_DECLARATION: &str = "\
@Component
export struct ContextCard {
  @Prop label: string;
}
";

/// A custom component call receives the component instance's declared
/// properties as its object-literal context.
#[test]
fn contextual_object_key_definition_uses_custom_component_properties() {
    const CUSTOM_COMPONENT_REL: &str = "entry/src/main/ets/components/ContextCard.ets";
    let fixture = SdkFixture::new()
        .sdk_file(COMMON_DTS_REL, "")
        .project_file(CUSTOM_COMPONENT_REL, CUSTOM_COMPONENT_DECLARATION)
        .project_file(PAGE_REL, CUSTOM_COMPONENT_PAGE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(CUSTOM_COMPONENT_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());
    let component_uri = harness.fixture.project_root.join(CUSTOM_COMPONENT_REL);

    let answer = harness.answer(
        definition_request(2, &page_uri, position_of(CUSTOM_COMPONENT_PAGE, "label", 0)),
        2,
    );
    assert_eq!(
        one_location(&answer),
        location_in(
            path_to_uri(&component_uri).as_str(),
            CUSTOM_COMPONENT_DECLARATION,
            "label",
            0,
        ),
        "the component call property points at the component's field"
    );

    assert!(harness.shutdown().is_ok());
}

const COMPONENT_OPTIONS_DECLARATION: &str = "\
declare enum ButtonType {
  Normal
}
declare interface ButtonOptions {
  type?: ButtonType;
}
declare interface ButtonAttribute {}
interface ButtonInterface {
  (): ButtonAttribute;
  (options: ButtonOptions): ButtonAttribute;
}
declare const Button: ButtonInterface;

declare enum XComponentType {
  SURFACE
}
declare class XComponentController {}
declare interface XComponentOptions {
  type: XComponentType;
  controller: XComponentController;
}
declare interface XComponentAttribute {}
interface XComponentInterface {
  (value: {
    id: string;
    type: string;
  }): XComponentAttribute;
  (value: XComponentOptions): XComponentAttribute;
}
declare const XComponent: XComponentInterface;
";

const COMPONENT_OPTIONS_PAGE: &str = "\
@Component
struct Page {
  controller: XComponentController = new XComponentController();
  build() {
    Button({ type: ButtonType.Normal }) {
      XComponent({ type: XComponentType.SURFACE, controller: this.controller })
    }
  }
}
";

/// An empty-call overload beside an options overload describes the same ArkUI
/// component. The written object argument proves the options overload; the
/// missing parameter zero on the empty-call overload is not competing proof.
#[test]
fn contextual_object_key_definition_skips_overloads_without_the_written_argument() {
    let fixture = SdkFixture::new()
        .sdk_file(COMMON_DTS_REL, COMPONENT_OPTIONS_DECLARATION)
        .project_file(PAGE_REL, COMPONENT_OPTIONS_PAGE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(COMPONENT_OPTIONS_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());
    let sdk_uri = path_to_uri(&harness.fixture.sdk_path(COMMON_DTS_REL));

    let button = harness.answer(
        definition_request(2, &page_uri, position_of(COMPONENT_OPTIONS_PAGE, "type", 0)),
        2,
    );
    assert_eq!(
        one_location(&button),
        location_in(sdk_uri.as_str(), COMPONENT_OPTIONS_DECLARATION, "type", 0,)
    );

    let xcomponent = harness.answer(
        definition_request(3, &page_uri, position_of(COMPONENT_OPTIONS_PAGE, "type", 1)),
        3,
    );
    assert_eq!(
        one_location(&xcomponent),
        location_in(sdk_uri.as_str(), COMPONENT_OPTIONS_DECLARATION, "type", 1,)
    );

    assert!(harness.shutdown().is_ok());
}

const CONTEXTUAL_FAILURE_PAGE: &str = "\
const base = { alpha: 0 };
select({ ...base, alpha: 1 });
choose({ shared: 1 });
const implicit = { implicitKey: 1 };
";

const CONTEXTUAL_FAILURE_DECLARATION: &str = "\
interface Alpha {
  alpha?: number;
}
interface Beta {
  beta?: number;
}
interface Left {
  shared?: number;
}
interface Right {
  shared?: string;
}
declare function select(options: Alpha): void;
declare function select(options: Beta): void;
declare function choose(options: Left | Right): void;
";

/// A spread loses the complete overload key set and an unannotated literal has
/// no written context. A union whose branches both declare the key answers
/// both declarations; the written value does not select one.
#[test]
fn contextual_object_key_definitions_fail_closed_without_unique_proof() {
    let fixture = SdkFixture::new()
        .sdk_file(COMMON_DTS_REL, CONTEXTUAL_FAILURE_DECLARATION)
        .project_file(PAGE_REL, CONTEXTUAL_FAILURE_PAGE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(CONTEXTUAL_FAILURE_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());

    for (request_id, token, occurrence) in [(2, "alpha", 1), (3, "implicitKey", 0)] {
        let answer = harness.answer(
            definition_request(
                request_id,
                &page_uri,
                position_of(CONTEXTUAL_FAILURE_PAGE, token, occurrence),
            ),
            request_id,
        );
        assert_eq!(
            one_location(&answer),
            location_in(
                page_uri.as_str(),
                CONTEXTUAL_FAILURE_PAGE,
                token,
                occurrence,
            ),
            "{token} keeps its local property identity when context is not unique"
        );
    }
    let shared = harness.answer(
        definition_request(
            4,
            &page_uri,
            position_of(CONTEXTUAL_FAILURE_PAGE, "shared", 0),
        ),
        4,
    );
    let sdk_uri = path_to_uri(&harness.fixture.sdk_path(COMMON_DTS_REL));
    let mut found = locations(&shared);
    found.sort_by_key(|location| location.range.start.line);
    assert_eq!(
        found,
        vec![
            location_in(
                sdk_uri.as_str(),
                CONTEXTUAL_FAILURE_DECLARATION,
                "shared",
                0,
            ),
            location_in(
                sdk_uri.as_str(),
                CONTEXTUAL_FAILURE_DECLARATION,
                "shared",
                1,
            ),
        ],
        "both union constituents that declare the key answer it"
    );

    assert!(harness.shutdown().is_ok());
}

const UNRESOLVED_COMPOSITE_PAGE: &str = "\
union({ value: 1 });
intersection({ value: 1 });
";

const UNRESOLVED_COMPOSITE_DECLARATION: &str = "\
interface Known {
  value?: number;
}
declare function union(options: Known | Missing): void;
declare function intersection(options: Known & Missing): void;
";

#[test]
fn contextual_object_key_definition_does_not_skip_an_unresolved_composite_branch() {
    let fixture = SdkFixture::new()
        .sdk_file(COMMON_DTS_REL, UNRESOLVED_COMPOSITE_DECLARATION)
        .project_file(PAGE_REL, UNRESOLVED_COMPOSITE_PAGE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(UNRESOLVED_COMPOSITE_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());

    for (request_id, occurrence) in [(2, 0), (3, 1)] {
        let answer = harness.answer(
            definition_request(
                request_id,
                &page_uri,
                position_of(UNRESOLVED_COMPOSITE_PAGE, "value", occurrence),
            ),
            request_id,
        );
        assert_eq!(
            one_location(&answer),
            location_in(
                page_uri.as_str(),
                UNRESOLVED_COMPOSITE_PAGE,
                "value",
                occurrence,
            ),
            "an unresolved union/intersection constituent keeps the local property identity"
        );
    }

    assert!(harness.shutdown().is_ok());
}

const CANONICAL_OPTIONAL_PAGE: &str = "\
paint({ color: 7 });
";

const CANONICAL_OPTIONAL_DECLARATION: &str = "\
type Optional<T> = T | undefined;
interface PaintOptions {
  color?: number;
}
declare function paint(options: Optional<PaintOptions>): void;
";

#[test]
fn contextual_object_key_definition_unwraps_the_canonical_sdk_optional_alias() {
    let fixture = SdkFixture::new()
        .sdk_file(COMMON_DTS_REL, CANONICAL_OPTIONAL_DECLARATION)
        .project_file(PAGE_REL, CANONICAL_OPTIONAL_PAGE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(CANONICAL_OPTIONAL_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());
    let sdk_uri = path_to_uri(&harness.fixture.sdk_path(COMMON_DTS_REL));

    let answer = harness.answer(
        definition_request(
            2,
            &page_uri,
            position_of(CANONICAL_OPTIONAL_PAGE, "color", 0),
        ),
        2,
    );
    assert_eq!(
        one_location(&answer),
        location_in(sdk_uri.as_str(), CANONICAL_OPTIONAL_DECLARATION, "color", 0,),
        "the canonical Optional alias contributes its wrapped parameter type"
    );

    assert!(harness.shutdown().is_ok());
}

const LOCAL_OPTIONAL_PAGE: &str = "\
type Optional<T> = { target?: Payload };
interface Payload {
  target?: number;
}
declare function paint(options: Optional<Payload>): void;
paint({ target: 1 });
";

#[test]
fn contextual_object_key_definition_keeps_a_same_named_local_optional_alias() {
    let fixture = SdkFixture::new()
        .sdk_file(COMMON_DTS_REL, "")
        .project_file(PAGE_REL, LOCAL_OPTIONAL_PAGE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(LOCAL_OPTIONAL_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());

    let answer = harness.answer(
        definition_request(2, &page_uri, position_of(LOCAL_OPTIONAL_PAGE, "target", 2)),
        2,
    );
    assert_eq!(
        one_location(&answer),
        location_in(page_uri.as_str(), LOCAL_OPTIONAL_PAGE, "target", 0),
        "a project-local Optional alias keeps its own object member"
    );

    assert!(harness.shutdown().is_ok());
}

const CHAINED_CONTEXT_PAGE: &str = "\
node
  .width(10)
  .margin({ left: 8 });
";

const CHAINED_CONTEXT_DECLARATION: &str = "\
declare const node: NodeAttribute;
declare class NodeAttribute {
  width(value: Length): NodeAttribute;
  margin(value: Padding | Length | LocalizedPadding): NodeAttribute;
}
type Padding = {
  left?: Length;
};
interface LocalizedPadding {
  start?: Length;
}
type Length = string | number;
";

/// UI attribute chains project the receiver through their preceding calls
/// before the contextual object argument is read.
#[test]
fn contextual_object_key_definition_projects_a_chained_receiver() {
    let fixture = SdkFixture::new()
        .sdk_file(COMMON_DTS_REL, CHAINED_CONTEXT_DECLARATION)
        .project_file(PAGE_REL, CHAINED_CONTEXT_PAGE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(CHAINED_CONTEXT_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());
    let sdk_uri = path_to_uri(&harness.fixture.sdk_path(COMMON_DTS_REL));

    let answer = harness.answer(
        definition_request(2, &page_uri, position_of(CHAINED_CONTEXT_PAGE, "left", 0)),
        2,
    );
    assert_eq!(
        one_location(&answer),
        location_in(sdk_uri.as_str(), CHAINED_CONTEXT_DECLARATION, "left", 0),
        "the chained attribute receiver supplies the contextual object type"
    );

    assert!(harness.shutdown().is_ok());
}

const COMPONENT_UNION_ATTRIBUTE_PAGE: &str = "\
Text('x')
  .margin({ top: 10 });
";

const COMPONENT_UNION_ATTRIBUTE_DECLARATION: &str = "\
declare interface TextInterface {
  (content: string): TextAttribute;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {}
declare class CommonMethod<T> {
  margin(value: Margin | Length | LocalizedMargin): T;
}
declare const Text: TextInterface;
interface Margin {
  top?: Length;
}
interface LocalizedMargin {
  top?: LengthMetrics;
}
interface LengthMetrics {
  value: number;
}
type Length = string | number;
";

/// The ArkUI attribute shape: a component call returns an attribute class whose
/// `margin` comes from the generic `CommonMethod<T>` heritage and takes
/// `Margin | Length | LocalizedMargin`. The key answers both interfaces that
/// declare it, through the inheritance and the union, once each.
#[test]
fn contextual_object_key_definition_lists_both_union_constituents_of_an_attribute() {
    let fixture = SdkFixture::new()
        .sdk_file(COMMON_DTS_REL, COMPONENT_UNION_ATTRIBUTE_DECLARATION)
        .project_file(PAGE_REL, COMPONENT_UNION_ATTRIBUTE_PAGE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(COMPONENT_UNION_ATTRIBUTE_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());
    let sdk_uri = path_to_uri(&harness.fixture.sdk_path(COMMON_DTS_REL));

    let answer = harness.answer(
        definition_request(
            2,
            &page_uri,
            position_of(COMPONENT_UNION_ATTRIBUTE_PAGE, "top", 0),
        ),
        2,
    );
    let mut found = locations(&answer);
    found.sort_by_key(|location| location.range.start.line);
    assert_eq!(
        found,
        vec![
            location_in(
                sdk_uri.as_str(),
                COMPONENT_UNION_ATTRIBUTE_DECLARATION,
                "top",
                0,
            ),
            location_in(
                sdk_uri.as_str(),
                COMPONENT_UNION_ATTRIBUTE_DECLARATION,
                "top",
                1,
            ),
        ],
        "the Margin and LocalizedMargin members both answer the key"
    );

    assert!(harness.shutdown().is_ok());
}

const UNION_CONTEXT_PAGE: &str = "\
node
  .width(10)
  .margin({ top: 8, bottom: 4 });
";

const UNION_CONTEXT_DECLARATION: &str = "\
declare const node: NodeAttribute;
declare class NodeAttribute {
  width(value: Length): NodeAttribute;
  margin(value: Padding | Length | LocalizedPadding): NodeAttribute;
}
type Padding = {
  top?: Length;
  bottom?: Length;
};
interface LocalizedPadding {
  top?: LengthMetrics;
  bottom?: LengthMetrics;
}
interface LengthMetrics {
  value: number;
}
type Length = string | number | VendorLength;
interface VendorLength {
  resource: number;
}
";

/// A union parameter exposes the same key through several object shapes.
/// Definition answers the member of **every** shape that declares it — the
/// reference lists both candidates instead of picking one by the written
/// value; picking belongs to the rename axis.
#[test]
fn contextual_object_key_definition_answers_every_union_constituent() {
    let fixture = SdkFixture::new()
        .sdk_file(COMMON_DTS_REL, UNION_CONTEXT_DECLARATION)
        .project_file(PAGE_REL, UNION_CONTEXT_PAGE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(UNION_CONTEXT_PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());
    let sdk_uri = path_to_uri(&harness.fixture.sdk_path(COMMON_DTS_REL));

    for (request, key) in [(2, "top"), (3, "bottom")] {
        let answer = harness.answer(
            definition_request(request, &page_uri, position_of(UNION_CONTEXT_PAGE, key, 0)),
            request,
        );
        let mut found = locations(&answer);
        found.sort_by_key(|location| location.range.start.line);
        assert_eq!(
            found,
            vec![
                location_in(sdk_uri.as_str(), UNION_CONTEXT_DECLARATION, key, 0),
                location_in(sdk_uri.as_str(), UNION_CONTEXT_DECLARATION, key, 1),
            ],
            "both declaring constituents answer {key}"
        );
    }

    assert!(harness.shutdown().is_ok());
}

// ------------------------------------------------------------------- refresh

/// The answer follows the client text: a `didChange` that removes the import
/// makes the old position answer `null`, and changing the text back restores the
/// navigation. This is what makes a stale answer impossible.
#[test]
fn a_change_that_removes_the_import_refreshes_the_answer() {
    let mut harness = Harness::start(SdkFixture::kit_import());
    harness.handshake();
    harness.open_page(KIT_PAGE);

    let page = path_to_uri(&harness.fixture.page_path());
    let use_site: Position = position_of(KIT_PAGE, "ability", 1);
    let expected = location_in(&page, KIT_PAGE, "ability", 0);

    let before = harness.answer(definition_request(2, &page, use_site), 2);
    assert_eq!(one_location(&before), expected);

    // The import is gone; the old position no longer names a symbol.
    harness.replace_page(2, "const total = 0;\n");
    let after = harness.answer(definition_request(3, &page, use_site), 3);
    assert!(
        after.is_null(),
        "the refreshed answer is null, not the stale SDK location: {after}"
    );

    // Changing the text back restores the navigation.
    harness.replace_page(3, KIT_PAGE);
    let restored = harness.answer(definition_request(4, &page, use_site), 4);
    assert_eq!(
        one_location(&restored),
        expected,
        "the answer follows the client text back"
    );

    assert!(harness.shutdown().is_ok());
}

// ------------------------------------------------------------------- failure

/// A kit that does not exist never invents an SDK location: the answer is not a
/// path inside the SDK tree, and the session keeps answering afterwards.
///
/// The production contract for an unresolved module is the documented in-file
/// fallback to the import binding (`crossfile_navigation.rs`,
/// `unresolved_import_falls_back_to_the_import_binding`), so the assertion here
/// is the one the server actually owes: **no fabricated declaration** — the
/// answer is `null` or the page's own binding token, never a file the import
/// does not name.
#[test]
fn a_missing_kit_never_fabricates_a_declaration_and_the_session_keeps_answering() {
    let mut harness = Harness::start(
        SdkFixture::new()
            .declaration("@ohos.ability", ABILITY_DECLARATION)
            .project_file(PAGE_REL, MISSING_KIT_PAGE),
    );
    harness.handshake();
    harness.open_page(MISSING_KIT_PAGE);

    let page = path_to_uri(&harness.fixture.page_path());
    let value = harness.answer(
        definition_request(2, &page, position_of(MISSING_KIT_PAGE, "ability", 1)),
        2,
    );
    let sdk_prefix = path_to_uri(&harness.fixture.sdk_root);
    if value.is_null() {
        // Fail-closed with no answer at all is the strongest shape.
    } else {
        let answers = locations_from_definition(&value);
        assert!(!answers.is_empty(), "a null-or-location answer: {value}");
        for location in &answers {
            assert!(
                !location.uri.as_str().starts_with(&sdk_prefix),
                "the missing kit never answers an SDK file: {location:?}"
            );
            assert_eq!(
                location.uri,
                harness.page_uri(),
                "the only location the server may name is the in-file binding"
            );
        }
    }

    // The session keeps serving: a same-file declaration still resolves, and a
    // second session state is not required.
    let local = harness.answer(
        definition_request(3, &page, position_of(MISSING_KIT_PAGE, "local", 1)),
        3,
    );
    assert_eq!(
        one_location(&local),
        location_in(page.as_str(), MISSING_KIT_PAGE, "local", 0),
        "the failure did not end the session's useful answers"
    );

    assert!(harness.shutdown().is_ok());
}

#[test]
fn definition_distinguishes_a_barrel_import_binding_from_a_direct_declaration() {
    const PAGE: &str = "\
import { RemotePayload as BarrelPayload } from '@kit.DefinitionKit';
import { RemotePayload } from '@ohos.definition';
const barrelled: BarrelPayload = { value: 1 };
const direct: RemotePayload = { value: 2 };
";
    const DECLARATION: &str = "export interface RemotePayload { value: number; }\n";
    let mut harness = Harness::start(
        SdkFixture::new()
            .declaration("@ohos.definition", DECLARATION)
            .kit(
                "@kit.DefinitionKit",
                "export { RemotePayload } from '@ohos.definition';\n",
            )
            .project_file(PAGE_REL, PAGE),
    );
    harness.handshake();
    harness.open_page(PAGE);

    let page_uri = path_to_uri(&harness.fixture.page_path());
    let barrel = harness.answer(
        definition_request(2, &page_uri, position_of(PAGE, "BarrelPayload", 1)),
        2,
    );
    assert_eq!(
        one_location(&barrel),
        location_in(&page_uri, PAGE, "BarrelPayload", 0),
        "a barrel hop answers the local import binding"
    );

    let declaration_uri = path_to_uri(
        &harness
            .fixture
            .sdk_path("openharmony/ets/api/@ohos.definition.d.ts"),
    );
    let direct = harness.answer(
        definition_request(3, &page_uri, position_of(PAGE, "RemotePayload", 1)),
        3,
    );
    assert_eq!(
        one_location(&direct),
        location_in(&declaration_uri, DECLARATION, "RemotePayload", 0),
        "a direct import answers the target declaration"
    );

    assert!(harness.shutdown().is_ok());
}

#[test]
fn definition_covers_export_aliases_typed_shorthand_and_watch_strings() {
    const PAGE: &str = "\
import { RequestBounds } from '../types';
const latitude = 1;
const bounds: RequestBounds = { latitude };
const introObj = 1;
export { introObj as IntroObj };
@Entry
@Component
struct DefinitionPage {
  @State @Watch('onDayChange') day: number = 1;
  private onDayChange(): void {}
  build() {
    this.onDayChange();
  }
}
";
    const TYPES: &str = "export interface RequestBounds { latitude: number; }\n";
    let mut harness = Harness::start(
        SdkFixture::new()
            .declaration(ABILITY_DECLARATION_NAME, ABILITY_DECLARATION)
            .project_file("entry/src/main/ets/types.ets", TYPES)
            .project_file(PAGE_REL, PAGE),
    );
    harness.handshake();
    harness.open_page(PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());

    let shorthand = locations_from_definition(&harness.answer(
        definition_request(2, &page_uri, position_of(PAGE, "latitude", 1)),
        2,
    ));
    let types_uri = path_to_uri(
        &harness
            .fixture
            .project_root
            .join("entry/src/main/ets/types.ets"),
    );
    assert_eq!(
        shorthand,
        vec![
            location_in(&page_uri, PAGE, "latitude", 0),
            location_in(&types_uri, TYPES, "latitude", 0),
        ],
        "a typed shorthand key names its local value and contextual member"
    );

    let exported_alias = harness.answer(
        definition_request(3, &page_uri, position_of(PAGE, "IntroObj", 0)),
        3,
    );
    assert_eq!(
        one_location(&exported_alias),
        location_in(&page_uri, PAGE, "introObj", 0),
        "an export alias keeps the source declaration identity"
    );

    let watch = harness.answer(
        definition_request(4, &page_uri, position_of(PAGE, "'onDayChange'", 0)),
        4,
    );
    assert_eq!(
        one_location(&watch),
        location_in(&page_uri, PAGE, "onDayChange", 1),
        "the @Watch string names the enclosing method"
    );

    assert!(harness.shutdown().is_ok());
}

#[test]
fn definition_bootstraps_a_declaration_backed_lowercase_global() {
    const PAGE: &str = "console.info('ready');\n";
    const GLOBAL: &str = "declare class console { info(message: string): void; }\n";
    let mut harness = Harness::start(
        SdkFixture::new()
            .declaration(ABILITY_DECLARATION_NAME, ABILITY_DECLARATION)
            .sdk_file(
                "openharmony/ets/build-tools/ets-loader/declarations/global.d.ts",
                GLOBAL,
            )
            .project_file(PAGE_REL, PAGE),
    );
    harness.handshake();
    harness.open_page(PAGE);

    let page_uri = path_to_uri(&harness.fixture.page_path());
    let global_uri = path_to_uri(
        &harness
            .fixture
            .sdk_path("openharmony/ets/build-tools/ets-loader/declarations/global.d.ts"),
    );
    let console = harness.answer(
        definition_request(2, &page_uri, position_of(PAGE, "console", 0)),
        2,
    );
    assert_eq!(
        one_location(&console),
        location_in(&global_uri, GLOBAL, "console", 0),
        "the SDK index decides a lowercase global without a filename convention"
    );

    assert!(harness.shutdown().is_ok());
}

#[test]
fn definition_preserves_the_merged_standard_global_declaration_group() {
    const PAGE: &str = "let objectValue: Object;\n";
    const STANDARD: &str = "\
interface Object { constructorValue: unknown; }
declare var Object: Object;
";
    let mut harness = Harness::start(
        SdkFixture::new()
            .declaration(ABILITY_DECLARATION_NAME, ABILITY_DECLARATION)
            .sdk_file(
                "openharmony/ets/build-tools/ets-loader/node_modules/typescript/lib/lib.es5.d.ts",
                STANDARD,
            )
            .project_file(PAGE_REL, PAGE),
    );
    harness.handshake();
    harness.open_page(PAGE);

    let page_uri = path_to_uri(&harness.fixture.page_path());
    let standard_uri = path_to_uri(&harness.fixture.sdk_path(
        "openharmony/ets/build-tools/ets-loader/node_modules/typescript/lib/lib.es5.d.ts",
    ));
    let object = locations_from_definition(&harness.answer(
        definition_request(2, &page_uri, position_of(PAGE, "Object", 0)),
        2,
    ));
    assert_eq!(
        object,
        vec![
            location_in(&standard_uri, STANDARD, "Object", 0),
            location_in(&standard_uri, STANDARD, "Object", 1),
        ],
        "a merged ambient declaration exposes every declaration kind"
    );

    assert!(harness.shutdown().is_ok());
}

const MAP_STANDARD: &str = "\
interface Map<K, V> {
  get(key: K): V | undefined;
}
interface MapConstructor {
  new <K, V>(): Map<K, V>;
}
declare var Map: MapConstructor;
";

const GUARDED_MAP_MODEL: &str = "\
export class SampleItem {
  id: string = '';
  buyNum: number = 0;
}
";

const GUARDED_MAP_PAGE: &str = "\
import { SampleItem } from '../model/SampleModelData';
const foods = new Map<string, SampleItem>();
let item = foods.get('id');
if (item) {
  item.buyNum++;
}
";

/// A generic standard-library call result is `SampleItem | undefined`; the
/// truthiness guard narrows it to `SampleItem`, and the member definition
/// reaches the project declaration that supplies the class.
#[test]
fn definition_follows_a_guarded_map_value_to_its_class_member() {
    const MAP_STANDARD_REL: &str =
        "openharmony/ets/build-tools/ets-loader/node_modules/typescript/lib/lib.es5.d.ts";
    const MODEL_REL: &str = "entry/src/main/ets/model/SampleModelData.ets";
    let fixture = SdkFixture::new()
        .declaration(ABILITY_DECLARATION_NAME, ABILITY_DECLARATION)
        .sdk_file(MAP_STANDARD_REL, MAP_STANDARD)
        .project_file(MODEL_REL, GUARDED_MAP_MODEL)
        .project_file(PAGE_REL, GUARDED_MAP_PAGE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(GUARDED_MAP_PAGE);

    let page_uri = path_to_uri(&harness.fixture.page_path());
    let model_uri = path_to_uri(&harness.fixture.project_root().join(MODEL_REL));
    let answer = harness.answer(
        definition_request(2, &page_uri, position_of(GUARDED_MAP_PAGE, "buyNum", 0)),
        2,
    );
    assert_eq!(
        one_location(&answer),
        location_in(&model_uri, GUARDED_MAP_MODEL, "buyNum", 0)
    );

    assert!(harness.shutdown().is_ok());
}

#[test]
fn a_default_import_without_a_default_export_stays_on_its_local_binding() {
    const PAGE: &str = "\
import base from '@ohos.base';
const value: base.Item = { value: 1 };
";
    const DECLARATION: &str = "export interface Item { value: number; }\n";
    let mut harness = Harness::start(
        SdkFixture::new()
            .declaration("@ohos.base", DECLARATION)
            .project_file(PAGE_REL, PAGE),
    );
    harness.handshake();
    harness.open_page(PAGE);

    let page_uri = path_to_uri(&harness.fixture.page_path());
    let answer = harness.answer(
        definition_request(2, &page_uri, position_of(PAGE, "base", 2)),
        2,
    );
    assert_eq!(
        one_location(&answer),
        location_in(&page_uri, PAGE, "base", 0),
        "the local binding is the only declaration the module actually names"
    );

    assert!(harness.shutdown().is_ok());
}

#[test]
fn unresolved_definition_is_fail_closed_and_the_session_still_cleans_up() {
    const PAGE: &str = "\
function overloaded(value: number): number;
function overloaded(value: string): string;
function overloaded(value: number | string): number | string { return 1; }
const selected = overloaded(1);
const missing = notDefined;
const stable = 1;
const again = stable;
";
    let mut harness = Harness::start(
        SdkFixture::new()
            .declaration(ABILITY_DECLARATION_NAME, ABILITY_DECLARATION)
            .project_file(PAGE_REL, PAGE),
    );
    harness.handshake();
    harness.open_page(PAGE);
    let page_uri = path_to_uri(&harness.fixture.page_path());

    let overloaded = locations_from_definition(&harness.answer(
        definition_request(2, &page_uri, position_of(PAGE, "overloaded", 3)),
        2,
    ));
    assert_eq!(
        overloaded,
        vec![
            location_in(&page_uri, PAGE, "overloaded", 0),
            location_in(&page_uri, PAGE, "overloaded", 1),
            location_in(&page_uri, PAGE, "overloaded", 2),
        ],
        "an overload group stays explicit instead of choosing one declaration"
    );

    let unresolved = harness.answer(
        definition_request(3, &page_uri, position_of(PAGE, "notDefined", 0)),
        3,
    );
    assert!(unresolved.is_null(), "an unresolved name has no definition");

    let stable = harness.answer(
        definition_request(4, &page_uri, position_of(PAGE, "stable", 1)),
        4,
    );
    assert_eq!(
        one_location(&stable),
        location_in(&page_uri, PAGE, "stable", 0),
        "a failed lookup does not poison the session"
    );

    assert!(harness.shutdown().is_ok());
}

/// A definition answer as a flat location list, whatever scalar/array shape the
/// server chose.
fn locations_from_definition(value: &serde_json::Value) -> Vec<lsp_types::Location> {
    let response: lsp_types::GotoDefinitionResponse = serde_json::from_value(value.clone())
        .unwrap_or_else(|error| panic!("a definition result: {error}: {value}"));
    match response {
        lsp_types::GotoDefinitionResponse::Scalar(location) => vec![location],
        lsp_types::GotoDefinitionResponse::Array(locations) => locations,
        other => panic!("expected locations, got {other:?}"),
    }
}

// ----------------------------------------------------------------- handshake

/// The initialize answer carries the capabilities the session serves, and the
/// `textDocument/definition` capability is advertised — the request the whole
/// file drives is one the client was told about.
#[test]
fn initialize_advertises_definition_and_the_handshake_completes() {
    let harness = Harness::start(SdkFixture::kit_import());
    harness
        .connection
        .sender
        .send(initialize_request(&harness.fixture.project_root))
        .expect("send initialize");
    let (_, result) = expect_ok_response(
        Message::Response(receive_response(&harness.connection, INITIALIZE_ID)),
        INITIALIZE_ID,
    );
    let result: lsp_types::InitializeResult =
        serde_json::from_value(result).expect("an initialize result");
    assert!(
        result.capabilities.definition_provider.is_some(),
        "definition is advertised: {:?}",
        result.capabilities
    );
    harness
        .connection
        .sender
        .send(initialized())
        .expect("send initialized");
    assert!(harness.shutdown().is_ok());
}

/// The recording provider is the one the fixture published, so the
/// zero-extra-reads claims above are measured and not argued.
#[test]
fn the_harness_observes_the_recording_provider() {
    let harness = Harness::start(SdkFixture::kit_import());
    harness.handshake();
    assert!(
        harness.io.read_count() > 0,
        "the fixture published a provider the session reads through: {:?}",
        harness.reads_since(0)
    );
    assert!(harness.shutdown().is_ok());
}

// ---------------------------------------------------- ambient standard library

/// `component/text.d.ts`: the ambient component name and the attribute class
/// its chain members come from. `Text` is the first `Text` substring in the
/// file, so `location_in(…, "Text", 0)` is the declaration's own token.
const TEXT_DECLARATION: &str = "declare const Text: TextInterface;\n\
     declare interface TextInterface {\n\
     \x20 (content?: string): TextAttribute;\n\
     }\n\
     declare class TextAttribute {\n\
     \x20 fontSize(value: number): TextAttribute;\n\
     }\n";

/// `component/column.d.ts`: the second ambient component, so the test proves
/// the answer is the name's own convention file and not one fixed path.
const COLUMN_DECLARATION: &str = "declare const Column: ColumnInterface;\n\
                                  declare interface ColumnInterface {\n\
                                  \x20 (): ColumnAttribute;\n\
                                  }\n\
                                  declare class ColumnAttribute {\n\
                                  \x20 width(value: number): ColumnAttribute;\n\
                                  }\n";

/// The realistic ArkUI usage: the component names are callees at the head of a
/// trailing block, which is where the ambient fallback has to be reachable.
const AMBIENT_PAGE: &str = "\
@Component
struct Page {
  build() {
    Column() {
      Text('x').fontSize(12)
    }
  }
}
";

/// Ambient/global names arrive with **no import at all**, and their definition
/// travels through the real protocol into the SDK's `component/` declaration —
/// the page is the only document the client opens, and no query reads the
/// provider past the preload. This is the protocol layer of the plan's S5
/// three-layer contract (hermetic `ambient_stdlib.rs`, this file, and the real
/// SDK in `real_sdk_e2e.rs`).
#[test]
fn a_bare_component_name_navigates_into_the_sdk_component_file() {
    let fixture = SdkFixture::new()
        .sdk_file("openharmony/ets/component/text.d.ts", TEXT_DECLARATION)
        .sdk_file("openharmony/ets/component/column.d.ts", COLUMN_DECLARATION)
        .project_file(PAGE_REL, AMBIENT_PAGE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(AMBIENT_PAGE);
    assert_eq!(
        harness.opened,
        vec![path_to_uri(&harness.fixture.page_path())],
        "the project page is the only document the client opens — no SDK file is didOpen-ed"
    );

    let text_uri = uri_of(
        &harness
            .fixture
            .sdk_path("openharmony/ets/component/text.d.ts"),
    );
    let column_uri = uri_of(
        &harness
            .fixture
            .sdk_path("openharmony/ets/component/column.d.ts"),
    );
    let page = path_to_uri(&harness.fixture.page_path());

    let reads = harness.io.read_count();
    for (id, needle, expected) in [
        (
            2,
            "Text",
            location_in(text_uri.as_str(), TEXT_DECLARATION, "Text", 0),
        ),
        (
            3,
            "Column",
            location_in(column_uri.as_str(), COLUMN_DECLARATION, "Column", 0),
        ),
        // The component attribute is a member of the ambient `TextAttribute`
        // class body in the same file.
        (
            4,
            "fontSize",
            location_in(text_uri.as_str(), TEXT_DECLARATION, "fontSize", 0),
        ),
    ] {
        let answer = harness.answer(
            definition_request(id, &page, position_of(AMBIENT_PAGE, needle, 0)),
            id,
        );
        assert_eq!(
            one_location(&answer),
            expected,
            "bare `{needle}` navigates into the ambient SDK declaration"
        );
    }
    assert_eq!(
        harness.io.read_count(),
        reads,
        "the ambient queries read nothing past the preload: {:?}",
        harness.reads_since(reads)
    );

    assert!(harness.shutdown().is_ok());
}

/// The **editor-open** half of the SDK contract: a client that follows a
/// definition into an SDK declaration holds that file as a document (`didOpen`
/// with the `ets` language id), queries from inside it, and gets the same
/// answers a closed declaration gives — then closes it and gets them again.
///
/// This is the protocol-level stand-in for the GUI pass
/// `editors/zed-arkts/README.md` "Manual checklist in Zed" asks a human to perform,
/// and it pins the property a GUI screenshot cannot state precisely: opening an
/// SDK-owned, read-only declaration changes **nothing** about its answers, and
/// closing it changes nothing back. The file lives under the SDK root, i.e.
/// outside the project root, so this also pins that an editor may open and query
/// a buffer the workspace never owned.
#[test]
fn an_open_sdk_declaration_answers_the_same_queries_as_a_closed_one() {
    let mut harness = Harness::start(SdkFixture::kit_import());
    harness.handshake();
    harness.open_page(KIT_PAGE);

    let declaration_uri = harness.declaration_uri();
    let declaration_pos = position_of(ABILITY_DECLARATION, "ability", 0);

    // Closed: the caret inside a document the client does not hold still
    // resolves to the declaration itself, and references report the whole kit
    // chain. These are the answers the open form must reproduce exactly.
    let reads = harness.io.read_count();
    let closed_definition = one_location(&harness.answer(
        definition_request(2, declaration_uri.as_str(), declaration_pos),
        2,
    ));
    let closed_references = locations(&harness.answer(
        references_request(3, declaration_uri.as_str(), declaration_pos, true),
        3,
    ));

    // Open the declaration the way the editor does after following a definition.
    harness.open_declaration();
    assert_eq!(
        harness.opened,
        vec![
            path_to_uri(&harness.fixture.page_path()),
            declaration_uri.to_string(),
        ],
        "the page and the SDK declaration are the two documents the client holds"
    );

    let open_definition = one_location(&harness.answer(
        definition_request(4, declaration_uri.as_str(), declaration_pos),
        4,
    ));
    assert_eq!(
        open_definition, closed_definition,
        "opening the SDK declaration does not change its own definition answer"
    );

    let open_references = locations(&harness.answer(
        references_request(5, declaration_uri.as_str(), declaration_pos, true),
        5,
    ));
    assert_eq!(
        open_references, closed_references,
        "opening the SDK declaration does not change its references answer"
    );

    // Hover from inside the open declaration answers markdown with a range; the
    // *content* contract is pinned in `crossfile_hover.rs` / `real_sdk_e2e.rs`,
    // this only closes the request path for an SDK-owned open buffer.
    let hover = harness.answer(
        hover_request(6, declaration_uri.as_str(), declaration_pos),
        6,
    );
    let hover = serde_json::from_value::<lsp_types::Hover>(hover)
        .expect("an SDK hover response decodes as a Hover");
    assert!(
        matches!(hover.contents, HoverContents::Markup(_)),
        "an open SDK declaration's hover answers markdown: {:?}",
        hover.contents
    );
    assert!(
        hover.range.is_some(),
        "the hover names the identifier's range"
    );
    assert!(
        !closed_references.is_empty(),
        "the closed declaration's references are the kit chain, not empty"
    );

    // Close it: every answer returns to exactly the closed-file one.
    harness.close_declaration();
    assert_eq!(
        harness.opened,
        vec![path_to_uri(&harness.fixture.page_path())],
        "only the page remains open"
    );
    let reclosed_definition = one_location(&harness.answer(
        definition_request(7, declaration_uri.as_str(), declaration_pos),
        7,
    ));
    assert_eq!(
        reclosed_definition, closed_definition,
        "closing the SDK declaration restores the closed-file answer"
    );
    assert_eq!(
        harness.io.read_count(),
        reads,
        "no step of open/query/close read the provider: {:?}",
        harness.reads_since(reads)
    );

    assert!(harness.shutdown().is_ok());
}

// ------------------------------------------- method return types in text.d.ts

/// The SDK-relative path of the ArkUI text declaration.
const TEXT_ATTRIBUTE_REL: &str = "openharmony/ets/component/text.d.ts";

/// `component/text.d.ts`: the ArkUI attribute declaration an `.ets` page
/// reaches through `Text(...)`. `font` and `fontColor` both return
/// `TextAttribute`, which this same file declares.
///
/// The JSDoc above each method also spells `TextAttribute` in `@returns`, so
/// the test locates the method declaration first and only then reads the last
/// `TextAttribute` inside it — never a whole-file occurrence index.
const TEXT_ATTRIBUTE_DECLARATION: &str = "\
declare interface Font {
  family?: string;
}
declare interface FontSettingOptions {
  enableVariableFontWeight?: boolean;
}
declare type ResourceColor = string | number;
declare class TextAttribute {
  font(fontValue: Font, options?: FontSettingOptions): TextAttribute;
  fontColor(value: ResourceColor): TextAttribute;
}
";

/// The project page: it names `TextAttribute`, so the SDK declaration that
/// declares it is part of the ambient closure — the same file a real `.ets`
/// chain reaches through `Text(...)`.
const TEXT_ATTRIBUTE_PAGE: &str = "let attribute: TextAttribute;\n";

/// Position of the `TextAttribute` **name token** in the class declaration.
///
/// The declaration line is located whole — `declare class TextAttribute` —
/// and the name is its last `TextAttribute`, so no occurrence index of the
/// whole file is involved.
fn class_name_token(source: &str, declaration: &str) -> Position {
    let at = offset_of_any(source, declaration, 0);
    let name = declaration
        .rfind("TextAttribute")
        .expect("the declaration spells the class name");
    position_at(source, at + name)
}

/// Position of the last `TextAttribute` inside the one-line method declaration
/// that starts at the first occurrence of `signature` — its return type.
///
/// The method's own JSDoc also contains `TextAttribute`; reading only the
/// declaration line is what keeps this the return-type query a user clicks.
fn method_return_type_token(source: &str, signature: &str) -> Position {
    let at = offset_of_any(source, signature, 0);
    let end = source[at..]
        .find('\n')
        .map_or(source.len(), |offset| at + offset);
    let line = &source[at..end];
    let returned = line
        .rfind("TextAttribute")
        .expect("the method returns TextAttribute");
    position_at(source, at + returned)
}

/// The two method return types in the SDK's `text.d.ts` jump to the
/// `declare class TextAttribute` name token in the same file, and the answer is
/// identical whether the SDK declaration is open in the editor or only present
/// on disk.
///
/// This is the precise buffer case the manual checklist asks a human to click:
/// after Zed follows a definition from an `.ets`
/// page into the SDK declaration, that buffer is an ArkTS declaration buffer,
/// and a definition on `font(...): TextAttribute` / `fontColor(...):
/// TextAttribute` must resolve. The method-return-type positions are the new
/// coverage; the open/closed parity harness is the one
/// `an_open_sdk_declaration_answers_the_same_queries_as_a_closed_one` uses.
#[test]
fn the_text_attribute_method_return_types_navigate_to_the_class_declaration() {
    let fixture = SdkFixture::new()
        .sdk_file(TEXT_ATTRIBUTE_REL, TEXT_ATTRIBUTE_DECLARATION)
        .project_file(PAGE_REL, TEXT_ATTRIBUTE_PAGE);
    let mut harness = Harness::start(fixture);
    harness.handshake();
    harness.open_page(TEXT_ATTRIBUTE_PAGE);

    let declaration_uri = uri_of(&harness.fixture.sdk_path(TEXT_ATTRIBUTE_REL));
    let class_name = class_name_token(TEXT_ATTRIBUTE_DECLARATION, "declare class TextAttribute");
    let expected = lsp_types::Location {
        uri: declaration_uri.clone(),
        range: lsp_types::Range {
            start: class_name,
            end: Position {
                line: class_name.line,
                character: class_name.character + "TextAttribute".len() as u32,
            },
        },
    };

    let returns = [
        (
            "font",
            method_return_type_token(TEXT_ATTRIBUTE_DECLARATION, "font(fontValue: Font"),
        ),
        (
            "fontColor",
            method_return_type_token(
                TEXT_ATTRIBUTE_DECLARATION,
                "fontColor(value: ResourceColor)",
            ),
        ),
    ];

    // Closed: the client holds only the project page. Both return types still
    // answer the class declaration in the SDK file it never opened.
    assert_eq!(
        harness.opened,
        vec![path_to_uri(&harness.fixture.page_path())],
        "the page is the only document the client opens before the jump"
    );
    let reads = harness.io.read_count();
    let mut closed = Vec::new();
    for (index, (signature, position)) in returns.iter().enumerate() {
        let id = 2 + index as i32;
        let answer = harness.answer(
            definition_request(id, declaration_uri.as_str(), *position),
            id,
        );
        let location = one_location(&answer);
        assert_eq!(
            location, expected,
            "{signature}'s return type must resolve to `declare class TextAttribute`"
        );
        closed.push(location);
    }

    // Open: Zed follows the definition and holds the SDK declaration. The
    // answers must not change.
    harness.open_sdk_file(TEXT_ATTRIBUTE_REL, TEXT_ATTRIBUTE_DECLARATION);
    assert_eq!(
        harness.opened,
        vec![
            path_to_uri(&harness.fixture.page_path()),
            declaration_uri.to_string(),
        ],
        "the page and the SDK declaration are the two documents the client holds"
    );
    let mut open = Vec::new();
    for (index, (signature, position)) in returns.iter().enumerate() {
        let id = 10 + index as i32;
        let answer = harness.answer(
            definition_request(id, declaration_uri.as_str(), *position),
            id,
        );
        let location = one_location(&answer);
        assert_eq!(
            location, expected,
            "{signature}'s return type answers the class declaration with the SDK file open"
        );
        open.push(location);
    }
    assert_eq!(
        open, closed,
        "opening the SDK declaration does not change the return-type answer"
    );

    assert_eq!(
        harness.io.read_count(),
        reads,
        "no step of the return-type navigation read the provider: {:?}",
        harness.reads_since(reads)
    );

    assert!(harness.shutdown().is_ok());
}
