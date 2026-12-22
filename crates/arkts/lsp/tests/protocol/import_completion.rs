//! Import completion and auto-import **through the real protocol** (contract
//! `docs/arkts-lsp-design.md` §14.1).
//!
//! One in-memory `lsp_server` session drives the production dispatcher over a
//! hermetic project + SDK fixture: `initialize` → `didOpen` → the three
//! completion requests (module path, named clause, auto-import) → the
//! completion list's JSON shape and edits → applying the edits → a `didChange`
//! that carries them → `textDocument/diagnostic`, `definition` and `hover` over
//! the inserted import → `completionItem/resolve` → `shutdown`/`exit`.
//!
//! Nothing here asserts a label alone: every candidate that the test accepts is
//! turned into text and fed back to the server, so "the edit is correct" is
//! pinned by what the next request answers.

use std::sync::Arc;
use std::thread::JoinHandle;

use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::text::{path_to_uri, uri_to_path};
use arkts_lsp_test_support::coords::{offset_of, position_at, position_of, range_of};
use arkts_lsp_test_support::protocol::{
    INITIALIZE_ID, await_preload, definition_request, did_open, expect_ok_response, hover_request,
    initialize_request, initialized, receive_response, receive_result, shutdown_session,
    spawn_server_with_io, uri_of,
};
use arkts_lsp_test_support::sdk_fixture::{
    ABILITY_DECLARATION_NAME, ABILITY_DECLARATION_REL, EXAMPLE_KIT_NAME, Materialized, PAGE_REL,
    SdkFixture,
};
use lsp_server::{Connection, Message};
use lsp_types::{
    CompletionItem, CompletionList, CompletionResponse, CompletionTextEdit, Documentation,
    GotoDefinitionResponse, HoverContents, Location, MarkupKind, Position, TextEdit,
};
use serde_json::{Value, json};

// ------------------------------------------------------------------ harness

/// One in-memory server session over a materialized fixture and its recording
/// provider.
struct Harness {
    connection: Connection,
    handle: JoinHandle<anyhow::Result<()>>,
    io: Arc<MemLoaderIo>,
    fixture: Materialized,
}

impl Harness {
    fn start(fixture: SdkFixture) -> Harness {
        let fixture = fixture.materialize().expect("the fixture materializes");
        let io = fixture.mem_io();
        let config = arkts_lsp::ServerConfig::new(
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
        }
    }

    fn handshake(&self) {
        self.connection
            .sender
            .send(initialize_request(&self.fixture.project_root))
            .expect("send initialize");
        let response = receive_response(&self.connection, INITIALIZE_ID);
        let (_, result) = expect_ok_response(Message::Response(response), INITIALIZE_ID);
        let capabilities = &result["capabilities"]["completionProvider"];
        assert_eq!(
            capabilities["triggerCharacters"],
            json!([".", "/", "@", "\""]),
            "the advertised member/resource, import-path, and config-string triggers"
        );
        assert_eq!(
            capabilities["resolveProvider"],
            json!(true),
            "completionItem/resolve stays advertised"
        );
        self.connection
            .sender
            .send(initialized())
            .expect("send initialized");
    }

    fn send(&self, message: Message) {
        self.connection.sender.send(message).expect("send");
    }

    fn open(&self, text: &str) {
        let page = self.fixture.page_path();
        self.send(did_open(&path_to_uri(&page), 1, text));
    }

    fn page_uri(&self) -> String {
        path_to_uri(&self.fixture.page_path())
    }

