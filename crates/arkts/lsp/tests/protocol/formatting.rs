//! Protocol contract for `textDocument/formatting` and
//! `textDocument/rangeFormatting`.
//!
//! The session is driven over an in-memory LSP connection. Every fixture is a
//! temporary HarmonyOS project; documents are opened through `didOpen` so the
//! answer must come from the editor overlay, never from the disk copy. Edits
//! are applied through the production `LineIndex`, so UTF-16 positions are
//! exercised rather than assumed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use arkts_format::FormatBudget;
use arkts_lsp::text::path_to_uri;
use arkts_lsp::{ServerConfig, features::format as formatting};
use arkts_lsp_test_support::answers::apply_edits;
use arkts_lsp_test_support::coords::{position_at, position_of_any};
use arkts_lsp_test_support::protocol::{
    initialize_request, initialized, notify, receive_response, request,
};
use hapx_config::{ConfigFormatOptions, FormatDialect};
use lsp_server::{Connection, Message, Response};
use lsp_types::{FormattingOptions, Position, Range, TextDocumentIdentifier, TextEdit};

const BUDGET: FormatBudget = FormatBudget {
    max_input_bytes: 4 * 1024 * 1024,
    max_output_bytes: 8 * 1024 * 1024,
    max_doc_nodes: 1_000_000,
    max_nesting_depth: 1_024,
    max_layout_probe_steps: 2_000_000,
};

struct Session {
    _temp: tempfile::TempDir,
    root: PathBuf,
    connection: Connection,
    _handle: JoinHandle<anyhow::Result<()>>,
}

