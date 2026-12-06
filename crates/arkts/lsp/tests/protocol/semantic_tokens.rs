//! Protocol contract for the semantic-token requests.
//!
//! The requests are driven over a real in-memory LSP connection and every
//! assertion is on the JSON the server sent, decoded back through the legend
//! the `initialize` answer advertises. Coverage:
//!
//! * the capability advertises `full`, `full/delta` and `range`, with the
//!   legend the encoder's single source of truth
//!   (`features::semantic_tokens::legend`);
//! * `range` answers exactly the full answer's tokens that intersect the
//!   requested span, whole, with UTF-16 and multi-line boundaries;
//! * a delta applied to the previous wire data reproduces the new full answer
//!   for insertion, deletion and reclassification, and an unknown or expired
//!   result id falls back to full;
//! * close/reload drop the session's delta base, so the next delta is a full
//!   answer;
//! * the in-file matrix — a name declared in both TypeScript spaces, a member
//!   declaration/position, a class method — over the fixture project;
//! * an import binding that resolves across files, and an import that does
//!   not (both through the fixture's `helpers` module);
//! * an ambient **SDK symbol** and an **ArkUI component** over an SDK
//!   declaration fixture;
//! * incremental change: a `didChange` is visible to the next request, the
//!   tokens follow the new text, and the `resultId` changes with it;
//! * malformed source answers a bounded, non-error token set;
//! * the legend matches the data strictly: every emitted type index and every
//!   modifier bit is inside the advertised legend.

use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp::features::semantic_tokens::legend;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::coords::{offset_of, offset_of_any, position_at};
use arkts_lsp_test_support::fixtures::copy_dir;
use arkts_lsp_test_support::protocol::{
    INITIALIZE_ID, did_change, did_close, initialize_request, initialized, receive_response,
    request, send_did_open, shutdown_session, spawn_server_with_io, uri,
};
use arkts_lsp_test_support::sdk_fixture::SdkFixture;
use lsp_server::Connection;
use lsp_types::{
    SemanticToken, SemanticTokenModifier, SemanticTokenType, SemanticTokensDeltaParams,
    SemanticTokensEdit, SemanticTokensFullDeltaResult, SemanticTokensFullOptions,
    SemanticTokensParams, SemanticTokensRangeParams, SemanticTokensRangeResult,
    SemanticTokensResult, SemanticTokensServerCapabilities, TextDocumentContentChangeEvent,
    TextDocumentIdentifier,
};

/// One decoded token in absolute coordinates.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Token {
    line: u32,
    start: u32,
    end: u32,
    token_type: SemanticTokenType,
    modifiers: Vec<SemanticTokenModifier>,
}

/// Decode the wire form through the legend the client was told, asserting
/// strictness on the way: an out-of-range type index or modifier bit is a
/// failure, not a silently dropped colour.
fn decode(result: &SemanticTokensResult, legend: &lsp_types::SemanticTokensLegend) -> Vec<Token> {
    let SemanticTokensResult::Tokens(tokens) = result else {
        panic!("the full request answers the Tokens form");
    };
    let mut line = 0u32;
    let mut start = 0u32;
    tokens
        .data
        .iter()
        .map(|token| {
            assert!(
                (token.token_type as usize) < legend.token_types.len(),
                "token type {} escapes the advertised legend",
                token.token_type
            );
            assert!(
                token.token_modifiers_bitset < (1 << legend.token_modifiers.len()),
                "modifier bitset {} escapes the advertised legend",
                token.token_modifiers_bitset
            );
            line += token.delta_line;
            start = if token.delta_line == 0 {
                start + token.delta_start
            } else {
                token.delta_start
            };
            let modifiers = legend
                .token_modifiers
                .iter()
                .enumerate()
                .filter(|(index, _)| token.token_modifiers_bitset & (1 << index) != 0)
                .map(|(_, modifier)| modifier.clone())
                .collect();
            Token {
                line,
                start,
                end: start + token.length,
                token_type: legend.token_types[token.token_type as usize].clone(),
                modifiers,
            }
        })
        .collect()
}

/// The token whose span is exactly the `occurrence`-th whole-word `needle`.
fn at<'a>(tokens: &'a [Token], source: &str, needle: &str, occurrence: usize) -> &'a Token {
    let start = offset_of(source, needle, occurrence);
    let position = position_at(source, start);
    let end = position_at(source, start + needle.len());
    tokens
        .iter()
        .find(|token| {
            token.line == position.line
                && token.start == position.character
                && token.end == end.character
        })
        .unwrap_or_else(|| panic!("no token at `{needle}` #{occurrence}; tokens: {tokens:?}"))
}

// ------------------------------------------------------------- project fixture

fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/lsp/n6-import/project")
}

/// A memory-connection server over the on-disk fixture project.
fn start_project_server() -> (
    tempfile::TempDir,
    Connection,
    JoinHandle<anyhow::Result<()>>,
) {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().join("project");
    copy_dir(&fixture_project(), &root);
    let config = ServerConfig::new(root, temp.path().join("sdk"), temp.path().join("cache"));
    let (server, client) = lsp_server::Connection::memory();
    let handle = std::thread::spawn(move || arkts_lsp::server::run_connection(server, config));
    (temp, client, handle)
}

fn entry_path(temp: &tempfile::TempDir) -> PathBuf {
    temp.path()
        .join("project/entry/src/main/ets/pages/Index.ets")
}