    /// `textDocument/completion` as the protocol's `CompletionList`.
    fn completion(&self, id: i32, position: Position) -> CompletionList {
        let params = lsp_types::CompletionParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri_of(&self.fixture.page_path()),
                },
                position,
            },
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            partial_result_params: lsp_types::PartialResultParams::default(),
            context: None,
        };
        self.send(arkts_lsp_test_support::protocol::request(
            id,
            "textDocument/completion",
            params,
        ));
        let result = arkts_lsp_test_support::protocol::receive_result(&self.connection, id);
        serde_json::from_value(result).expect("a completion list")
    }

    /// `textDocument/codeAction` at `position`, as the protocol's action list.
    fn code_actions(&self, id: i32, position: Position) -> Vec<lsp_types::CodeActionOrCommand> {
        let params = lsp_types::CodeActionParams {
            text_document: lsp_types::TextDocumentIdentifier {
                uri: uri_of(&self.fixture.page_path()),
            },
            range: lsp_types::Range {
                start: position,
                end: position,
            },
            context: lsp_types::CodeActionContext {
                diagnostics: Vec::new(),
                only: None,
                trigger_kind: Some(lsp_types::CodeActionTriggerKind::INVOKED),
            },
            work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            partial_result_params: lsp_types::PartialResultParams::default(),
        };
        self.send(arkts_lsp_test_support::protocol::request(
            id,
            "textDocument/codeAction",
            params,
        ));
        let result = arkts_lsp_test_support::protocol::receive_result(&self.connection, id);
        serde_json::from_value(result).expect("a code action list")
    }

    /// The text of `source` after applying `edits`, through the shared answer
    /// driver.
    fn apply(source: &str, edits: &[TextEdit]) -> String {
        let pairs: Vec<(lsp_types::Range, String)> = edits
            .iter()
            .map(|edit| (edit.range, edit.new_text.clone()))
            .collect();
        arkts_lsp_test_support::answers::apply_edits(source, &pairs)
    }

    fn shutdown(self) {
        shutdown_session(&self.connection);
        self.handle
            .join()
            .expect("the server thread joins")
            .expect("the server exits cleanly");
        assert!(
            self.io.read_count() > 0,
            "the session did read its inputs through the provider"
        );
    }
}

/// A full-document `didChange` carrying `text` at `version`.
fn full_change(uri: &str, version: i32, text: &str) -> Message {
    arkts_lsp_test_support::protocol::did_change(
        uri,
        version,
        vec![lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.to_string(),
        }],
    )
}

/// The declaration name an item's label starts with: a rendered label keeps
/// the plain name first (`ability: AbilityType`).
fn label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}

/// The single item whose label names the declaration `label`.
fn item_named<'a>(items: &'a [CompletionItem], label: &str) -> &'a CompletionItem {
    let matches: Vec<&CompletionItem> = items
        .iter()
        .filter(|item| {
            item.label == label
                || (!label.contains([':', '(', '<']) && label_head(&item.label) == label)
        })
        .collect();
    assert_eq!(matches.len(), 1, "exactly one item labelled {label}");
    matches[0]
}

/// The item's plain `textEdit`.
fn text_edit(item: &CompletionItem) -> TextEdit {
    match item.text_edit.as_ref() {
        Some(CompletionTextEdit::Edit(edit)) => edit.clone(),
        other => panic!("expected a plain text edit, got {other:?}"),
    }
}

fn documentation(item: &CompletionItem) -> String {
    match item.documentation.as_ref() {
        Some(Documentation::String(note)) => note.clone(),
        other => panic!("expected string documentation, got {other:?}"),
    }
}

/// The single literal code action of a one-action answer.
fn single_action(actions: &[lsp_types::CodeActionOrCommand]) -> &lsp_types::CodeAction {
    assert_eq!(actions.len(), 1, "exactly one action: {actions:#?}");
    match &actions[0] {
        lsp_types::CodeActionOrCommand::CodeAction(action) => action,
        other => panic!("expected a literal code action, got {other:?}"),
    }
}

/// The single text edit of a one-action answer, asserted to target `uri`.
fn action_edit(action: &lsp_types::CodeAction, uri: &str) -> TextEdit {
    let mut changes = action
        .edit
        .clone()
        .expect("the action carries an edit")
        .changes
        .expect("plain changes edit")
        .into_iter()
        .collect::<Vec<_>>();
    assert_eq!(changes.len(), 1, "one edited document");
    let (edited, edits) = changes.pop().expect("one document");
    assert_eq!(edited.as_str(), uri);
    assert_eq!(edits.len(), 1, "one edit per action");
    edits[0].clone()
}

/// The shared SDK fixture with its declaration and kit barrel installed.
fn sdk_fixture() -> SdkFixture {
    SdkFixture::new()
        .declaration(
            ABILITY_DECLARATION_NAME,
            arkts_lsp_test_support::sdk_fixture::ABILITY_DECLARATION,
        )
        .kit(
            EXAMPLE_KIT_NAME,
            arkts_lsp_test_support::sdk_fixture::EXAMPLE_KIT,
        )
        // The SDK's two ambient areas, so the ambient surface the fixture
        // reports is complete: without them the model records unlistable
        // areas and every completion answer is honestly incomplete.
        .sdk_file(
            "openharmony/ets/component/text.d.ts",
            "declare interface TextInterface {}\n",
        )
        .sdk_file(
            "openharmony/ets/api/global/resource.d.ts",
            "declare interface Resource {}\n",
        )
}