impl Session {
    fn start() -> Session {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().join("project");
        write(
            &root,
            "build-profile.json5",
            "{ app: { signingConfigs: [] }, modules: [ { name: 'entry', srcPath: './entry' } ] }\n",
        );
        write(
            &root,
            "entry/src/main/module.json5",
            "{ name: 'entry', type: 'entry', srcEntry: './ets/pages/Index.ets' }\n",
        );
        let config = ServerConfig::new(
            root.clone(),
            temp.path().join("sdk"),
            temp.path().join("cache"),
        );
        let (server, connection) = Connection::memory();
        let handle = std::thread::spawn(move || arkts_lsp::server::run_connection(server, config));
        connection
            .sender
            .send(initialize_request(&root))
            .expect("send initialize");
        let response = receive_response(&connection, 1);
        let result: lsp_types::InitializeResult =
            serde_json::from_value(response.response_result.expect("initialize result"))
                .expect("initialize result shape");
        assert!(
            result.capabilities.document_formatting_provider.is_some(),
            "whole-document formatting is advertised"
        );
        assert!(
            result
                .capabilities
                .document_range_formatting_provider
                .is_some(),
            "range formatting is advertised"
        );
        assert!(
            result
                .capabilities
                .document_on_type_formatting_provider
                .is_none(),
            "on-type formatting is not implemented and must not be advertised"
        );
        connection
            .sender
            .send(initialized())
            .expect("send initialized");
        Session {
            _temp: temp,
            root,
            connection,
            _handle: handle,
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn open(&self, relative: &str, language_id: &str, version: i32, text: &str) -> String {
        let path = self.path(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("fixture parent");
        }
        // The disk copy is deliberately different from the overlay: a server
        // that formatted the disk would fail every expected answer below.
        std::fs::write(&path, "// DISK COPY MUST NOT BE FORMATTED\n").expect("disk fixture");
        let uri = path_to_uri(&path);
        self.connection
            .sender
            .send(notify(
                "textDocument/didOpen",
                lsp_types::DidOpenTextDocumentParams {
                    text_document: lsp_types::TextDocumentItem {
                        uri: uri.parse().expect("valid URI"),
                        language_id: language_id.to_owned(),
                        version,
                        text: text.to_owned(),
                    },
                },
            ))
            .expect("send didOpen");
        uri
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self
            .connection
            .sender
            .send(request(900, "shutdown", serde_json::Value::Null));
        let _ = receive_response(&self.connection, 900);
        let _ = self
            .connection
            .sender
            .send(notify("exit", serde_json::Value::Null));
    }
}

fn write(root: &Path, relative: &str, contents: &str) {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("fixture parent");
    std::fs::write(path, contents).expect("fixture write");
}

fn formatting_options() -> FormattingOptions {
    FormattingOptions {
        tab_size: 2,
        insert_spaces: true,
        properties: HashMap::new(),
        trim_trailing_whitespace: Some(true),
        insert_final_newline: Some(true),
        trim_final_newlines: Some(true),
    }
}

fn full_format(connection: &Connection, id: i32, uri: &str) -> Vec<TextEdit> {
    let params = serde_json::to_value(lsp_types::DocumentFormattingParams {
        text_document: TextDocumentIdentifier {
            uri: uri.parse().expect("valid URI"),
        },
        options: formatting_options(),
        work_done_progress_params: Default::default(),
    })
    .expect("params");
    connection
        .sender
        .send(request(id, "textDocument/formatting", params))
        .expect("send formatting");
    let response = receive_response(connection, id);
    serde_json::from_value(response.response_result.expect("formatting result"))
        .expect("formatting result shape")
}

fn full_format_with_options(
    connection: &Connection,
    id: i32,
    uri: &str,
    options: FormattingOptions,
) -> Vec<TextEdit> {
    let params = serde_json::to_value(lsp_types::DocumentFormattingParams {
        text_document: TextDocumentIdentifier {
            uri: uri.parse().expect("valid URI"),
        },
        options,
        work_done_progress_params: Default::default(),
    })
    .expect("params");
    connection
        .sender
        .send(request(id, "textDocument/formatting", params))
        .expect("send formatting");
    let response = receive_response(connection, id);
    serde_json::from_value(response.response_result.expect("formatting result"))
        .expect("formatting result shape")
}

fn range_format(connection: &Connection, id: i32, uri: &str, range: Range) -> Vec<TextEdit> {
    let params = serde_json::to_value(lsp_types::DocumentRangeFormattingParams {
        text_document: TextDocumentIdentifier {
            uri: uri.parse().expect("valid URI"),
        },
        range,
        options: formatting_options(),
        work_done_progress_params: Default::default(),
    })
    .expect("params");
    connection
        .sender
        .send(request(id, "textDocument/rangeFormatting", params))
        .expect("send range formatting");
    let response = receive_response(connection, id);
    serde_json::from_value(response.response_result.expect("range result"))
        .expect("range result shape")
}

fn pairs(edits: &[TextEdit]) -> Vec<(lsp_types::Range, String)> {
    let mut pairs: Vec<(lsp_types::Range, String)> = edits
        .iter()
        .map(|edit| (edit.range, edit.new_text.clone()))
        .collect();
    pairs.sort_by_key(|(range, _)| (range.start.line, range.start.character));
    let mut previous_end = (0, 0);
    for (range, _) in &pairs {
        assert!(
            (range.start.line, range.start.character) >= previous_end,
            "overlapping or unsorted edits: {pairs:?}"
        );
        previous_end = (range.end.line, range.end.character);
    }
    pairs
}

fn replace_overlay(connection: &Connection, uri: &str, version: i32, text: &str) {
    connection
        .sender
        .send(notify(
            "textDocument/didChange",
            lsp_types::DidChangeTextDocumentParams {
                text_document: lsp_types::VersionedTextDocumentIdentifier {
                    uri: uri.parse().expect("valid URI"),
                    version,
                },
                content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: text.to_owned(),
                }],
            },
        ))
        .expect("send didChange");
}

fn direct_source_candidate(text: &str) -> String {
    let options = formatting::source_options(&formatting_options());
    arkts_format::format(text, arkts_syntax::ParseConfig::arkts(), &options, BUDGET)
        .expect("direct source format")
        .text
}