/// `initialize` + `initialized`, returning the advertised legend. The
/// capability contract is asserted here, once, for every test in the file.
fn handshake(connection: &Connection, root: &Path) -> lsp_types::SemanticTokensLegend {
    connection.sender.send(initialize_request(root)).unwrap();
    let response = receive_response(connection, INITIALIZE_ID);
    let result: lsp_types::InitializeResult =
        serde_json::from_value(response.response_result.unwrap()).unwrap();
    let provider = result
        .capabilities
        .semantic_tokens_provider
        .expect("semantic tokens are advertised");
    let SemanticTokensServerCapabilities::SemanticTokensOptions(options) = provider else {
        panic!("the plain options form is advertised");
    };
    assert_eq!(
        options.full,
        Some(SemanticTokensFullOptions::Delta { delta: Some(true) }),
        "the full form is advertised with its delta refinement"
    );
    assert_eq!(
        options.range,
        Some(true),
        "range is implemented and advertised"
    );
    assert_eq!(
        options.legend,
        legend(),
        "the advertised legend is the encoder's single source of truth"
    );
    connection.sender.send(initialized()).unwrap();
    options.legend
}

/// Send one `full` request and decode the answer through `legend`.
fn full(
    connection: &Connection,
    id: i32,
    document_uri: &str,
    legend: &lsp_types::SemanticTokensLegend,
) -> (Vec<Token>, Option<String>) {
    let result = serialized_full(connection, id, document_uri);
    let decoded = decode(&result, legend);
    let result_id = match &result {
        SemanticTokensResult::Tokens(tokens) => tokens.result_id.clone(),
        SemanticTokensResult::Partial(_) => None,
    };
    (decoded, result_id)
}