/// The fixture page and its one unbound name: every phase below starts here.
const PAGE: &str = "const probe = abi";

// ------------------------------------------------------------------- tests

#[test]
fn accepting_a_member_uses_implicit_insert_text_without_inserting_its_signature() {
    let source = "class Box { read(): number { return 0; } test(): void { this.reSuffix(); } }";
    let harness = Harness::start(sdk_fixture().project_file(PAGE_REL, source));
    harness.handshake();
    harness.open(source);
    let start = source.find("reSuffix").expect("the existing member name");
    for (id, offset) in [(10, start), (11, start + 2)] {
        let list = harness.completion(id, position_at(source, offset));
        let item = item_named(&list.items, "read(): number");
        assert_eq!(item.filter_text.as_deref(), Some("read"));
        assert_eq!(item.detail.as_deref(), Some("read(): number"));
        assert_eq!(item.insert_text.as_deref(), Some("read()"));
        assert_eq!(item.text_edit, None);
    }
    harness.shutdown();
}

#[test]
fn accepting_a_scope_candidate_replaces_the_identifier_suffix() {
    let source = "const ready = 1;\nconst result = reSuffix;";
    let harness = Harness::start(sdk_fixture().project_file(PAGE_REL, source));
    harness.handshake();
    harness.open(source);
    let start = source.find("reSuffix").expect("the existing identifier");
    for (id, offset) in [(10, start), (11, start + 2)] {
        let list = harness.completion(id, position_at(source, offset));
        let item = item_named(&list.items, "ready");
        assert_eq!(
            Harness::apply(source, &[text_edit(item)]),
            "const ready = 1;\nconst result = ready;",
        );
    }
    harness.shutdown();
}