fn direct_config_candidate(text: &str, dialect: FormatDialect) -> String {
    let options: ConfigFormatOptions = formatting::config_options(&formatting_options());
    hapx_config::format_config(text, dialect, &options)
        .expect("direct config format")
        .text
}

#[test]
fn whole_document_source_uses_the_unsaved_overlay_and_full_edit_range() {
    let session = Session::start();
    let text = "const   answer:number=42\nfunction add(a:number,b:number):number{return a+b}\n";
    let uri = session.open("entry/src/main/ets/pages/Index.ets", "ets", 7, text);
    let edits = full_format(&session.connection, 10, &uri);
    assert_eq!(edits.len(), 1, "one whole-document edit");
    assert_eq!(
        edits[0].range.start,
        Position {
            line: 0,
            character: 0
        }
    );
    let edited = apply_edits(text, &pairs(&edits));
    assert_eq!(edited, direct_source_candidate(text));
    assert!(edited.contains("const answer: number = 42"));
    assert!(edited.contains("function add(a: number, b: number): number {"));
    assert!(!edited.contains("DISK COPY"));
    assert_eq!(
        std::fs::read_to_string(session.path("entry/src/main/ets/pages/Index.ets"))
            .expect("disk copy"),
        "// DISK COPY MUST NOT BE FORMATTED\n",
        "formatting never writes the editor overlay to disk"
    );
}

#[test]
fn typescript_javascript_and_declaration_files_use_the_source_backend() {
    let session = Session::start();
    let ts =
        "export interface User{id:number;name:string}\nexport const user:User={id:1,name:'Ada'}\n";
    let ts_uri = session.open("entry/src/main/ets/Plain.ts", "typescript", 1, ts);
    let edits = full_format(&session.connection, 16, &ts_uri);
    let edited = apply_edits(ts, &pairs(&edits));
    let options = formatting::source_options(&formatting_options());
    assert_eq!(
        edited,
        arkts_format::format(
            ts,
            arkts_syntax::ParseConfig::typescript(),
            &options,
            BUDGET
        )
        .expect("direct TS")
        .text
    );

    let js = "function add(a,b){return a+b}\nconst greet=(name)=>{return 'Hello '+name}\n";
    let js_uri = session.open("entry/src/main/ets/Plain.js", "javascript", 1, js);
    let options = FormattingOptions {
        tab_size: 4,
        insert_spaces: true,
        ..formatting_options()
    };
    let edits = full_format_with_options(&session.connection, 17, &js_uri, options.clone());
    let edited = apply_edits(js, &pairs(&edits));
    let direct_options = formatting::source_options(&options);
    assert_eq!(
        edited,
        arkts_format::format(
            js,
            arkts_syntax::ParseConfig::javascript(),
            &direct_options,
            BUDGET
        )
        .expect("direct JS")
        .text
    );
    assert!(
        edited.contains("    return a + b"),
        "JavaScript uses four spaces"
    );

    let dts = "declare   const version:string\nexport interface Options{strict?:boolean}\n";
    let dts_uri = session.open("entry/src/main/ets/Options.d.ts", "typescript", 1, dts);
    let edits = full_format(&session.connection, 18, &dts_uri);
    let edited = apply_edits(dts, &pairs(&edits));
    assert!(edited.contains("declare const version: string"));
    assert!(edited.contains("export interface Options { strict?: boolean }"));
}