fn serialized_full(connection: &Connection, id: i32, document_uri: &str) -> SemanticTokensResult {
    connection
        .sender
        .send(request(
            id,
            "textDocument/semanticTokens/full",
            SemanticTokensParams {
                text_document: TextDocumentIdentifier {
                    uri: uri(document_uri),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        ))
        .unwrap();
    let response = receive_response(connection, id);
    assert!(
        response.response_result.is_ok(),
        "a full request must answer data, not an error: {:?}",
        response.response_result
    );
    serde_json::from_value(response.response_result.unwrap())
        .expect("the answer is a semantic tokens result")
}

// ---------------------------------------------------------------------------
// The in-file matrix, the cross-file import and the incremental change
// ---------------------------------------------------------------------------

const SOURCE: &str = concat!(
    "import { anchor as renamed } from './helpers';\n",
    "interface Shape { w: number }\n",
    "const Shape = 1;\n",
    "class Keeper {\n",
    "  kept: number = 0\n",
    "  keep(): number { return this.kept; }\n",
    "}\n",
    "let typed: Shape;\n",
    "const valued = Shape;\n",
    "const probe = renamed;\n",
);

#[test]
fn full_request_answers_the_in_file_matrix_and_the_import_alias() {
    let (temp, connection, handle) = start_project_server();
    let root = temp.path().join("project");
    let legend = handshake(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    send_did_open(&connection, &entry_path(&temp), SOURCE);

    let (tokens, result_id) = full(&connection, 10, &document_uri, &legend);
    assert!(!tokens.is_empty(), "the document has tokens");
    // A resultId is part of the first delivery.
    assert!(
        result_id.as_deref().is_some_and(|id| id.len() == 32),
        "{result_id:?}"
    );

    // The same spelling in both spaces: the interface declaration and the
    // const declaration, then the type use and the value use.
    assert_eq!(
        at(&tokens, SOURCE, "Shape", 0).token_type,
        SemanticTokenType::INTERFACE
    );
    assert_eq!(
        at(&tokens, SOURCE, "Shape", 1).token_type,
        SemanticTokenType::VARIABLE
    );
    assert_eq!(
        at(&tokens, SOURCE, "Shape", 2).token_type,
        SemanticTokenType::INTERFACE,
        "`let typed: Shape` is a type occurrence"
    );
    assert_eq!(
        at(&tokens, SOURCE, "Shape", 3).token_type,
        SemanticTokenType::VARIABLE,
        "`const valued = Shape` is a value occurrence"
    );

    // A member declaration, a member position, and a method.
    assert_eq!(
        at(&tokens, SOURCE, "kept", 0).token_type,
        SemanticTokenType::PROPERTY
    );
    assert_eq!(
        at(&tokens, SOURCE, "kept", 1).token_type,
        SemanticTokenType::PROPERTY
    );
    assert_eq!(
        at(&tokens, SOURCE, "keep", 0).token_type,
        SemanticTokenType::METHOD
    );

    // The aliased import binding and its use resolve to the exported
    // `anchor` const in `helpers.ets` — one colour for the alias and its use,
    // never the import statement.
    assert_eq!(
        at(&tokens, SOURCE, "renamed", 0).token_type,
        SemanticTokenType::VARIABLE
    );
    assert_eq!(
        at(&tokens, SOURCE, "renamed", 1).token_type,
        SemanticTokenType::VARIABLE
    );

    // Repeated requests are byte-identical, and the resultId repeats with
    // the text.
    let (again, again_id) = full(&connection, 11, &document_uri, &legend);
    assert_eq!(again, tokens);
    assert_eq!(again_id, result_id);

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn an_object_key_named_like_an_import_is_not_coloured() {
    let (temp, connection, handle) = start_project_server();
    let root = temp.path().join("project");
    let legend = handshake(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    let source = concat!(
        "import { anchor as renamed } from './helpers';\n",
        "const obj = { renamed: 1 };\n",
        "const used = renamed;\n",
    );
    send_did_open(&connection, &entry_path(&temp), source);

    let (tokens, _) = full(&connection, 35, &document_uri, &legend);
    // The alias itself and its use are the import binding's identity; the
    // object-literal key that merely spells the same word is not a read of
    // the binding and stays uncoloured (`R0-MEMBER-OCCURRENCE-SCOPE`).
    assert_eq!(
        at(&tokens, source, "renamed", 0).token_type,
        SemanticTokenType::VARIABLE
    );
    assert_eq!(
        at(&tokens, source, "renamed", 2).token_type,
        SemanticTokenType::VARIABLE
    );
    let key = position_at(source, offset_of(source, "renamed", 1));
    assert!(
        !tokens
            .iter()
            .any(|token| token.line == key.line && token.start == key.character),
        "the object key must not be coloured: {tokens:?}"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn an_incremental_change_is_visible_to_the_next_request() {
    let (temp, connection, handle) = start_project_server();
    let root = temp.path().join("project");
    let legend = handshake(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    send_did_open(
        &connection,
        &entry_path(&temp),
        "const alpha = 1;\nconst beta = alpha;\n",
    );

    let (before, before_id) = full(&connection, 20, &document_uri, &legend);
    let alpha = at(
        &before,
        "const alpha = 1;\nconst beta = alpha;\n",
        "alpha",
        0,
    );
    assert_eq!(alpha.token_type, SemanticTokenType::VARIABLE);

    // The replacement is one full-content change (`range: None`), the shape
    // every incremental client may send.
    connection
        .sender
        .send(did_change(
            &document_uri,
            2,
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "const gamma = 1;\nconst delta = gamma;\n".to_string(),
            }],
        ))
        .unwrap();

    let source = "const gamma = 1;\nconst delta = gamma;\n";
    let (after, after_id) = full(&connection, 21, &document_uri, &legend);
    assert_eq!(
        at(&after, source, "gamma", 0).token_type,
        SemanticTokenType::VARIABLE
    );
    assert_ne!(before_id, after_id, "the resultId follows the text");
    assert!(
        !after
            .iter()
            .any(|token| token.start == 0 && token.line == 0 && token.end == 5),
        "the old `alpha` token is gone: {after:?}"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn malformed_source_answers_a_bounded_non_error_result() {
    let (temp, connection, handle) = start_project_server();
    let root = temp.path().join("project");
    let legend = handshake(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    let malformed = "interface Broken { let ;;;\nclass { m( { return this. ;\nconst = ;\n";
    send_did_open(&connection, &entry_path(&temp), malformed);

    let (tokens, _) = full(&connection, 30, &document_uri, &legend);
    for token in &tokens {
        assert!(
            (token.start as usize)
                < malformed
                    .lines()
                    .nth(token.line as usize)
                    .map_or(0, str::len),
            "token {token:?} escapes its line"
        );
    }

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn a_configuration_document_answers_no_tokens() {
    let (temp, connection, handle) = start_project_server();
    let root = temp.path().join("project");
    handshake(&connection, &root);
    // The same server serves the JSON5 family and VS Code asks for semantic
    // tokens on every document its selector matches, so a configuration
    // document must answer an explicit empty set, never ArkTS tokens derived
    // from JSON text.
    let json5 = temp.path().join("project/entry/src/main/module.json5");
    send_did_open(&connection, &json5, "{\n  \"name\": \"entry\"\n}\n");
    let result = serialized_full(&connection, 36, &path_to_uri(&json5));
    let SemanticTokensResult::Tokens(tokens) = result else {
        panic!("the full request answers the Tokens form");
    };
    assert!(
        tokens.data.is_empty(),
        "no tokens for a configuration document"
    );
    assert_eq!(tokens.result_id, None);

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

// ---------------------------------------------------------------------------
// SDK symbol and ArkUI component over a declaration fixture
// ---------------------------------------------------------------------------

/// `component/text.d.ts`: the ArkUI `Text` component plus the attribute class
/// its chain members come from, so `TextAttribute` is an ambient SDK name.
const TEXT_DECLARATION: &str = "declare const Text: TextInterface;\n\
     declare interface TextInterface {\n\
     \x20 (content?: string): TextAttribute;\n\
     }\n\
     declare class TextAttribute {\n\
     \x20 fontSize(value: number): TextAttribute;\n\
     }\n";

/// `component/column.d.ts`: the second ambient component.
const COLUMN_DECLARATION: &str = "declare const Column: ColumnInterface;\n\
     declare interface ColumnInterface {\n\
     \x20 (): ColumnAttribute;\n\
     }\n\
     declare class ColumnAttribute {\n\
     \x20 width(value: number): ColumnAttribute;\n\
     }\n";

/// An `.ets` page that names the ambient SDK type and contains an ArkUI
/// component call with a trailing body.
const SDK_PAGE: &str = concat!(
    "@Entry\n",
    "@Component\n",
    "struct Index {\n",
    "  build() {\n",
    "    Column() {\n",
    "      Text('x').fontSize(12)\n",
    "    }\n",
    "  }\n",
    "}\n",
    "let attribute: TextAttribute;\n",
);

#[test]
fn sdk_symbols_and_arkui_components_are_coloured_by_identity() {
    let fixture = SdkFixture::new()
        .sdk_file("openharmony/ets/component/text.d.ts", TEXT_DECLARATION)
        .sdk_file("openharmony/ets/component/column.d.ts", COLUMN_DECLARATION);
    let materialized = fixture.materialize().expect("the fixture materializes");
    let io = materialized.mem_io();
    let config = ServerConfig::new(
        materialized.project_root.clone(),
        materialized.sdk_root.clone(),
        materialized.cache_root.clone(),
    );
    let (connection, handle) = spawn_server_with_io(config, io);
    let legend = handshake(&connection, &materialized.project_root);
    let page = materialized.page_path();
    send_did_open(&connection, &page, SDK_PAGE);
    let page_uri = path_to_uri(&page);

    let (tokens, _) = full(&connection, 40, &page_uri, &legend);

    // The ambient SDK class: coloured `class` with `defaultLibrary`, which is
    // what distinguishes an SDK declaration from a project one.
    let attribute = at(&tokens, SDK_PAGE, "TextAttribute", 0);
    assert_eq!(attribute.token_type, SemanticTokenType::CLASS);
    assert!(
        attribute
            .modifiers
            .contains(&SemanticTokenModifier::DEFAULT_LIBRARY),
        "an SDK declaration carries defaultLibrary: {attribute:?}"
    );

    // The ArkUI component callee of a trailing-body call.
    assert_eq!(
        at(&tokens, SDK_PAGE, "Column", 0).token_type,
        SemanticTokenType::CLASS,
        "an ArkUI component is a class"
    );

    // The attribute chain member is a member position.
    assert_eq!(
        at(&tokens, SDK_PAGE, "fontSize", 0).token_type,
        SemanticTokenType::PROPERTY
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

// ---------------------------------------------------------------------------
// JSDoc inline links over the protocol
// ---------------------------------------------------------------------------

/// The token that *starts* at byte `offset` of `source`, or `None` when nothing
/// is coloured there. A `module:symbol` target is two tokens (the specifier and
/// the symbol), so the assertions need a position lookup and not only [`at`].
fn token_starting_at<'a>(tokens: &'a [Token], source: &str, offset: usize) -> Option<&'a Token> {
    let position = position_at(source, offset);
    tokens
        .iter()
        .find(|token| token.line == position.line && token.start == position.character)
}

/// The module specifier both documents spell.
const MODULE_PART: &str = "./@ohos.uri";

/// `@ohos.uri.d.ts`: the shape every real `@ohos.*` declaration has — a
/// namespace published through `export default` — with links of its own.
const URI_DECLARATION: &str = "\
/**
 * Uniform Resource Identifier.
 * {@link ./@ohos.uri:uri} is this namespace.
 */
declare namespace uri {
  /**
   * The parsed URI.
   * {@link URI.toString} is this member.
   */
  interface URI {
    toString(): string;
  }
}
export default uri;
";

/// A page whose comments link into the loaded SDK declaration and into itself,
/// and spell a URL and an unresolved target beside them.
const LINK_PAGE: &str = "\
/**
 * {@link ./@ohos.uri:uri} is the SDK namespace, {@link localName} this file's
 * own constant, {@link https://example.com/x|docs} a URL and
 * {@link ./@ohos.missing:thing} nothing at all.
 */
export const localName = 1;
";

#[test]
fn jsdoc_inline_links_are_coloured_over_the_protocol() {
    let fixture = SdkFixture::new().sdk_file("openharmony/ets/api/@ohos.uri.d.ts", URI_DECLARATION);
    let materialized = fixture.materialize().expect("the fixture materializes");
    let io = materialized.mem_io();
    let config = ServerConfig::new(
        materialized.project_root.clone(),
        materialized.sdk_root.clone(),
        materialized.cache_root.clone(),
    );
    let (connection, handle) = spawn_server_with_io(config, io);
    let legend = handshake(&connection, &materialized.project_root);
    let page = materialized.page_path();
    send_did_open(&connection, &page, LINK_PAGE);
    let page_uri = path_to_uri(&page);

    let (tokens, result_id) = full(&connection, 50, &page_uri, &legend);
    assert!(result_id.as_deref().is_some_and(|id| id.len() == 32));

    // The resolved `module:symbol` target: the specifier is a namespace and the
    // symbol is the SDK namespace declaration, both marked `defaultLibrary`.
    let module_start = offset_of_any(LINK_PAGE, "./@ohos.uri:uri", 0);
    let module_token =
        token_starting_at(&tokens, LINK_PAGE, module_start).expect("the module part is coloured");
    assert_eq!(module_token.token_type, SemanticTokenType::NAMESPACE);
    assert_eq!(
        module_token.end - module_token.start,
        MODULE_PART.len() as u32
    );
    assert!(
        module_token
            .modifiers
            .contains(&SemanticTokenModifier::DEFAULT_LIBRARY)
    );
    let symbol = token_starting_at(&tokens, LINK_PAGE, module_start + MODULE_PART.len() + 1)
        .expect("the symbol part is coloured");
    assert_eq!(symbol.token_type, SemanticTokenType::NAMESPACE);
    assert!(
        symbol
            .modifiers
            .contains(&SemanticTokenModifier::DEFAULT_LIBRARY)
    );

    // A link to this file's own constant is a project token; the URL, its
    // label and the unresolved target carry nothing.
    assert_eq!(
        at(&tokens, LINK_PAGE, "localName", 0).token_type,
        SemanticTokenType::VARIABLE
    );
    for (needle, occurrence) in [("https", 0), ("docs", 0), ("missing", 0), ("thing", 0)] {
        assert!(
            token_starting_at(&tokens, LINK_PAGE, offset_of(LINK_PAGE, needle, occurrence))
                .is_none(),
            "`{needle}` #{occurrence} must not be coloured"
        );
    }
    // Repeated requests are byte-identical: the shared index is reused.
    let (again, again_id) = full(&connection, 51, &page_uri, &legend);
    assert_eq!(again, tokens);
    assert_eq!(again_id, result_id);

    // The loaded SDK declaration document answers its own comments' links.
    let declaration = materialized.sdk_path("openharmony/ets/api/@ohos.uri.d.ts");
    send_did_open(&connection, &declaration, URI_DECLARATION);
    let (declaration_tokens, _) = full(&connection, 52, &path_to_uri(&declaration), &legend);
    let member = at(&declaration_tokens, URI_DECLARATION, "URI.toString", 0);
    assert_eq!(member.token_type, SemanticTokenType::FUNCTION);
    assert!(
        member
            .modifiers
            .contains(&SemanticTokenModifier::DEFAULT_LIBRARY),
        "an SDK link target keeps the SDK marker: {member:?}"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

// ---------------------------------------------------------------------------
// Range and full/delta
// ---------------------------------------------------------------------------

const RANGE_SOURCE: &str = concat!(
    "const alpha = 1;\n",
    "const smile = \"\u{1F600}\";\n",
    "interface Shape { w: number }\n",
    "const beta: Shape = { w: 1 };\n",
);

/// Send one `range` request and decode its answer through `legend`.
fn range(
    connection: &Connection,
    id: i32,
    document_uri: &str,
    range: lsp_types::Range,
    legend: &lsp_types::SemanticTokensLegend,
) -> Vec<Token> {
    connection
        .sender
        .send(request(
            id,
            "textDocument/semanticTokens/range",
            SemanticTokensRangeParams {
                text_document: TextDocumentIdentifier {
                    uri: uri(document_uri),
                },
                range,
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        ))
        .unwrap();
    let response = receive_response(connection, id);
    let result: Option<SemanticTokensRangeResult> =
        serde_json::from_value(response.response_result.expect("a range answer")).unwrap();
    match result.expect("the source document is answerable") {
        SemanticTokensRangeResult::Tokens(tokens) => {
            assert_eq!(tokens.result_id, None, "a range answer promises no delta");
            decode(&SemanticTokensResult::Tokens(tokens), legend)
        }
        SemanticTokensRangeResult::Partial(_) => panic!("a range answer is complete"),
    }
}

/// Send one `full/delta` request and decode its answer.
fn delta_answer(
    connection: &Connection,
    id: i32,
    document_uri: &str,
    previous_result_id: &str,
) -> SemanticTokensFullDeltaResult {
    connection
        .sender
        .send(request(
            id,
            "textDocument/semanticTokens/full/delta",
            SemanticTokensDeltaParams {
                text_document: TextDocumentIdentifier {
                    uri: uri(document_uri),
                },
                previous_result_id: previous_result_id.to_string(),
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            },
        ))
        .unwrap();
    let response = receive_response(connection, id);
    serde_json::from_value(response.response_result.expect("a delta answer")).unwrap()
}

/// Flatten wire data the way a client applies edits: five integers per token.
fn flat(data: &[SemanticToken]) -> Vec<u32> {
    data.iter()
        .flat_map(|token| {
            [
                token.delta_line,
                token.delta_start,
                token.length,
                token.token_type,
                token.token_modifiers_bitset,
            ]
        })
        .collect()
}

/// Apply the server's edits to the previous wire data, back to front as the
/// specification prescribes, and return the resulting flat array.
fn apply_semantic_edits(previous: &[SemanticToken], edits: &[SemanticTokensEdit]) -> Vec<u32> {
    let mut data = flat(previous);
    for edit in edits.iter().rev() {
        let start = edit.start as usize;
        let deleted = edit.delete_count as usize;
        let inserted = edit.data.as_deref().map_or_else(Vec::new, flat);
        data.splice(start..start + deleted, inserted);
    }
    data
}

/// Whether a decoded token intersects an LSP range, using the protocol's
/// half-open UTF-16 coordinates. This is the rule the range answer must obey.
fn intersects(range: &lsp_types::Range, token: &Token) -> bool {
    let after_start = token.line > range.start.line
        || (token.line == range.start.line && token.end > range.start.character);
    let before_end = token.line < range.end.line
        || (token.line == range.end.line && token.start < range.end.character);
    after_start && before_end && range.start != range.end
}

#[test]
fn a_range_answers_the_full_tokens_that_intersect_it_whole() {
    let (temp, connection, handle) = start_project_server();
    let root = temp.path().join("project");
    let legend = handshake(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    send_did_open(&connection, &entry_path(&temp), RANGE_SOURCE);

    let (full_tokens, _) = full(&connection, 40, &document_uri, &legend);

    // A multi-line span whose end cuts through `Shape`: the token is answered
    // whole, never clipped, and both lines contribute.
    let cut = lsp_types::Range {
        start: lsp_types::Position::new(1, 0),
        end: lsp_types::Position::new(2, 12),
    };
    let ranged = range(&connection, 41, &document_uri, cut, &legend);
    let expected: Vec<Token> = full_tokens
        .iter()
        .filter(|token| intersects(&cut, token))
        .cloned()
        .collect();
    assert_eq!(
        ranged, expected,
        "a range answers exactly the intersecting full tokens"
    );
    assert!(
        ranged
            .iter()
            .any(|token| token.line == 2 && token.start == 10 && token.end == 15),
        "the `Shape` token is whole even though the range ends inside it"
    );

    // An empty range answers nothing, and an empty file region answers nothing.
    let empty = lsp_types::Range {
        start: lsp_types::Position::new(1, 7),
        end: lsp_types::Position::new(1, 7),
    };
    assert!(range(&connection, 42, &document_uri, empty, &legend).is_empty());

    // The whole file is the full answer.
    let whole = lsp_types::Range {
        start: lsp_types::Position::new(0, 0),
        end: lsp_types::Position::new(4, 0),
    };
    assert_eq!(
        range(&connection, 43, &document_uri, whole, &legend),
        full_tokens
    );

    // A position inside the emoji's UTF-16 surrogate pair is not a position
    // the text contains: the strict mapping refuses it and answers nothing.
    let inside_emoji = lsp_types::Range {
        start: lsp_types::Position::new(1, 16),
        end: lsp_types::Position::new(1, 18),
    };
    assert!(
        range(&connection, 44, &document_uri, inside_emoji, &legend).is_empty(),
        "an unmappable UTF-16 position is refused, never rounded"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

/// The delta path over a real session: an insertion, a deletion and a
/// reclassification each yield edits whose application is byte-for-byte the new
/// full answer. An unknown id, a complete rewrite and a line-inserting edit
/// (which moves every later token's absolute line) answer the full form.
#[test]
fn a_delta_applies_to_the_previous_answer_and_falls_back_to_full() {
    let (temp, connection, handle) = start_project_server();
    let root = temp.path().join("project");
    let legend = handshake(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    let first = "const alpha = 1;\nconst beta = alpha;\n";
    send_did_open(&connection, &entry_path(&temp), first);

    let (_, previous_id) = full(&connection, 60, &document_uri, &legend);
    let previous_id = previous_id.expect("a full answer has an id");
    let previous_data = match serialized_full(&connection, 61, &document_uri) {
        SemanticTokensResult::Tokens(tokens) => tokens.data,
        SemanticTokensResult::Partial(_) => panic!("a full answer is complete"),
    };

    // Insertion on an existing line: the appended declarations grow the line,
    // so the earlier tokens keep their absolute positions and the delta is
    // small.
    let inserted = "const alpha = 1;\nconst beta = alpha; const gamma = beta;\n";
    connection
        .sender
        .send(did_change(
            &document_uri,
            2,
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: inserted.to_string(),
            }],
        ))
        .unwrap();
    let (inserted_tokens, inserted_id) = full(&connection, 62, &document_uri, &legend);
    let inserted_data = match serialized_full(&connection, 63, &document_uri) {
        SemanticTokensResult::Tokens(tokens) => tokens.data,
        SemanticTokensResult::Partial(_) => panic!("a full answer is complete"),
    };
    let response = delta_answer(&connection, 64, &document_uri, &previous_id);
    let SemanticTokensFullDeltaResult::TokensDelta(delta) = response else {
        panic!("the insertion has a valid delta base");
    };
    assert_eq!(
        delta.result_id.as_deref(),
        inserted_id.as_deref(),
        "a delta answer carries the new result id"
    );
    assert_eq!(
        apply_semantic_edits(&previous_data, &delta.edits),
        flat(&inserted_data),
        "applying the edits reproduces the new full answer byte for byte"
    );
    assert!(
        inserted_tokens
            .iter()
            .any(|token| token.line == 1 && token.start == 26),
        "the appended declaration is coloured"
    );

    // Deletion of the appended tokens, against the previous delta's id.
    connection
        .sender
        .send(did_change(
            &document_uri,
            3,
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: first.to_string(),
            }],
        ))
        .unwrap();
    let (_, deleted_id) = full(&connection, 65, &document_uri, &legend);
    let deleted_data = match serialized_full(&connection, 66, &document_uri) {
        SemanticTokensResult::Tokens(tokens) => tokens.data,
        SemanticTokensResult::Partial(_) => panic!("a full answer is complete"),
    };
    let response = delta_answer(
        &connection,
        67,
        &document_uri,
        inserted_id.as_deref().expect("an inserted id"),
    );
    let SemanticTokensFullDeltaResult::TokensDelta(delta) = response else {
        panic!("the deletion has a valid delta base");
    };
    assert_eq!(
        apply_semantic_edits(&inserted_data, &delta.edits),
        flat(&deleted_data)
    );
    assert_eq!(delta.result_id, deleted_id);

    // Reclassification in place: the same line count keeps the earlier token
    // absolute and only the changed declaration's region is rewritten.
    connection
        .sender
        .send(did_change(
            &document_uri,
            4,
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "const alpha = 1;\ninterface beta { w: number }\n".to_string(),
            }],
        ))
        .unwrap();
    let (reclassified, reclassified_id) = full(&connection, 68, &document_uri, &legend);
    let reclassified_data = match serialized_full(&connection, 69, &document_uri) {
        SemanticTokensResult::Tokens(tokens) => tokens.data,
        SemanticTokensResult::Partial(_) => panic!("a full answer is complete"),
    };
    let response = delta_answer(
        &connection,
        70,
        &document_uri,
        deleted_id.as_deref().expect("a deleted id"),
    );
    let SemanticTokensFullDeltaResult::TokensDelta(delta) = response else {
        panic!("the reclassification has a valid delta base");
    };
    assert_eq!(
        apply_semantic_edits(&deleted_data, &delta.edits),
        flat(&reclassified_data)
    );
    assert_eq!(delta.result_id, reclassified_id);
    assert!(
        reclassified
            .iter()
            .any(|token| token.token_type == SemanticTokenType::INTERFACE),
        "the reclassified declaration is an interface token"
    );

    // An unknown or expired id is a legal miss: answer the full form.
    let response = delta_answer(&connection, 71, &document_uri, "no-such-result-id");
    match response {
        SemanticTokensFullDeltaResult::Tokens(tokens) => {
            assert_eq!(flat(&tokens.data), flat(&reclassified_data));
            assert!(tokens.result_id.is_some(), "the full answer has an id");
        }
        SemanticTokensFullDeltaResult::TokensDelta(_)
        | SemanticTokensFullDeltaResult::PartialTokensDelta { .. } => {
            panic!("an unknown result id must fall back to full")
        }
    }

    // Inserting a whole new line moves every later token's absolute line, so
    // the absolute-token diff has no common suffix and the edit is not smaller
    // than full: the legal answer is the full form.
    connection
        .sender
        .send(did_change(
            &document_uri,
            5,
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "const prefix = 0;\nconst alpha = 1;\ninterface beta { w: number }\n"
                    .to_string(),
            }],
        ))
        .unwrap();
    let response = delta_answer(
        &connection,
        72,
        &document_uri,
        reclassified_id.as_deref().expect("a reclassified id"),
    );
    assert!(
        matches!(response, SemanticTokensFullDeltaResult::Tokens(_)),
        "a line-shifting edit is no smaller than full"
    );

    // A complete rewrite is also not smaller: fallback again.
    connection
        .sender
        .send(did_change(
            &document_uri,
            6,
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: "let zzz = 1;\n".to_string(),
            }],
        ))
        .unwrap();
    let response = delta_answer(
        &connection,
        73,
        &document_uri,
        reclassified_id.as_deref().expect("a reclassified id"),
    );
    assert!(
        matches!(response, SemanticTokensFullDeltaResult::Tokens(_)),
        "a delta with no size benefit answers full"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

/// A close ends the document's lineage: the next delta against the overlay's
/// result id is answered full, not as edits from a cache entry the session
/// should have dropped.
#[test]
fn closing_a_document_drops_its_delta_base() {
    let (temp, connection, handle) = start_project_server();
    let root = temp.path().join("project");
    let legend = handshake(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    send_did_open(
        &connection,
        &entry_path(&temp),
        "const overlay = 1;\nconst other = overlay;\n",
    );
    let (_, overlay_id) = full(&connection, 80, &document_uri, &legend);
    let overlay_id = overlay_id.expect("a full answer has an id");

    connection.sender.send(did_close(&document_uri)).unwrap();
    // The closed file falls back to the published fixture input, so the answer
    // still exists; what changed is that the overlay's id is no longer a base.
    let response = delta_answer(&connection, 81, &document_uri, &overlay_id);
    assert!(
        matches!(response, SemanticTokensFullDeltaResult::Tokens(_)),
        "a closed document's cached base is gone: {response:?}"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

/// A reload invalidates every cached answer: the project and SDK generation the
/// answers were computed over were replaced.
#[test]
fn a_reload_drops_every_delta_base() {
    let (temp, connection, handle) = start_project_server();
    let root = temp.path().join("project");
    let legend = handshake(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    send_did_open(
        &connection,
        &entry_path(&temp),
        "const alpha = 1;\nconst beta = alpha;\n",
    );
    let (_, id) = full(&connection, 82, &document_uri, &legend);
    let id = id.expect("a full answer has an id");

    connection
        .sender
        .send(request(83, "arkts/reloadProject", serde_json::Value::Null))
        .unwrap();
    receive_response(&connection, 83);

    let response = delta_answer(&connection, 84, &document_uri, &id);
    assert!(
        matches!(response, SemanticTokensFullDeltaResult::Tokens(_)),
        "a reload drops every cached delta base: {response:?}"
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

/// A large file exercises the same range and delta rules at scale: the range
/// answer is a bounded subset of the full answer, and a one-declaration edit
/// still produces a small, applicable delta.
#[test]
fn range_and_delta_hold_over_a_large_file() {
    let (temp, connection, handle) = start_project_server();
    let root = temp.path().join("project");
    let legend = handshake(&connection, &root);
    let document_uri = path_to_uri(&entry_path(&temp));
    let mut source = String::new();
    for index in 0..120 {
        source.push_str(&format!(
            "interface Shape{index} {{ w: number }}\nconst value{index}: Shape{index} = {{ w: {index} }};\n"
        ));
    }
    send_did_open(&connection, &entry_path(&temp), &source);

    let (full_tokens, id) = full(&connection, 85, &document_uri, &legend);
    let id = id.expect("a full answer has an id");
    assert!(full_tokens.len() > 400, "the large file is really coloured");

    let cut = lsp_types::Range {
        start: lsp_types::Position::new(20, 0),
        end: lsp_types::Position::new(26, 4),
    };
    let ranged = range(&connection, 86, &document_uri, cut, &legend);
    let expected: Vec<Token> = full_tokens
        .iter()
        .filter(|token| intersects(&cut, token))
        .cloned()
        .collect();
    assert_eq!(ranged, expected);
    assert!(
        ranged.len() < full_tokens.len(),
        "the range answer is a subset of the full answer"
    );
    let previous_data = match serialized_full(&connection, 87, &document_uri) {
        SemanticTokensResult::Tokens(tokens) => tokens.data,
        SemanticTokensResult::Partial(_) => panic!("a full answer is complete"),
    };

    // An in-place rename changes only the touched declarations' tokens; every
    // later line's absolute token is unchanged, so the delta is a small middle
    // edit.
    let renamed = source
        .replacen("interface Shape0", "interface Renamed0", 1)
        .replacen(": Shape0", ": Renamed0", 1);
    connection
        .sender
        .send(did_change(
            &document_uri,
            2,
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: renamed.clone(),
            }],
        ))
        .unwrap();
    let (_, renamed_id) = full(&connection, 88, &document_uri, &legend);
    let renamed_id = renamed_id.expect("a full answer has an id");
    let changed_data = match serialized_full(&connection, 89, &document_uri) {
        SemanticTokensResult::Tokens(tokens) => tokens.data,
        SemanticTokensResult::Partial(_) => panic!("a full answer is complete"),
    };
    let response = delta_answer(&connection, 90, &document_uri, &id);
    let SemanticTokensFullDeltaResult::TokensDelta(delta) = response else {
        panic!("an in-place rename has a valid delta base");
    };
    assert_eq!(
        apply_semantic_edits(&previous_data, &delta.edits),
        flat(&changed_data),
        "the delta over the large file reproduces the new full answer"
    );
    assert!(
        delta
            .edits
            .iter()
            .map(|edit| edit.delete_count)
            .sum::<u32>()
            < 5 * 20,
        "the delta is a small middle edit, not the whole answer"
    );

    // Appending at the end of the file leaves every earlier token's absolute
    // position untouched; the delta is the appended tokens only.
    let appended = format!("{renamed}interface Tail {{ w: number }}\n");
    connection
        .sender
        .send(did_change(
            &document_uri,
            3,
            vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: appended,
            }],
        ))
        .unwrap();
    let appended_data = match serialized_full(&connection, 91, &document_uri) {
        SemanticTokensResult::Tokens(tokens) => tokens.data,
        SemanticTokensResult::Partial(_) => panic!("a full answer is complete"),
    };
    let response = delta_answer(&connection, 92, &document_uri, &renamed_id);
    let SemanticTokensFullDeltaResult::TokensDelta(delta) = response else {
        panic!("an appended declaration has a valid delta base");
    };
    assert_eq!(
        apply_semantic_edits(&changed_data, &delta.edits),
        flat(&appended_data)
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}

/// A token's colour is not a function of the document text alone: an import
/// binding's kind comes from its target file. Two `full` answers over one
/// unchanged anchor text can therefore differ, and `resultId` must name the
/// **answer** so the first answer's base is never overwritten by the second.
///
/// This is the review reproduction: the text-hash id used to return
/// an empty delta whose application left the client on the old answer.
#[test]
fn a_cross_file_kind_change_keeps_each_answers_result_id_and_delta_base() {
    let (temp, connection, handle) = start_project_server();
    let root = temp.path().join("project");
    let legend = handshake(&connection, &root);
    let index = entry_path(&temp);
    let index_uri = path_to_uri(&index);
    let helpers = index
        .parent()
        .expect("the pages directory")
        .join("helpers.ets");
    // A stable tail gives the delta a common suffix: the type change touches
    // the import tokens and the one use, not the rest of the file.
    let source = concat!(
        "import { anchor as renamed } from './helpers';\n",
        "const probe = renamed;\n",
        "const a = 1;\n",
        "const b = a;\n",
        "const c = b;\n",
        "const d = c;\n",
        "const e = d;\n",
    );
    send_did_open(&connection, &index, source);

    // The fixture's `anchor` is a const, so both the alias and its use are
    // `variable` tokens.
    let (first, first_id) = full(&connection, 100, &index_uri, &legend);
    let first_id = first_id.expect("the first full answer has an id");
    for occurrence in [0, 1] {
        assert_eq!(
            at(&first, source, "renamed", occurrence).token_type,
            SemanticTokenType::VARIABLE,
            "the const target colours `renamed` #{occurrence} as a variable"
        );
    }
    let first_data = match serialized_full(&connection, 101, &index_uri) {
        SemanticTokensResult::Tokens(tokens) => tokens.data,
        SemanticTokensResult::Partial(_) => panic!("a full answer is complete"),
    };

    // The target becomes a function while the anchor text stays byte-identical.
    send_did_open(
        &connection,
        &helpers,
        "export function anchor(): number {\n  return 0;\n}\n",
    );
    let (second, second_id) = full(&connection, 102, &index_uri, &legend);
    let second_id = second_id.expect("the second full answer has an id");
    assert_ne!(
        first_id, second_id,
        "two different answers to the same text must not share a resultId"
    );
    for occurrence in [0, 1] {
        assert_eq!(
            at(&second, source, "renamed", occurrence).token_type,
            SemanticTokenType::FUNCTION,
            "the function target colours `renamed` #{occurrence} as a function"
        );
    }
    let second_data = match serialized_full(&connection, 103, &index_uri) {
        SemanticTokensResult::Tokens(tokens) => tokens.data,
        SemanticTokensResult::Partial(_) => panic!("a full answer is complete"),
    };

    // The first id still names the first answer: the delta base is A, so the
    // edits take A to B, byte for byte.
    let response = delta_answer(&connection, 104, &index_uri, &first_id);
    let SemanticTokensFullDeltaResult::TokensDelta(delta) = response else {
        panic!("the first answer is still a valid delta base: {response:?}");
    };
    assert_eq!(delta.result_id.as_deref(), Some(second_id.as_str()));
    assert_eq!(
        apply_semantic_edits(&first_data, &delta.edits),
        flat(&second_data),
        "applying the delta from the first answer reproduces the current full answer"
    );

    // The second id names the second answer, so its delta is empty and leaves
    // the client on B.
    let response = delta_answer(&connection, 105, &index_uri, &second_id);
    let SemanticTokensFullDeltaResult::TokensDelta(delta) = response else {
        panic!("the second answer is a valid delta base: {response:?}");
    };
    assert!(
        delta.edits.iter().all(|edit| edit.data.is_none()),
        "the current answer needs no insertions: {delta:?}"
    );
    assert_eq!(
        apply_semantic_edits(&second_data, &delta.edits),
        flat(&second_data)
    );

    shutdown_session(&connection);
    handle.join().expect("server thread").expect("clean exit");
}