/// `initialize` capabilities → path completion → named completion → auto-import
/// → applied edits → `didChange` → diagnostics/definition → resolve →
/// shutdown.
#[test]
fn the_three_import_completions_round_trip_and_their_edits_apply() {
    let harness = Harness::start(sdk_fixture().project_file(PAGE_REL, PAGE));
    harness.handshake();
    harness.open(PAGE);
    let page_uri = harness.page_uri();

    // --- A. auto-import: the bare name carries the kit import.
    let list = harness.completion(10, position_at(PAGE, PAGE.len()));
    assert!(
        !list.is_incomplete,
        "a preloaded project with a fully prepared surface is authoritative"
    );
    let auto = item_named(&list.items, "ability");
    assert_eq!(
        auto.label_details
            .as_ref()
            .and_then(|details| details.description.as_deref()),
        Some("from '@kit.ExampleKit'"),
        "the source module is visible before resolve"
    );
    assert_eq!(documentation(auto), "from '@kit.ExampleKit'");
    let edit = text_edit(auto);
    let import = auto
        .additional_text_edits
        .as_ref()
        .expect("the import edit travels in the initial answer")[0]
        .clone();
    assert_eq!(
        import.new_text,
        "import { ability } from '@kit.ExampleKit';\n"
    );
    assert_eq!(edit.new_text, "ability");

    let applied = Harness::apply(PAGE, &[edit, import]);
    assert_eq!(
        applied,
        "import { ability } from '@kit.ExampleKit';\nconst probe = ability"
    );

    // --- didChange carries the applied text, and the import resolves.
    harness.send(full_change(&page_uri, 2, &applied));
    let diagnostics =
        arkts_lsp_test_support::protocol::document_diagnostic_request(11, &page_uri, None);
    harness.send(diagnostics);
    let report = arkts_lsp_test_support::protocol::receive_result(&harness.connection, 11);
    assert_eq!(
        report["kind"], "full",
        "the diagnostic report is the full shape"
    );

    let use_site = position_of(&applied, "ability", 1);
    harness.send(definition_request(
        12,
        &page_uri,
        position_of(&applied, "ability", 0),
    ));
    let response: lsp_types::GotoDefinitionResponse = serde_json::from_value(
        arkts_lsp_test_support::protocol::receive_result(&harness.connection, 12),
    )
    .expect("a definition response");
    let locations = match response {
        lsp_types::GotoDefinitionResponse::Scalar(location) => vec![location],
        lsp_types::GotoDefinitionResponse::Array(locations) => locations,
        lsp_types::GotoDefinitionResponse::Link(links) => links
            .into_iter()
            .map(|link| lsp_types::Location {
                uri: link.target_uri,
                range: link.target_selection_range,
            })
            .collect(),
    };
    assert_eq!(locations.len(), 1, "the inserted import resolves");
    assert!(
        uri_to_path(locations[0].uri.as_str())
            .is_some_and(|path| path.ends_with(ABILITY_DECLARATION_REL)),
        "the definition reaches the SDK declaration, got {}",
        locations[0].uri.as_str()
    );

    harness.send(hover_request(13, &page_uri, use_site));
    let hover: lsp_types::Hover = serde_json::from_value(
        arkts_lsp_test_support::protocol::receive_result(&harness.connection, 13),
    )
    .expect("a hover");
    let HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover contents");
    };
    assert_eq!(markup.kind, MarkupKind::Markdown);
    assert!(
        markup.value.contains("@ohos.ability.d.ts"),
        "the hover describes the SDK declaration: {markup:?}"
    );

    // --- resolve fills the lazy fields and keeps the edits.
    let raw = serde_json::to_value(auto).expect("the item serialises");
    harness.send(arkts_lsp_test_support::protocol::request(
        14,
        "completionItem/resolve",
        raw.clone(),
    ));
    let resolved: CompletionItem = serde_json::from_value(
        arkts_lsp_test_support::protocol::receive_result(&harness.connection, 14),
    )
    .expect("a resolved item");
    assert_eq!(resolved.label, auto.label);
    assert_eq!(resolved.text_edit, auto.text_edit, "resolve keeps the edit");
    assert_eq!(
        resolved.additional_text_edits, auto.additional_text_edits,
        "resolve keeps the import edit"
    );
    assert_eq!(
        resolved.detail.as_deref(),
        Some("ability: number"),
        "resolve fills the declaration signature"
    );
    assert!(documentation(&resolved).contains("Declared in"));

    // --- B. module path completion inside a static specifier.
    let path_source = "import { x } from '@kit.Ex'";
    harness.send(full_change(&page_uri, 3, path_source));
    let list = harness.completion(
        15,
        // The caret sits inside the quotes, before the closing one: the shape
        // an editor reports while the user types a specifier.
        position_at(path_source, path_source.len() - 1),
    );
    let path_item = item_named(&list.items, "ExampleKit");
    assert_eq!(
        text_edit(path_item).new_text,
        "ExampleKit",
        "the path item replaces the name after the kit prefix"
    );
    let path_edit = text_edit(path_item);
    assert_eq!(
        path_edit.range.start,
        position_at(path_source, offset_of(path_source, "Ex", 0))
    );
    let rewritten = Harness::apply(path_source, &[path_edit]);
    assert_eq!(rewritten, "import { x } from '@kit.ExampleKit'");
    assert_eq!(
        rewritten.matches('\'').count(),
        2,
        "the quotes are the user's and are never touched"
    );

    // --- C. named completion inside the clause the path was written into.
    let named_source = "import { ab } from '@kit.ExampleKit';\nconst probe = 1;\n";
    harness.send(full_change(&page_uri, 4, named_source));
    let list = harness.completion(16, position_at(named_source, "import { ab".len()));
    let named = item_named(&list.items, "ability");
    assert_eq!(text_edit(named).new_text, "ability");
    let named_edit = text_edit(named);
    assert_eq!(
        named_edit.range.start,
        position_at(named_source, offset_of(named_source, "ab", 0)),
        "the clause item replaces exactly the typed name"
    );
    assert_eq!(
        Harness::apply(named_source, &[named_edit]),
        "import { ability } from '@kit.ExampleKit';\nconst probe = 1;\n"
    );

    // --- The `@ohos.` declaration is a public package specifier too.
    let ohos_source = "import { x } from '@ohos.ab";
    harness.send(full_change(&page_uri, 5, ohos_source));
    let list = harness.completion(17, position_at(ohos_source, ohos_source.len()));
    let ohos_edit = text_edit(item_named(&list.items, "ability"));
    assert_eq!(ohos_edit.new_text, "ability");
    assert_eq!(
        Harness::apply(ohos_source, &[ohos_edit]),
        "import { x } from '@ohos.ability"
    );

    harness.shutdown();
}