#[test]
fn source_range_formatting_edits_only_the_owning_statement() {
    let session = Session::start();
    let text = "const a=1\nconst b=2\n";
    let uri = session.open("entry/src/main/ets/Range.ets", "ets", 1, text);
    let range = Range {
        start: Position {
            line: 0,
            character: 0,
        },
        end: Position {
            line: 1,
            character: 0,
        },
    };
    let edits = range_format(&session.connection, 11, &uri, range);
    assert_eq!(edits.len(), 1, "one statement edit: {edits:?}");
    assert!(
        edits[0].range.end.line <= 1,
        "the edit stays in the first statement's line"
    );
    assert!(
        edits[0].range.start.line == 0 && edits[0].range.end.line == 0,
        "the edit does not reach the second statement: {edits:?}"
    );
    let edited = apply_edits(text, &pairs(&edits));
    assert_eq!(edited, "const a = 1\nconst b=2\n");
    assert!(
        !edited.contains("const b = 2"),
        "a range request must not format the unselected sibling"
    );
}

#[test]
fn a_multi_statement_range_returns_one_bounded_edit_per_statement() {
    let session = Session::start();
    let text = "const a=1\nconst b=2\n";
    let uri = session.open("entry/src/main/ets/Range2.ets", "ets", 1, text);
    let range = Range {
        start: Position {
            line: 0,
            character: 0,
        },
        end: Position {
            line: 2,
            character: 0,
        },
    };
    let edits = range_format(&session.connection, 12, &uri, range);
    assert_eq!(edits.len(), 2, "one edit per selected statement: {edits:?}");
    let edited = apply_edits(text, &pairs(&edits));
    assert_eq!(edited, "const a = 1\nconst b = 2\n");
}

#[test]
fn source_range_formatting_stops_at_a_class_member_and_a_function_body_statement() {
    let session = Session::start();
    let class = "class C{x=1;y=2}\n";
    let uri = session.open("entry/src/main/ets/ClassRange.ets", "ets", 1, class);
    let edits = range_format(
        &session.connection,
        14,
        &uri,
        arkts_lsp_test_support::coords::range_of_any(class, "x=1", 0),
    );
    assert_eq!(edits.len(), 1, "one class member edit: {edits:?}");
    assert_eq!(edits[0].range.start.line, 0);
    let edited = apply_edits(class, &pairs(&edits));
    assert_eq!(edited, "class C{x = 1;y=2}\n");
    assert!(edited.contains("y=2"), "the sibling field is untouched");

    let function = "function f(){const a=1;const b=2}\n";
    let uri = session.open("entry/src/main/ets/BodyRange.ets", "ets", 1, function);
    let edits = range_format(
        &session.connection,
        15,
        &uri,
        arkts_lsp_test_support::coords::range_of_any(function, "a=1", 0),
    );
    assert_eq!(edits.len(), 1, "one body-statements edit: {edits:?}");
    let edited = apply_edits(function, &pairs(&edits));
    assert_eq!(edited, "function f(){const a = 1;const b=2}\n");
    assert!(
        edited.starts_with("function f(){"),
        "the function header/braces are untouched: {edited}"
    );
}

#[test]
fn a_whole_file_range_formats_top_level_nodes_without_a_full_document_edit() {
    let session = Session::start();
    let text = "function f(){return 1}\nconst a=1\n";
    let uri = session.open("entry/src/main/ets/WholeRange.ets", "ets", 1, text);
    let range = Range {
        start: Position {
            line: 0,
            character: 0,
        },
        end: position_at(text, text.len()),
    };
    let edits = range_format(&session.connection, 13, &uri, range);
    assert_eq!(edits.len(), 2, "one edit per top-level node: {edits:?}");
    assert!(
        !(edits.len() == 1
            && edits[0].range.start
                == Position {
                    line: 0,
                    character: 0
                }
            && edits[0].range.end == position_at(text, text.len())),
        "the range request is not a fake full-document replacement"
    );
    let edited = apply_edits(text, &pairs(&edits));
    assert_eq!(edited, "function f() {\n  return 1\n}\nconst a = 1\n");
}