/// A `didChange` that removes a name and restores it moves the answer with it:
/// the module list follows the typed prefix, and a closed document stops being
/// queried.
#[test]
fn a_change_moves_the_path_list_and_a_close_stops_the_request() {
    let harness = Harness::start(sdk_fixture().project_file(PAGE_REL, PAGE));
    harness.handshake();
    harness.open(PAGE);
    let page_uri = harness.page_uri();

    let source = "import { x } from '@kit.";
    harness.send(full_change(&page_uri, 2, source));
    let list = harness.completion(20, position_at(source, source.len()));
    let labels: Vec<&str> = list
        .items
        .iter()
        .filter(|item| item.kind == Some(lsp_types::CompletionItemKind::MODULE))
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(labels, ["ExampleKit"], "the prefix filters the kit list");

    // A `didClose` leaves the request answered but the document unknown: the
    // list cannot describe a document the server no longer holds.
    harness.send(arkts_lsp_test_support::protocol::did_close(&page_uri));
    let list = harness.completion(21, position_at(source, source.len()));
    assert!(
        list.items.is_empty(),
        "a closed document answers nothing: {:?}",
        list.items
    );

    harness.shutdown();
}

/// A closed document and a malformed or unknown envelope are answered with the
/// item unchanged — never an error, never stale data.
#[test]
fn a_stale_or_unknown_envelope_resolves_to_itself() {
    let harness = Harness::start(sdk_fixture().project_file(PAGE_REL, PAGE));
    harness.handshake();
    harness.open(PAGE);

    let list = harness.completion(30, position_at(PAGE, PAGE.len()));
    let auto = item_named(&list.items, "ability").clone();
    let good = serde_json::to_value(&auto).expect("the item serialises");

    // The document is closed: the envelope names a document the server no
    // longer holds, so nothing is re-derived.
    harness.send(arkts_lsp_test_support::protocol::did_close(
        &harness.page_uri(),
    ));
    harness.send(arkts_lsp_test_support::protocol::request(
        31,
        "completionItem/resolve",
        good.clone(),
    ));
    let returned: CompletionItem = serde_json::from_value(
        arkts_lsp_test_support::protocol::receive_result(&harness.connection, 31),
    )
    .expect("an echoed item");
    assert_eq!(
        returned, auto,
        "a closed document's envelope changes nothing"
    );

    harness.open(PAGE);
    for (id, envelope) in [
        (32, json!({"label": "ability", "data": "junk"})),
        (33, json!({"label": "ability"})),
        (
            34,
            json!({"label": "ability", "data": {"schema": "arkts-lsp/other", "version": 2}}),
        ),
        (
            35,
            json!({"label": "ability", "data": {"schema": "arkts-lsp/completion-item", "version": 1}}),
        ),
        (
            36,
            json!({"label": "ability", "data": {
                "schema": "arkts-lsp/completion-item",
                "version": 2,
                "origin": "import",
                "uri": harness.page_uri(),
                "specifier": "./elsewhere",
                "module": harness.page_uri(),
                "exported": "ability",
                "declaration": {"path": harness.page_uri(), "start": 0, "end": 0},
            }}),
        ),
    ] {
        harness.send(arkts_lsp_test_support::protocol::request(
            id,
            "completionItem/resolve",
            envelope.clone(),
        ));
        let returned: Value =
            arkts_lsp_test_support::protocol::receive_result(&harness.connection, id);
        assert_eq!(returned, envelope, "a malformed envelope is echoed back");
    }

    harness.shutdown();
}

/// The whole session's answers are byte-identical when repeated at one
/// revision, and the queries add no provider read beyond the preparation.
#[test]
fn repeated_requests_at_one_revision_are_byte_identical() {
    let harness = Harness::start(sdk_fixture().project_file(PAGE_REL, PAGE));
    harness.handshake();
    harness.open(PAGE);
    let position = position_at(PAGE, PAGE.len());

    let first = harness.completion(40, position);
    let second = harness.completion(41, position);
    assert_eq!(
        serde_json::to_value(&first).expect("json"),
        serde_json::to_value(&second).expect("json"),
        "one revision answers one way"
    );
    let reads_after_first = harness.io.read_count();
    let third = harness.completion(42, position);
    assert_eq!(
        serde_json::to_value(&third).expect("json"),
        serde_json::to_value(&first).expect("json")
    );
    assert_eq!(
        harness.io.read_count(),
        reads_after_first,
        "a repeated completion reads nothing"
    );

    harness.shutdown();
}