#[test]
fn configuration_formats_json_and_json5_through_the_shared_backend() {
    let session = Session::start();
    let cases = [
        (
            "entry/src/main/resources/base/element/string.json",
            "json",
            "{\"name\":\"demo\",\"value\":[1,2,3]}\n",
            FormatDialect::Json,
        ),
        (
            "entry/build-profile.json5",
            "json5",
            "{name:'demo',// header\nmodules:[{name:'entry',srcPath:'./entry'}],hex:0xFF,}\n",
            FormatDialect::Json5,
        ),
    ];
    for (index, (relative, language_id, text, dialect)) in cases.iter().enumerate() {
        let uri = session.open(relative, language_id, 1, text);
        let edits = full_format(&session.connection, 20 + index as i32, &uri);
        assert_eq!(edits.len(), 1, "{relative}: one whole-document edit");
        let edited = apply_edits(text, &pairs(&edits));
        assert_eq!(
            edited,
            direct_config_candidate(text, *dialect),
            "{relative}"
        );
        assert!(edited.contains('\n'), "{relative} is expanded");
        if relative.ends_with(".json5") {
            assert!(
                edited.contains("name: 'demo',"),
                "quote/member order is preserved: {edited}"
            );
            assert!(
                edited.contains("0xFF"),
                "number spelling is preserved: {edited}"
            );
            assert!(
                edited.find("name:").expect("name") < edited.find("modules:").expect("modules"),
                "member order is preserved: {edited}"
            );
            assert!(
                edited.contains("// header"),
                "the comment is preserved: {edited}"
            );
            assert!(
                edited.contains("0xFF,"),
                "the trailing comma is preserved: {edited}"
            );
        }
    }
}

/// `.jsonc` is the editor's built-in JSONC spelling, not a HarmonyOS
/// configuration document: the server returns no formatting edit
/// for it, exactly like any other unclaimed document. The `hapx fmt` CLI keeps
/// formatting `.jsonc` through the shared backend (`docs/commands.md#formatting`).
#[test]
fn a_jsonc_document_gets_no_configuration_formatting() {
    let session = Session::start();
    let text = "{\"name\":\"entry\",// module\n\"type\":\"entry\",}\n";
    let uri = session.open("entry/module.jsonc", "jsonc", 1, text);
    let edits = full_format(&session.connection, 20, &uri);
    assert!(
        edits.is_empty(),
        "no LSP configuration edit for `.jsonc`: {edits:?}"
    );
}

#[test]
fn configuration_range_formatting_is_bounded_to_the_member() {
    let session = Session::start();
    let text = "{a:1,b:2}\n";
    let uri = session.open("entry/range.json5", "json5", 1, text);
    let range = Range {
        start: position_of_any(text, "a:1", 0),
        end: position_at(text, text.find("b:2").expect("b")),
    };
    let edits = range_format(&session.connection, 30, &uri, range);
    assert!(!edits.is_empty(), "a member edit is produced");
    for edit in &edits {
        assert_eq!(edit.range.start.line, 0, "{edits:?}");
        assert_eq!(edit.range.end.line, 0, "{edits:?}");
    }
    let edited = apply_edits(text, &pairs(&edits));
    assert_eq!(edited, "{a: 1,b:2}\n");
    assert!(
        edited.contains("b:2"),
        "the unselected member is untouched: {edited}"
    );
}

#[test]
fn configuration_range_formatting_can_target_a_nested_member() {
    let session = Session::start();
    let text = "{\"outer\":{\"a\":1,\"b\":2},\"c\":3}\n";
    let uri = session.open("entry/nested.json5", "json5", 1, text);
    let edits = range_format(
        &session.connection,
        31,
        &uri,
        arkts_lsp_test_support::coords::range_of_any(text, "\"a\":1", 0),
    );
    assert_eq!(edits.len(), 1, "one nested member edit: {edits:?}");
    let edited = apply_edits(text, &pairs(&edits));
    assert_eq!(edited, "{\"outer\":{\"a\": 1,\"b\":2},\"c\":3}\n");
    assert!(
        edited.contains("\"b\":2"),
        "the sibling member is untouched"
    );
    assert!(edited.contains("\"c\":3"), "the outer member is untouched");
}

#[test]
fn malformed_source_returns_no_edits_and_one_bounded_log() {
    let session = Session::start();
    let text = "const s = 'unterminated\n";
    let uri = session.open("entry/src/main/ets/Broken.ets", "ets", 1, text);
    let params = serde_json::to_value(lsp_types::DocumentFormattingParams {
        text_document: TextDocumentIdentifier {
            uri: uri.parse().expect("valid URI"),
        },
        options: formatting_options(),
        work_done_progress_params: Default::default(),
    })
    .expect("params");
    session
        .connection
        .sender
        .send(request(40, "textDocument/formatting", params))
        .expect("send formatting");
    let (response, logs) = response_with_logs(&session.connection, 40);
    let edits: Vec<TextEdit> =
        serde_json::from_value(response.response_result.expect("result")).expect("edits");
    assert!(
        edits.is_empty(),
        "malformed source produces no destructive edit"
    );
    assert!(
        logs.iter()
            .any(|log| log.contains("formatting") && log.contains("refused")),
        "the refusal is reported: {logs:?}"
    );
    for log in logs {
        assert!(
            log.len() <= 2_000,
            "a log notice is bounded: {} bytes",
            log.len()
        );
    }
}

#[test]
fn empty_closed_and_unsupported_documents_answer_no_edits() {
    let session = Session::start();

    let empty_uri = session.open("entry/src/main/ets/Empty.ets", "ets", 1, "");
    assert!(full_format(&session.connection, 50, &empty_uri).is_empty());

    // No overlay: the disk contains an unformatted file, and no request may
    // format it.
    let closed = session.path("entry/src/main/ets/Closed.ets");
    std::fs::write(&closed, "const closed=1\n").expect("closed file");
    let closed_uri = path_to_uri(&closed);
    assert!(full_format(&session.connection, 51, &closed_uri).is_empty());

    let xml_uri = session.open(
        "entry/src/main/resources/base/element/x.xml",
        "xml",
        1,
        "<x/>\n",
    );
    assert!(
        full_format(&session.connection, 52, &xml_uri).is_empty(),
        "XML is not an LSP formatting target"
    );
}

#[test]
fn an_over_budget_document_returns_no_edits_and_a_log() {
    let session = Session::start();
    let mut text = String::with_capacity(4 * 1024 * 1024 + 64);
    while text.len() <= 4 * 1024 * 1024 {
        text.push_str("const value = 1\n");
    }
    let uri = session.open("entry/src/main/ets/OverBudget.ets", "ets", 1, &text);
    let params = serde_json::to_value(lsp_types::DocumentFormattingParams {
        text_document: TextDocumentIdentifier {
            uri: uri.parse().expect("valid URI"),
        },
        options: formatting_options(),
        work_done_progress_params: Default::default(),
    })
    .expect("params");
    session
        .connection
        .sender
        .send(request(41, "textDocument/formatting", params))
        .expect("send formatting");
    let (response, logs) = response_with_logs(&session.connection, 41);
    let edits: Vec<TextEdit> =
        serde_json::from_value(response.response_result.expect("result")).expect("edits");
    assert!(
        edits.is_empty(),
        "an over-budget document produces no edits"
    );
    assert!(
        logs.iter().any(|log| log.contains("refused")),
        "the budget refusal is logged: {logs:?}"
    );
}