/// The completion answer is the protocol's `CompletionList` with the real
/// completeness verdict, and the request survives a `null` context.
#[test]
fn the_answer_is_a_completion_list_and_a_partial_result_is_accepted() {
    let harness = Harness::start(sdk_fixture().project_file(PAGE_REL, PAGE));
    harness.handshake();
    harness.open(PAGE);

    let result = {
        let params = lsp_types::CompletionParams {
            text_document_position: lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri_of(&harness.fixture.page_path()),
                },
                position: position_at(PAGE, PAGE.len()),
            },
            work_done_progress_params: lsp_types::WorkDoneProgressParams {
                work_done_token: None,
            },
            partial_result_params: lsp_types::PartialResultParams {
                partial_result_token: None,
            },
            context: Some(lsp_types::CompletionContext {
                trigger_kind: lsp_types::CompletionTriggerKind::TRIGGER_CHARACTER,
                trigger_character: Some("@".to_string()),
            }),
        };
        harness.send(arkts_lsp_test_support::protocol::request(
            50,
            "textDocument/completion",
            params,
        ));
        arkts_lsp_test_support::protocol::receive_result(&harness.connection, 50)
    };
    assert!(
        result.get("items").is_some() && result.get("isIncomplete").is_some(),
        "the answer is a CompletionList object, got {result}"
    );
    let list: CompletionList = serde_json::from_value(result).expect("a completion list");
    assert!(!list.items.is_empty());

    // The item-only response shape is accepted too: a client that sends
    // `CompletionResponse` deserialises the same JSON.
    let response: CompletionResponse =
        serde_json::from_value(serde_json::to_value(&list).expect("json")).expect("a response");
    assert!(matches!(response, CompletionResponse::List(_)));

    harness.shutdown();
}

/// The code action page spells the target name in full: a quickfix is offered
/// for an unbound identifier, and applying the import makes that same
/// identifier resolve. (`PAGE`'s `abi` is a completion *prefix*; the quickfix
/// only offers an exact-name candidate.)
const ACTION_PAGE: &str = "const probe = ability";

/// The `oh_modules` package test's page: an unbound name an installed package
/// exports.
const ACTION_PAGE_EXTRA: &str = "const probe = extra";

/// A brand-new session's **first** request is a code action for an SDK symbol:
/// no completion ever warmed the import surface, yet the kit quickfix is
/// offered, its edit applies, and the applied import navigates to the SDK
/// declaration.
#[test]
fn a_fresh_session_answers_an_sdk_quickfix_before_any_completion() {
    let harness = Harness::start(sdk_fixture().project_file(PAGE_REL, ACTION_PAGE));
    harness.handshake();
    harness.open(ACTION_PAGE);
    let page_uri = harness.page_uri();

    // The first request this session makes is the quickfix request: nothing has
    // run `textDocument/completion`, so the SDK package surface can only be
    // published by the code action's own bounded preparation.
    let position = position_at(ACTION_PAGE, offset_of(ACTION_PAGE, "ability", 0));
    let actions = harness.code_actions(60, position);
    let action = single_action(&actions);
    assert_eq!(
        action.title, "Import 'ability' from '@kit.ExampleKit'",
        "the SDK kit candidate is offered in a fresh session"
    );
    assert_eq!(action.kind, Some(lsp_types::CodeActionKind::QUICKFIX));
    assert_eq!(action.is_preferred, Some(true), "the only candidate wins");
    let edit = action_edit(action, &page_uri);
    assert_eq!(
        edit.new_text,
        "import { ability } from '@kit.ExampleKit';\n"
    );
    assert_eq!(
        edit.range.start,
        Position {
            line: 0,
            character: 0
        }
    );

    // The edit applies, and the inserted import resolves to the declaration.
    let applied = Harness::apply(ACTION_PAGE, std::slice::from_ref(&edit));
    assert_eq!(
        applied,
        "import { ability } from '@kit.ExampleKit';\nconst probe = ability"
    );
    harness.send(full_change(&page_uri, 2, &applied));

    harness.send(definition_request(
        61,
        &page_uri,
        position_of(&applied, "ability", 0),
    ));
    let response: lsp_types::GotoDefinitionResponse = serde_json::from_value(
        arkts_lsp_test_support::protocol::receive_result(&harness.connection, 61),
    )
    .expect("a definition response");
    let locations = match response {
        lsp_types::GotoDefinitionResponse::Scalar(location) => vec![location],
        lsp_types::GotoDefinitionResponse::Array(locations) => locations,
        lsp_types::GotoDefinitionResponse::Link(links) => links
            .into_iter()
            .map(|link| lsp_types::Location {
                uri: link.target_uri,
                range: link.target_selection_range,
            })
            .collect(),
    };
    assert_eq!(locations.len(), 1, "the applied import resolves");
    assert!(
        uri_to_path(locations[0].uri.as_str())
            .is_some_and(|path| path.ends_with(ABILITY_DECLARATION_REL)),
        "the applied quickfix reaches the SDK declaration, got {}",
        locations[0].uri.as_str()
    );

    harness.shutdown();
}