#[test]
fn utf16_crlf_bom_and_emoji_survive_full_and_range_formatting() {
    let session = Session::start();
    // A BOM, a CRLF and an astral character before the second statement: the
    // range start's UTF-16 column differs from its byte column.
    let text = "\u{feff}const a='😀';const b=1\r\n";
    let uri = session.open("entry/src/main/ets/Utf16.ets", "ets", 1, text);
    let second = text.find("const b").expect("second statement");
    let range = Range {
        start: position_at(text, second),
        end: position_at(text, text.len()),
    };
    let edits = range_format(&session.connection, 60, &uri, range);
    assert!(!edits.is_empty(), "range edit");
    for edit in &edits {
        assert!(
            edit.range.start.line == 0 || edit.range.start.line == 1,
            "valid line: {edit:?}"
        );
        assert!(
            edit.range.start.character >= position_at(text, second).character
                && edit.range.end.character <= position_at(text, text.len() - 2).character,
            "the UTF-16 column is inside the second statement: {edit:?}"
        );
    }
    let edited = apply_edits(text, &pairs(&edits));
    assert!(edited.starts_with("\u{feff}"), "the BOM is preserved");
    assert!(
        edited.contains("const a='😀';"),
        "the first statement is untouched"
    );
    assert!(
        edited.contains("const b = 1\r\n"),
        "the second statement is formatted with CRLF"
    );

    let full = full_format(&session.connection, 61, &uri);
    assert_eq!(full.len(), 1);
    let full_text = apply_edits(text, &pairs(&full));
    assert!(full_text.starts_with("\u{feff}"));
    assert!(full_text.ends_with("\r\n"));
}

#[test]
fn a_large_file_has_a_latency_and_stability_baseline() {
    let session = Session::start();
    let mut text = String::new();
    for index in 0..3_000 {
        text.push_str(&format!("const v{index}= {index}\n"));
    }
    for index in 0..200 {
        text.push_str(&format!(
            "function f{index}(a:number,b:number):number{{return a+b+{index}}}\n"
        ));
    }
    let uri = session.open("entry/src/main/ets/Large.ets", "ets", 1, &text);
    let started = Instant::now();
    let edits = full_format(&session.connection, 70, &uri);
    let elapsed = started.elapsed();
    println!(
        "formatting latency: {} input bytes, {} edits, {} ms",
        text.len(),
        edits.len(),
        elapsed.as_millis()
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "formatting a {} byte file took {elapsed:?}",
        text.len()
    );
    let edited = apply_edits(&text, &pairs(&edits));
    assert!(edited.contains("function f199(a: number, b: number): number {"));
    replace_overlay(&session.connection, &uri, 2, &edited);
    assert!(
        full_format(&session.connection, 71, &uri).is_empty(),
        "the formatted file is stable on a second request"
    );
}

#[test]
fn lsp_and_the_shared_backend_return_byte_identical_output_for_same_options() {
    let session = Session::start();
    let source = "// header\n@Entry\n@Component\nstruct Index {\n  build() {\n    Column() {\n      Text('x').width(1).height(2).justifyContent(FlexAlign.Center)\n    }.width('100%').height('100%')\n  }\n}\n";
    let source_uri = session.open("entry/src/main/ets/Equal.ets", "ets", 1, source);
    let edits = full_format(&session.connection, 80, &source_uri);
    assert_eq!(
        apply_edits(source, &pairs(&edits)),
        direct_source_candidate(source)
    );

    let config = "{name:'demo',modules:[{name:'entry',srcPath:'./entry'}],}\n";
    let config_uri = session.open("entry/equal.json5", "json5", 1, config);
    let edits = full_format(&session.connection, 81, &config_uri);
    assert_eq!(
        apply_edits(config, &pairs(&edits)),
        direct_config_candidate(config, FormatDialect::Json5)
    );
}