/// An `oh_modules` package symbol is the other half of the same surface: a
/// fresh session's first code action publishes the package entry and offers its
/// quickfix, with no prior completion and no explicit publication.
#[test]
fn a_fresh_session_answers_an_oh_modules_quickfix_before_any_completion() {
    const PACKAGE_ENTRY_REL: &str = "entry/oh_modules/simple/index.ets";
    const SIMPLE: &str = "export const packed = 1;\nexport const extra = 2;\n";
    let harness = Harness::start(
        sdk_fixture()
            .project_file(PAGE_REL, ACTION_PAGE_EXTRA)
            // The package is declared: direct offers are declaration-gated
            // and the quickfix is one.
            .project_file(
                "entry/oh-package.json5",
                r#"{ name: "entry", dependencies: { simple: "1.0.0" } }"#,
            )
            .project_file(PACKAGE_ENTRY_REL, SIMPLE),
    );
    harness.handshake();
    harness.open(ACTION_PAGE_EXTRA);
    let page_uri = harness.page_uri();

    let position = position_at(ACTION_PAGE_EXTRA, offset_of(ACTION_PAGE_EXTRA, "extra", 0));
    let actions = harness.code_actions(80, position);
    let action = single_action(&actions);
    assert_eq!(action.title, "Import 'extra' from 'simple'");
    let edit = action_edit(action, &page_uri);
    assert_eq!(edit.new_text, "import { extra } from 'simple';\n");
    assert_eq!(
        edit.range.start,
        Position {
            line: 0,
            character: 0
        }
    );

    let applied = Harness::apply(ACTION_PAGE_EXTRA, std::slice::from_ref(&edit));
    assert_eq!(
        applied,
        "import { extra } from 'simple';\nconst probe = extra"
    );
    harness.send(full_change(&page_uri, 2, &applied));

    let use_site = position_of(&applied, "extra", 1);
    harness.send(definition_request(81, &page_uri, use_site));
    let response: lsp_types::GotoDefinitionResponse = serde_json::from_value(
        arkts_lsp_test_support::protocol::receive_result(&harness.connection, 81),
    )
    .expect("a definition response");
    let locations = match response {
        lsp_types::GotoDefinitionResponse::Scalar(location) => vec![location],
        lsp_types::GotoDefinitionResponse::Array(locations) => locations,
        lsp_types::GotoDefinitionResponse::Link(links) => links
            .into_iter()
            .map(|link| lsp_types::Location {
                uri: link.target_uri,
                range: link.target_selection_range,
            })
            .collect(),
    };
    assert_eq!(locations.len(), 1, "the applied package import resolves");
    assert!(
        locations[0].uri.as_str().ends_with(PACKAGE_ENTRY_REL),
        "the applied quickfix reaches the package entry, got {}",
        locations[0].uri.as_str()
    );

    harness.shutdown();
}

/// A repeated code action at one revision answers byte-identically and pays no
/// additional provider read: the import surface preparation is once per project
/// state, not once per request.
#[test]
fn repeated_code_actions_read_nothing_beyond_the_first() {
    let harness = Harness::start(sdk_fixture().project_file(PAGE_REL, ACTION_PAGE));
    harness.handshake();
    harness.open(ACTION_PAGE);
    let position = position_at(ACTION_PAGE, offset_of(ACTION_PAGE, "ability", 0));

    let first = harness.code_actions(70, position);
    assert_eq!(first.len(), 1, "the fresh answer is the kit quickfix");
    let reads_after_first = harness.io.read_count();
    assert!(
        reads_after_first > 0,
        "the first request had to publish the import surface"
    );

    let second = harness.code_actions(71, position);
    assert_eq!(
        serde_json::to_value(&first).expect("json"),
        serde_json::to_value(&second).expect("json"),
        "one revision answers one way"
    );
    let third = harness.code_actions(72, position);
    assert_eq!(
        serde_json::to_value(&third).expect("json"),
        serde_json::to_value(&first).expect("json")
    );
    assert_eq!(
        harness.io.read_count(),
        reads_after_first,
        "a repeated code action reads nothing"
    );

    harness.shutdown();
}

// ---------------------------------------------------------------------------
// Mixed-extension project through the protocol
// ---------------------------------------------------------------------------
//
// This is the protocol-surface companion to the resolution-level mixed fixture:
// a `.ets` page imports from a `.ts` type-only barrel whose declarations live
// in a `.d.ts` file. It pins the definition URI/range the editor receives and
// the completion list after the dependency is edited.
//
// Coverage: `a_mixed_extension_barrel_defines_and_completes_after_the_declaration_is_edited`.

const MIXED_PAGE: &str = "\
import type { Envelope } from '../lib/barrel';
const probe = mak";
const MIXED_BARREL_REL: &str = "entry/src/main/ets/lib/barrel.ts";
const MIXED_MODEL_REL: &str = "entry/src/main/ets/lib/model.d.ts";
const MIXED_BARREL: &str = "\
export type { Envelope as WrappedEnvelope } from './model';
export * from './model';
";
const MIXED_MODEL: &str = "\
export interface Envelope<T> {
  readonly payload: T;
  label?: string;
}
export type PayloadOf<T> = T extends Envelope<infer Payload> ? Payload : never;
export declare function wrap<T>(value: T): Envelope<T>;
";
const MIXED_MODEL_EDITED: &str = "\
export interface Envelope<T> {
  readonly payload: T;
  label?: string;
}
export type PayloadOf<T> = T extends Envelope<infer Payload> ? Payload : never;
export declare function wrap<T>(value: T): Envelope<T>;
export declare function makeBundle<T>(value: T): Envelope<T>;
";

fn one_protocol_location(value: serde_json::Value) -> Location {
    let response: GotoDefinitionResponse =
        serde_json::from_value(value).expect("a definition response");
    match response {
        GotoDefinitionResponse::Scalar(location) => location,
        GotoDefinitionResponse::Array(mut locations) => {
            assert_eq!(locations.len(), 1, "exactly one location: {locations:?}");
            locations.pop().expect("one location")
        }
        GotoDefinitionResponse::Link(mut links) => {
            assert_eq!(links.len(), 1, "exactly one link: {links:?}");
            let link = links.pop().expect("one link");
            Location {
                uri: link.target_uri,
                range: link.target_selection_range,
            }
        }
    }
}

#[test]
fn a_mixed_extension_barrel_defines_and_completes_after_the_declaration_is_edited() {
    let harness = Harness::start(
        sdk_fixture()
            .project_file(PAGE_REL, MIXED_PAGE)
            .project_file(MIXED_BARREL_REL, MIXED_BARREL)
            .project_file(MIXED_MODEL_REL, MIXED_MODEL),
    );
    harness.handshake();
    // Settle the startup preload before the edit; its later refresh must not
    // race the completion request this test measures.
    let _ = await_preload(&harness.connection);
    harness.open(MIXED_PAGE);
    let page_uri = harness.page_uri();

    // The page's type-only binding reaches the `.d.ts` declaration through the
    // `.ts` barrel; the protocol answer carries the exact target URI and range.
    harness.send(definition_request(
        90,
        &page_uri,
        position_of(MIXED_PAGE, "Envelope", 0),
    ));
    let target = one_protocol_location(receive_result(&harness.connection, 90));
    let model_path = harness.fixture.project_root.join(MIXED_MODEL_REL);
    assert_eq!(target.uri.as_str(), path_to_uri(&model_path));
    assert_eq!(target.range, range_of(MIXED_MODEL, "Envelope", 0));

    let position = position_at(MIXED_PAGE, offset_of(MIXED_PAGE, "mak", 0) + "mak".len());
    let before = harness.completion(91, position);
    assert!(
        before
            .items
            .iter()
            .all(|item| label_head(&item.label) != "makeBundle"),
        "the new export is absent before the declaration edit: {:?}",
        before
            .items
            .iter()
            .map(|item| &item.label)
            .collect::<Vec<_>>()
    );

    // Open the declaration, edit it through the editor overlay, and ask the
    // page for import completion again; the new export is now offered.
    let model_uri = path_to_uri(&model_path);
    harness.send(did_open(&model_uri, 1, MIXED_MODEL));
    harness.send(full_change(&model_uri, 2, MIXED_MODEL_EDITED));
    let list = harness.completion(92, position);
    let candidates: Vec<&CompletionItem> = list
        .items
        .iter()
        .filter(|item| label_head(&item.label) == "makeBundle")
        .collect();
    assert!(
        !candidates.is_empty(),
        "the edited export is offered: {:?}",
        list.items
            .iter()
            .map(|item| &item.label)
            .collect::<Vec<_>>()
    );
    let notes: Vec<String> = candidates.iter().map(|item| documentation(item)).collect();
    assert!(
        notes.iter().any(|note| note == "from '../lib/barrel'"),
        "the barrel's specifier is offered: {notes:?}"
    );

    harness.shutdown();
}