#[test]
fn tabs_are_selected_by_insert_spaces_false_and_already_formatted_text_is_empty() {
    let session = Session::start();
    let text = "function f(){return 1}\n";
    let uri = session.open("entry/src/main/ets/Tabs.ets", "ets", 1, text);
    let options = FormattingOptions {
        tab_size: 4,
        insert_spaces: false,
        ..FormattingOptions::default()
    };
    let edits = full_format_with_options(&session.connection, 93, &uri, options);
    let edited = apply_edits(text, &pairs(&edits));
    assert_eq!(edited, "function f() {\n\treturn 1\n}\n");
    assert!(
        edited.contains("\n\treturn 1"),
        "one tab per level: {edited:?}"
    );

    let stable = "const a = 1\n";
    let uri = session.open("entry/src/main/ets/Stable.ets", "ets", 1, stable);
    assert!(
        full_format(&session.connection, 94, &uri).is_empty(),
        "an already formatted document returns no edits"
    );
}

#[test]
fn final_newline_and_trailing_whitespace_flags_do_not_change_the_document_image() {
    let session = Session::start();
    let no_final = "const a=1";
    let uri = session.open("entry/src/main/ets/NoFinal.ets", "ets", 1, no_final);
    let options = FormattingOptions {
        tab_size: 2,
        insert_spaces: true,
        properties: HashMap::new(),
        trim_trailing_whitespace: Some(false),
        insert_final_newline: Some(true),
        trim_final_newlines: Some(false),
    };
    let edits = full_format_with_options(&session.connection, 90, &uri, options);
    let edited = apply_edits(no_final, &pairs(&edits));
    assert_eq!(
        edited, "const a = 1",
        "insertFinalNewline does not add a byte"
    );
    assert!(!edited.ends_with('\n'));

    let with_final = "const a = 1   \n";
    let uri = session.open("entry/src/main/ets/WithFinal.ets", "ets", 1, with_final);
    let options = FormattingOptions {
        tab_size: 2,
        insert_spaces: true,
        properties: HashMap::new(),
        trim_trailing_whitespace: Some(false),
        insert_final_newline: Some(false),
        trim_final_newlines: Some(true),
    };
    let edits = full_format_with_options(&session.connection, 91, &uri, options);
    let edited = apply_edits(with_final, &pairs(&edits));
    assert_eq!(
        edited, "const a = 1\n",
        "the source final newline and the renderer's no-trailing-whitespace rule win"
    );
}

#[test]
fn a_glued_generic_closer_is_refused_for_range_formatting() {
    let session = Session::start();
    let text = "type Pair<T,U>={first:T;second:U}\n";
    let uri = session.open("entry/src/main/ets/Glued.ets", "ets", 1, text);
    let range = arkts_lsp_test_support::coords::range_of_any(text, "first", 0);
    let params = serde_json::to_value(lsp_types::DocumentRangeFormattingParams {
        text_document: TextDocumentIdentifier {
            uri: uri.parse().expect("valid URI"),
        },
        range,
        options: formatting_options(),
        work_done_progress_params: Default::default(),
    })
    .expect("params");
    session
        .connection
        .sender
        .send(request(92, "textDocument/rangeFormatting", params))
        .expect("send range formatting");
    let (response, logs) = response_with_logs(&session.connection, 92);
    let edits: Vec<TextEdit> =
        serde_json::from_value(response.response_result.expect("result")).expect("edits");
    assert!(
        edits.is_empty(),
        "a token-count-changing recovery is not a safe range edit"
    );
    assert!(
        logs.iter()
            .any(|log| log.contains("range formatting") && log.contains("refused")),
        "the refusal is locatable: {logs:?}"
    );
}

fn response_with_logs(connection: &Connection, id: i32) -> (Response, Vec<String>) {
    let mut logs = Vec::new();
    loop {
        let message = connection
            .receiver
            .recv_timeout(Duration::from_secs(30))
            .expect("message before timeout");
        match message {
            Message::Response(response) if response.id == lsp_server::RequestId::from(id) => {
                return (response, logs);
            }
            Message::Notification(notification) if notification.method == "window/logMessage" => {
                let params: lsp_types::LogMessageParams =
                    serde_json::from_value(notification.params).expect("log params");
                logs.push(params.message);
            }
            _ => {}
        }
    }
}
