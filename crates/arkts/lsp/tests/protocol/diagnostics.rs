use std::path::{Path, PathBuf};
use std::thread::JoinHandle;

use arkts_lsp::ServerConfig;
use arkts_lsp::text::path_to_uri;
use arkts_lsp_test_support::protocol::notify;
use arkts_lsp_test_support::protocol::receive_response;
use arkts_lsp_test_support::protocol::request;
use arkts_lsp_test_support::protocol::uri;
use lsp_server::Connection;

fn fixture_project() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/diagnostics/binder-duplicate-const/project")
}

fn start_server() -> (
    tempfile::TempDir,
    Connection,
    JoinHandle<anyhow::Result<()>>,
) {
    let temp = tempfile::tempdir().expect("tempdir");
    let config = ServerConfig::new(
        fixture_project(),
        temp.path().join("sdk"),
        temp.path().join("cache"),
    );
    let (server, client) = Connection::memory();
    let handle = std::thread::spawn(move || arkts_lsp::server::run_connection(server, config));
    (temp, client, handle)
}

fn initialize(connection: &Connection) {
    let params = lsp_types::InitializeParams {
        capabilities: lsp_types::ClientCapabilities::default(),
        workspace_folders: Some(vec![lsp_types::WorkspaceFolder {
            uri: uri(&path_to_uri(&fixture_project())),
            name: "fixture".to_string(),
        }]),
        ..lsp_types::InitializeParams::default()
    };
    connection
        .sender
        .send(request(1, "initialize", params))
        .unwrap();
    let response = receive_response(connection, 1);
    let result: lsp_types::InitializeResult =
        serde_json::from_value(response.response_result.unwrap()).unwrap();
    assert_eq!(
        result.server_info.as_ref().map(|info| info.name.as_str()),
        Some("arkts-lsp")
    );
    assert!(result.capabilities.diagnostic_provider.is_some());
    assert!(result.capabilities.document_symbol_provider.is_some());
    assert!(result.capabilities.folding_range_provider.is_some());
    assert!(result.capabilities.definition_provider.is_some());
    assert!(result.capabilities.references_provider.is_some());
    assert!(result.capabilities.hover_provider.is_some());
    match &result.capabilities.rename_provider {
        Some(lsp_types::OneOf::Right(options)) => {
            assert_eq!(options.prepare_provider, Some(true));
        }
        other => panic!("expected rename options with prepareProvider, got {other:?}"),
    }
    let signature_help = result
        .capabilities
        .signature_help_provider
        .expect("signature help provider");
    assert_eq!(
        signature_help.trigger_characters,
        Some(vec!["(".to_string(), ",".to_string()])
    );
    let completion = result
        .capabilities
        .completion_provider
        .expect("completion provider");
    assert_eq!(
        completion.trigger_characters,
        Some(vec![
            ".".to_string(),
            // The two characters a static module specifier is written with:
            // `/` for a sub-path and `@` for a scoped package or an SDK name.
            "/".to_string(),
            "@".to_string(),
            // JSON/JSON5 key and value completion.
            "\"".to_string(),
        ]),
        "completion triggers cover members/resources, import paths, and config strings"
    );
    // Cross-file candidates defer their declaration signature to the resolve
    // step, which the implementation provides (gap plan task N6-a).
    assert_eq!(completion.resolve_provider, Some(true));
    // The one code action implemented is the automatic-import quickfix (task
    // N6-b); nothing is deferred to `codeAction/resolve`.
    match result.capabilities.code_action_provider {
        Some(lsp_types::CodeActionProviderCapability::Options(options)) => {
            assert_eq!(
                options.code_action_kinds,
                Some(vec![lsp_types::CodeActionKind::QUICKFIX])
            );
            assert_eq!(options.resolve_provider, None);
        }
        other => panic!("expected code action options, got {other:?}"),
    }
    connection
        .sender
        .send(notify("initialized", lsp_types::InitializedParams {}))
        .unwrap();
}

fn open_fixture(connection: &Connection) -> String {
    let path = fixture_project().join("entry/src/main/ets/pages/Index.ets");
    let document_uri = path_to_uri(&path);
    let text = std::fs::read_to_string(path).expect("fixture source");
    connection
        .sender
        .send(notify(
            "textDocument/didOpen",
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: uri(&document_uri),
                    language_id: "arkts".to_string(),
                    version: 1,
                    text,
                },
            },
        ))
        .unwrap();
    document_uri
}

/// One `arkts/runtimeStats` document at `basic`.
fn stats(connection: &Connection, id: i32) -> serde_json::Value {
    connection
        .sender
        .send(request(
            id,
            "arkts/runtimeStats",
            serde_json::json!({"level": "basic"}),
        ))
        .unwrap();
    receive_response(connection, id)
        .response_result
        .expect("runtimeStats answers")
}

fn shutdown(connection: &Connection, handle: JoinHandle<anyhow::Result<()>>) {
    connection
        .sender
        .send(request(90, "shutdown", serde_json::Value::Null))
        .unwrap();
    assert!(receive_response(connection, 90).response_result.is_ok());
    connection
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
    handle.join().expect("server thread").expect("clean exit");
}

#[test]
fn standard_m1_requests_return_typed_results() {
    let (_temp, connection, handle) = start_server();
    initialize(&connection);
    let document_uri = open_fixture(&connection);

    connection
        .sender
        .send(request(
            2,
            "textDocument/diagnostic",
            lsp_types::DocumentDiagnosticParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&document_uri),
                },
                identifier: None,
                previous_result_id: None,
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 2);
    let report: lsp_types::DocumentDiagnosticReportResult =
        serde_json::from_value(response.response_result.unwrap()).unwrap();
    let result_id = match report {
        lsp_types::DocumentDiagnosticReportResult::Report(
            lsp_types::DocumentDiagnosticReport::Full(report),
        ) => {
            assert_eq!(report.full_document_diagnostic_report.items.len(), 1);
            report
                .full_document_diagnostic_report
                .result_id
                .expect("result id")
        }
        other => panic!("expected full diagnostics, got {other:?}"),
    };

    connection
        .sender
        .send(request(
            3,
            "textDocument/diagnostic",
            lsp_types::DocumentDiagnosticParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&document_uri),
                },
                identifier: None,
                previous_result_id: Some(result_id.clone()),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 3);
    let report: lsp_types::DocumentDiagnosticReportResult =
        serde_json::from_value(response.response_result.unwrap()).unwrap();
    match report {
        lsp_types::DocumentDiagnosticReportResult::Report(
            lsp_types::DocumentDiagnosticReport::Unchanged(report),
        ) => assert_eq!(
            report.unchanged_document_diagnostic_report.result_id,
            result_id
        ),
        other => panic!("expected unchanged diagnostics, got {other:?}"),
    }

    connection
        .sender
        .send(request(
            4,
            "textDocument/documentSymbol",
            lsp_types::DocumentSymbolParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&document_uri),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 4);
    let symbols: Option<lsp_types::DocumentSymbolResponse> =
        serde_json::from_value(response.response_result.unwrap()).unwrap();
    match symbols {
        Some(lsp_types::DocumentSymbolResponse::Nested(symbols)) => {
            assert_eq!(symbols.len(), 2);
            assert!(symbols.iter().all(|symbol| symbol.name == "x"));
        }
        other => panic!("expected nested symbols, got {other:?}"),
    }

    connection
        .sender
        .send(request(
            5,
            "textDocument/foldingRange",
            lsp_types::FoldingRangeParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&document_uri),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 5);
    let folds: Vec<lsp_types::FoldingRange> =
        serde_json::from_value(response.response_result.unwrap()).unwrap();
    assert!(folds.is_empty());

    shutdown(&connection, handle);
}

#[test]
fn navigation_definition_references_and_hover_round_trip() {
    let (_temp, connection, handle) = start_server();
    initialize(&connection);
    let document_uri = open_fixture(&connection);

    // Replace the duplicate-declaration fixture with a source that has a
    // declaration, use sites, and an unresolved reference.
    const SOURCE: &str = "const limit = 1;\nfunction bump(): number {\n  return limit + bump();\n}\nconst next = bump();\n";
    connection
        .sender
        .send(notify(
            "textDocument/didChange",
            lsp_types::DidChangeTextDocumentParams {
                text_document: lsp_types::VersionedTextDocumentIdentifier {
                    uri: uri(&document_uri),
                    version: 2,
                },
                content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: SOURCE.to_string(),
                }],
            },
        ))
        .unwrap();

    let position = |line: u32, character: u32| lsp_types::Position { line, character };
    let range = |start: (u32, u32), end: (u32, u32)| lsp_types::Range {
        start: position(start.0, start.1),
        end: position(end.0, end.1),
    };
    let location = |range: lsp_types::Range| lsp_types::Location {
        uri: uri(&document_uri),
        range,
    };

    // definition at the declaration.
    connection
        .sender
        .send(request(
            20,
            "textDocument/definition",
            lsp_types::GotoDefinitionParams {
                text_document_position_params: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(0, 6),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 20);
    let resolved: Option<lsp_types::GotoDefinitionResponse> =
        serde_json::from_value(response.response_result.expect("definition result")).unwrap();
    assert_eq!(
        resolved,
        Some(lsp_types::GotoDefinitionResponse::Array(vec![location(
            range((0, 6), (0, 11))
        )]))
    );

    // definition from a call site resolves to the function declaration.
    connection
        .sender
        .send(request(
            21,
            "textDocument/definition",
            lsp_types::GotoDefinitionParams {
                text_document_position_params: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(4, 13),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 21);
    let resolved: Option<lsp_types::GotoDefinitionResponse> =
        serde_json::from_value(response.response_result.expect("definition result")).unwrap();
    assert_eq!(
        resolved,
        Some(lsp_types::GotoDefinitionResponse::Array(vec![location(
            range((1, 9), (1, 13))
        )]))
    );

    // Hover on the function name.
    connection
        .sender
        .send(request(
            22,
            "textDocument/hover",
            lsp_types::HoverParams {
                text_document_position_params: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(1, 9),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 22);
    let hovered: Option<lsp_types::Hover> =
        serde_json::from_value(response.response_result.expect("hover result")).unwrap();
    let hover_hover = hovered.expect("hover on declared function");
    match &hover_hover.contents {
        lsp_types::HoverContents::Markup(markup) => {
            assert_eq!(markup.kind, lsp_types::MarkupKind::Markdown);
            assert_eq!(
                markup.value,
                "```ets\nfunction bump\n```\n\ndeclared at line 1, character 9"
            );
        }
        other => panic!("expected markdown hover, got {other:?}"),
    }
    assert_eq!(hover_hover.range, Some(range((1, 9), (1, 13))));

    // References with and without the declaration.
    connection
        .sender
        .send(request(
            23,
            "textDocument/references",
            lsp_types::ReferenceParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(0, 6),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
                context: lsp_types::ReferenceContext {
                    include_declaration: true,
                },
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 23);
    let locations: Vec<lsp_types::Location> =
        serde_json::from_value(response.response_result.expect("references result")).unwrap();
    assert_eq!(
        locations,
        vec![
            location(range((0, 6), (0, 11))),
            location(range((2, 9), (2, 14)))
        ]
    );

    connection
        .sender
        .send(request(
            24,
            "textDocument/references",
            lsp_types::ReferenceParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(0, 6),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
                context: lsp_types::ReferenceContext {
                    include_declaration: false,
                },
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 24);
    let locations: Vec<lsp_types::Location> =
        serde_json::from_value(response.response_result.expect("references result")).unwrap();
    assert_eq!(locations, vec![location(range((2, 9), (2, 14)))]);

    // Boundary: a `const` keyword yields null definition and null hover, and
    // references answer the declaration the statement introduces —
    // never an error response.
    connection
        .sender
        .send(request(
            25,
            "textDocument/definition",
            lsp_types::GotoDefinitionParams {
                text_document_position_params: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(0, 0),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 25);
    let resolved: Option<lsp_types::GotoDefinitionResponse> = serde_json::from_value(
        response
            .response_result
            .expect("definition result is Ok(None)"),
    )
    .unwrap();
    assert_eq!(resolved, None);

    connection
        .sender
        .send(request(
            26,
            "textDocument/hover",
            lsp_types::HoverParams {
                text_document_position_params: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(0, 0),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 26);
    let resolved: Option<lsp_types::Hover> =
        serde_json::from_value(response.response_result.expect("hover result is Ok(None)"))
            .unwrap();
    assert_eq!(resolved, None);

    connection
        .sender
        .send(request(
            27,
            "textDocument/references",
            lsp_types::ReferenceParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(0, 0),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
                context: lsp_types::ReferenceContext {
                    include_declaration: true,
                },
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 27);
    let locations: Vec<lsp_types::Location> =
        serde_json::from_value(response.response_result.expect("references result")).unwrap();
    assert_eq!(
        locations,
        vec![
            location(range((0, 6), (0, 11))),
            location(range((2, 9), (2, 14)))
        ],
        "the `const` caret answers `limit`'s references, the same set its name answers"
    );

    // Repeating the definition request returns the identical result.
    connection
        .sender
        .send(request(
            28,
            "textDocument/definition",
            lsp_types::GotoDefinitionParams {
                text_document_position_params: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(0, 6),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 28);
    let again: Option<lsp_types::GotoDefinitionResponse> =
        serde_json::from_value(response.response_result.expect("definition result")).unwrap();
    assert_eq!(
        again,
        Some(lsp_types::GotoDefinitionResponse::Array(vec![location(
            range((0, 6), (0, 11))
        )]))
    );

    shutdown(&connection, handle);
}

#[test]
fn rename_and_signature_help_round_trip() {
    let (_temp, connection, handle) = start_server();
    initialize(&connection);
    let document_uri = open_fixture(&connection);

    // Replace the fixture source with a declaration, a call, and a comment.
    const SOURCE: &str =
        "function outer(a: number, b: string) {\n  return 0;\n}\nconst called = outer(1, 'x');\n";
    connection
        .sender
        .send(notify(
            "textDocument/didChange",
            lsp_types::DidChangeTextDocumentParams {
                text_document: lsp_types::VersionedTextDocumentIdentifier {
                    uri: uri(&document_uri),
                    version: 2,
                },
                content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: SOURCE.to_string(),
                }],
            },
        ))
        .unwrap();

    let position = |line: u32, character: u32| lsp_types::Position { line, character };
    let range = |start: (u32, u32), end: (u32, u32)| lsp_types::Range {
        start: position(start.0, start.1),
        end: position(end.0, end.1),
    };

    // prepareRename on the call site reports the caret range and placeholder.
    connection
        .sender
        .send(request(
            30,
            "textDocument/prepareRename",
            lsp_types::TextDocumentPositionParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&document_uri),
                },
                position: position(3, 16),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 30);
    let prepared: Option<lsp_types::PrepareRenameResponse> = serde_json::from_value(
        response
            .response_result
            .expect("prepareRename result is Ok"),
    )
    .unwrap();
    assert_eq!(
        prepared,
        Some(lsp_types::PrepareRenameResponse::RangeWithPlaceholder {
            range: range((3, 15), (3, 20)),
            placeholder: "outer".to_string(),
        })
    );

    // Rename rewrites the declaration and the call in one workspace edit.
    connection
        .sender
        .send(request(
            31,
            "textDocument/rename",
            lsp_types::RenameParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(3, 16),
                },
                new_name: "renamed".to_string(),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 31);
    let edit: Option<lsp_types::WorkspaceEdit> =
        serde_json::from_value(response.response_result.expect("rename result")).unwrap();
    let mut documents = edit
        .expect("rename edit")
        .changes
        .expect("changes")
        .into_iter()
        .collect::<Vec<_>>();
    assert_eq!(documents.len(), 1);
    let (edited_document, edits) = documents.pop().expect("document edits");
    assert_eq!(edited_document, uri(&document_uri));
    assert_eq!(
        edits,
        vec![
            lsp_types::TextEdit::new(range((0, 9), (0, 14)), "renamed".to_string()),
            lsp_types::TextEdit::new(range((3, 15), (3, 20)), "renamed".to_string()),
        ]
    );

    // Renaming to a reserved word is an InvalidParams error response.
    connection
        .sender
        .send(request(
            32,
            "textDocument/rename",
            lsp_types::RenameParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(3, 16),
                },
                new_name: "class".to_string(),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 32);
    let error = response
        .response_result
        .expect_err("reserved word rename fails");
    assert_eq!(error.code, lsp_server::ErrorCode::InvalidParams as i32);

    // Signature help inside the call arguments: the lossless label and the
    // active parameter follow the top-level comma count (position 23 is
    // directly after the argument separator of `outer(1, 'x')`).
    connection
        .sender
        .send(request(
            33,
            "textDocument/signatureHelp",
            lsp_types::SignatureHelpParams {
                text_document_position_params: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(3, 23),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                context: None,
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 33);
    let help: Option<lsp_types::SignatureHelp> =
        serde_json::from_value(response.response_result.expect("signature help result")).unwrap();
    assert_eq!(
        help,
        Some(lsp_types::SignatureHelp {
            signatures: vec![lsp_types::SignatureInformation {
                label: "outer(a: number, b: string)".to_string(),
                documentation: None,
                parameters: Some(vec![
                    lsp_types::ParameterInformation {
                        label: lsp_types::ParameterLabel::Simple("a: number".to_string()),
                        documentation: None,
                    },
                    lsp_types::ParameterInformation {
                        label: lsp_types::ParameterLabel::Simple("b: string".to_string()),
                        documentation: None,
                    },
                ]),
                active_parameter: None,
            }],
            active_signature: Some(0),
            active_parameter: Some(1),
        })
    );

    // Boundary: signature help on the `function` keyword is null.
    connection
        .sender
        .send(request(
            34,
            "textDocument/signatureHelp",
            lsp_types::SignatureHelpParams {
                text_document_position_params: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(0, 0),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                context: None,
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 34);
    let help: Option<lsp_types::SignatureHelp> = serde_json::from_value(
        response
            .response_result
            .expect("signature help result is Ok(None)"),
    )
    .unwrap();
    assert_eq!(help, None);

    shutdown(&connection, handle);
}

#[test]
fn requests_after_shutdown_are_rejected() {
    let (_temp, connection, handle) = start_server();
    initialize(&connection);
    connection
        .sender
        .send(request(90, "shutdown", serde_json::Value::Null))
        .unwrap();
    assert!(receive_response(&connection, 90).response_result.is_ok());
    connection
        .sender
        .send(request(91, "unknown", serde_json::Value::Null))
        .unwrap();
    let error = receive_response(&connection, 91)
        .response_result
        .expect_err("shutdown rejection");
    assert_eq!(error.code, lsp_server::ErrorCode::InvalidRequest as i32);
    connection
        .sender
        .send(notify("exit", serde_json::Value::Null))
        .unwrap();
    handle.join().expect("server thread").expect("clean exit");
}

/// the runtime-statistics document reports the **last**
/// workspace/diagnostic pull's scope, and says "no pull has run" before one
/// does — a hidden target bound is now visible, and an unmeasured bound is not
/// published as a zero.
#[test]
fn the_runtime_statistics_report_the_last_workspace_pull_scope() {
    let (_temp, connection, handle) = start_server();
    initialize(&connection);

    let before = stats(&connection, 20);
    let field = &before["diagnostics"]["enumerated"];
    assert_eq!(
        field["availability"],
        serde_json::json!("unavailable"),
        "no pull has run: {field}"
    );
    assert!(
        field["reason"]
            .as_str()
            .unwrap()
            .contains("no workspace/diagnostic pull"),
        "{field}"
    );

    let _document_uri = open_fixture(&connection);
    connection
        .sender
        .send(request(
            21,
            "workspace/diagnostic",
            lsp_types::WorkspaceDiagnosticParams {
                identifier: None,
                previous_result_ids: Vec::new(),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let _ = receive_response(&connection, 21);

    let after = stats(&connection, 22);
    let value = |field: &str| {
        after["diagnostics"][field]["value"]
            .as_u64()
            .unwrap_or_else(|| panic!("diagnostics.{field} is measured: {after}"))
    };
    let enumerated = value("enumerated");
    let planned = value("planned");
    let checked = value("checked");
    assert_eq!(value("truncated"), 0, "the fixture is far below the bound");
    assert!(enumerated >= 1, "the project enumerated its check targets");
    assert_eq!(
        planned,
        after["diagnostics"]["planned"]["value"].as_u64().unwrap()
    );
    assert!(
        checked >= 1 && checked == planned,
        "every planned target answered: planned={planned} checked={checked}"
    );
    assert!(
        planned < 2048,
        "the fixture never reaches MAX_WORKSPACE_TARGETS: {after}"
    );
    shutdown(&connection, handle);
}

#[test]
fn incremental_changes_and_workspace_diagnostics_follow_document_lifecycle() {
    let (_temp, connection, handle) = start_server();
    initialize(&connection);
    let document_uri = open_fixture(&connection);

    connection
        .sender
        .send(request(
            10,
            "workspace/diagnostic",
            lsp_types::WorkspaceDiagnosticParams {
                identifier: None,
                previous_result_ids: Vec::new(),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 10);
    let report: lsp_types::WorkspaceDiagnosticReportResult =
        serde_json::from_value(response.response_result.unwrap()).unwrap();
    let first_result_id = match report {
        lsp_types::WorkspaceDiagnosticReportResult::Report(report) => match report.items.as_slice()
        {
            [lsp_types::WorkspaceDocumentDiagnosticReport::Full(item)] => {
                assert_eq!(item.version, Some(1));
                item.full_document_diagnostic_report
                    .result_id
                    .clone()
                    .expect("workspace result id")
            }
            other => panic!("expected one full workspace report, got {other:?}"),
        },
        other => panic!("expected workspace report, got {other:?}"),
    };

    connection
        .sender
        .send(request(
            11,
            "workspace/diagnostic",
            lsp_types::WorkspaceDiagnosticParams {
                identifier: None,
                previous_result_ids: vec![lsp_types::PreviousResultId {
                    uri: uri(&document_uri),
                    value: first_result_id.clone(),
                }],
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 11);
    let report: lsp_types::WorkspaceDiagnosticReportResult =
        serde_json::from_value(response.response_result.unwrap()).unwrap();
    match report {
        lsp_types::WorkspaceDiagnosticReportResult::Report(report) => match report.items.as_slice()
        {
            [lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(item)] => {
                assert_eq!(item.version, Some(1));
                assert_eq!(
                    item.unchanged_document_diagnostic_report.result_id,
                    first_result_id
                );
            }
            other => panic!("expected one unchanged workspace report, got {other:?}"),
        },
        other => panic!("expected workspace report, got {other:?}"),
    }

    connection
        .sender
        .send(notify(
            "textDocument/didChange",
            lsp_types::DidChangeTextDocumentParams {
                text_document: lsp_types::VersionedTextDocumentIdentifier {
                    uri: uri(&document_uri),
                    version: 2,
                },
                content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: "const changed = 1;\n".to_string(),
                }],
            },
        ))
        .unwrap();
    connection
        .sender
        .send(request(
            12,
            "textDocument/diagnostic",
            lsp_types::DocumentDiagnosticParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&document_uri),
                },
                identifier: None,
                previous_result_id: Some(first_result_id.clone()),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 12);
    let report: lsp_types::DocumentDiagnosticReportResult =
        serde_json::from_value(response.response_result.unwrap()).unwrap();
    match report {
        lsp_types::DocumentDiagnosticReportResult::Report(
            lsp_types::DocumentDiagnosticReport::Full(item),
        ) => {
            assert_ne!(
                item.full_document_diagnostic_report.result_id.as_deref(),
                Some(first_result_id.as_str())
            );
            assert!(item.full_document_diagnostic_report.items.is_empty());
        }
        other => panic!("expected changed full document report, got {other:?}"),
    }

    connection
        .sender
        .send(notify(
            "textDocument/didClose",
            lsp_types::DidCloseTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&document_uri),
                },
            },
        ))
        .unwrap();
    connection
        .sender
        .send(request(
            13,
            "workspace/diagnostic",
            lsp_types::WorkspaceDiagnosticParams {
                identifier: None,
                previous_result_ids: Vec::new(),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 13);
    let report: lsp_types::WorkspaceDiagnosticReportResult =
        serde_json::from_value(response.response_result.unwrap()).unwrap();
    // A **closed** project file is still a check target of the project, so the
    // workspace pull reports it. Its `version` is `None` — the
    // protocol's way of saying "not open" — and its report carries the
    // workspace-namespace id a later pull can match.
    let closed_result_id = match report {
        lsp_types::WorkspaceDiagnosticReportResult::Report(report) => {
            match report.items.as_slice() {
                [lsp_types::WorkspaceDocumentDiagnosticReport::Full(item)] => {
                    assert_eq!(
                        item.uri.as_str(),
                        document_uri.as_str(),
                        "the closed project target is still reported"
                    );
                    assert_eq!(item.version, None, "the file is not open");
                    item.full_document_diagnostic_report
                        .result_id
                        .clone()
                        .expect("the closed target keeps a stable result id")
                }
                other => panic!("expected one full report for the closed target, got {other:?}"),
            }
        }
        other => panic!("expected workspace report, got {other:?}"),
    };

    // …and a repeat pull with that id is the protocol's `Unchanged`: the closed
    // target round-trips through `previousResultIds` exactly like an open one.
    connection
        .sender
        .send(request(
            14,
            "workspace/diagnostic",
            lsp_types::WorkspaceDiagnosticParams {
                identifier: None,
                previous_result_ids: vec![lsp_types::PreviousResultId {
                    uri: uri(&document_uri),
                    value: closed_result_id,
                }],
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 14);
    let report: lsp_types::WorkspaceDiagnosticReportResult =
        serde_json::from_value(response.response_result.unwrap()).unwrap();
    match report {
        lsp_types::WorkspaceDiagnosticReportResult::Report(report) => {
            match report.items.as_slice() {
                [lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(item)] => {
                    assert_eq!(item.version, None);
                }
                other => panic!("expected one unchanged report, got {other:?}"),
            }
        }
        other => panic!("expected workspace report, got {other:?}"),
    }

    shutdown(&connection, handle);
}

/// The URI a workspace document report names, in either protocol shape.
fn workspace_report_uri(report: &lsp_types::WorkspaceDocumentDiagnosticReport) -> &str {
    match report {
        lsp_types::WorkspaceDocumentDiagnosticReport::Full(report) => report.uri.as_str(),
        lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(report) => report.uri.as_str(),
    }
}

/// An open configuration buffer is the workspace pull's configuration half
/// its own report, with the configuration namespace's
/// `resultId`, is appended to the source targets, and a repeat pull holding that
/// id answers `Unchanged` — exactly the document pull's identity rule.
#[test]
fn an_open_configuration_buffer_is_reported_by_the_workspace_pull() {
    let (_temp, connection, handle) = start_server();
    initialize(&connection);
    let _source = open_fixture(&connection);

    let path = fixture_project().join("entry/src/main/module.json5");
    let config_uri = path_to_uri(&path);
    let text = std::fs::read_to_string(&path).expect("fixture manifest");
    connection
        .sender
        .send(notify(
            "textDocument/didOpen",
            lsp_types::DidOpenTextDocumentParams {
                text_document: lsp_types::TextDocumentItem {
                    uri: uri(&config_uri),
                    language_id: "json5".to_string(),
                    version: 1,
                    text,
                },
            },
        ))
        .unwrap();

    let pull = |id: i32, previous: Vec<lsp_types::PreviousResultId>| {
        connection
            .sender
            .send(request(
                id,
                "workspace/diagnostic",
                lsp_types::WorkspaceDiagnosticParams {
                    identifier: None,
                    previous_result_ids: previous,
                    work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                    partial_result_params: lsp_types::PartialResultParams::default(),
                },
            ))
            .unwrap();
        let response = receive_response(&connection, id);
        let report: lsp_types::WorkspaceDiagnosticReportResult =
            serde_json::from_value(response.response_result.unwrap()).unwrap();
        let lsp_types::WorkspaceDiagnosticReportResult::Report(report) = report else {
            panic!("the workspace pull answers a report");
        };
        report.items
    };

    let items = pull(30, Vec::new());
    let configuration_id = items
        .iter()
        .find_map(|report| match report {
            lsp_types::WorkspaceDocumentDiagnosticReport::Full(report)
                if report.uri.as_str() == config_uri =>
            {
                assert_eq!(report.version, Some(1), "the open buffer's version");
                report.full_document_diagnostic_report.result_id.clone()
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("the open configuration buffer is in the report: {items:?}"));

    let items = pull(
        31,
        vec![lsp_types::PreviousResultId {
            uri: uri(&config_uri),
            value: configuration_id.clone(),
        }],
    );
    match items
        .iter()
        .find(|report| workspace_report_uri(report) == config_uri)
    {
        Some(lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(report)) => {
            assert_eq!(
                report.unchanged_document_diagnostic_report.result_id, configuration_id,
                "the held configuration id names this report"
            );
        }
        other => {
            panic!("a held configuration id is answered Unchanged, got {other:?} in {items:?}")
        }
    }

    shutdown(&connection, handle);
}

/// The items of a `textDocument/completion` answer, asserting the protocol's
/// `CompletionList` shape and that the list is authoritative.
///
/// `initialize` has preloaded this fixture and nothing in it truncates, so the
/// honest verdict is `isIncomplete: false` — the server must not send the flag
/// optimistically, and this asserts it is really derived
/// (`features::completion::completion_outcome`).
fn completion_items(result: serde_json::Value) -> Vec<lsp_types::CompletionItem> {
    assert_eq!(
        result["isIncomplete"],
        serde_json::json!(false),
        "a preloaded, untruncated completion list is authoritative"
    );
    serde_json::from_value(result["items"].clone()).expect("completion items")
}

#[test]
fn completion_round_trip_offers_scope_symbols_and_keywords() {
    let (_temp, connection, handle) = start_server();
    initialize(&connection);
    let document_uri = open_fixture(&connection);

    const SOURCE: &str = "const limit = 1;\nfunction bump(): number {\n  return limit;\n}\n";
    connection
        .sender
        .send(notify(
            "textDocument/didChange",
            lsp_types::DidChangeTextDocumentParams {
                text_document: lsp_types::VersionedTextDocumentIdentifier {
                    uri: uri(&document_uri),
                    version: 2,
                },
                content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: SOURCE.to_string(),
                }],
            },
        ))
        .unwrap();

    // Completion at end of file (plain scope context, empty prefix).
    connection
        .sender
        .send(request(
            40,
            "textDocument/completion",
            lsp_types::CompletionParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: lsp_types::Position {
                        line: 4,
                        character: 0,
                    },
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
                context: None,
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 40);
    let items = completion_items(response.response_result.expect("completion result"));
    let bump = items
        .iter()
        .find(|item| label_head(&item.label) == "bump")
        .expect("scope symbol completed");
    assert_eq!(bump.kind, Some(lsp_types::CompletionItemKind::FUNCTION));
    assert_eq!(bump.detail.as_deref(), Some("function"));
    let keyword = items
        .iter()
        .find(|item| item.label == "function")
        .expect("keyword completed");
    assert_eq!(keyword.kind, Some(lsp_types::CompletionItemKind::KEYWORD));

    // Completion directly after the `function` keyword filters to exactly
    // that keyword (no scope symbol shares the prefix).
    connection
        .sender
        .send(request(
            41,
            "textDocument/completion",
            lsp_types::CompletionParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: lsp_types::Position {
                        line: 1,
                        character: 8,
                    },
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
                context: None,
            },
        ))
        .unwrap();
    let response = receive_response(&connection, 41);
    let filtered = completion_items(response.response_result.expect("completion result"));
    assert_eq!(
        filtered,
        vec![lsp_types::CompletionItem {
            label: "function".to_string(),
            kind: Some(lsp_types::CompletionItemKind::KEYWORD),
            detail: Some("keyword".to_string()),
            text_edit: Some(lsp_types::CompletionTextEdit::Edit(lsp_types::TextEdit {
                range: lsp_types::Range {
                    start: lsp_types::Position {
                        line: 1,
                        character: 0,
                    },
                    end: lsp_types::Position {
                        line: 1,
                        character: 8,
                    },
                },
                new_text: "function".to_string(),
            })),
            ..lsp_types::CompletionItem::default()
        }]
    );

    shutdown(&connection, handle);
}

/// The memory protocol names an object literal's **property symbol**
/// (`R0-OBJECT-PROPERTY-SYMBOL`): definition at the access names the key,
/// references at the key include the access, and rename rewrites exactly those
/// two tokens — the protocol-level twin of the stdio-session test.
#[test]
fn an_object_property_symbol_round_trips_definition_references_and_rename() {
    let (_temp, connection, handle) = start_server();
    initialize(&connection);
    let document_uri = open_fixture(&connection);

    const SOURCE: &str = "const o = { pick: 1 };\nconst v = o.pick;\n";
    connection
        .sender
        .send(notify(
            "textDocument/didChange",
            lsp_types::DidChangeTextDocumentParams {
                text_document: lsp_types::VersionedTextDocumentIdentifier {
                    uri: uri(&document_uri),
                    version: 2,
                },
                content_changes: vec![lsp_types::TextDocumentContentChangeEvent {
                    range: None,
                    range_length: None,
                    text: SOURCE.to_string(),
                }],
            },
        ))
        .unwrap();

    let position = |line: u32, character: u32| lsp_types::Position { line, character };
    let range = |start: (u32, u32), end: (u32, u32)| lsp_types::Range {
        start: position(start.0, start.1),
        end: position(end.0, end.1),
    };
    let location = |range: lsp_types::Range| lsp_types::Location {
        uri: uri(&document_uri),
        range,
    };
    let key = range((0, 12), (0, 16));
    let access = range((1, 12), (1, 16));

    // definition at the access names the literal's key.
    connection
        .sender
        .send(request(
            50,
            "textDocument/definition",
            lsp_types::GotoDefinitionParams {
                text_document_position_params: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(1, 12),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let resolved: Option<lsp_types::GotoDefinitionResponse> = serde_json::from_value(
        receive_response(&connection, 50)
            .response_result
            .expect("definition result"),
    )
    .unwrap();
    assert_eq!(
        resolved,
        Some(lsp_types::GotoDefinitionResponse::Array(vec![location(
            key
        )]))
    );

    // references at the key answer the key and the access.
    connection
        .sender
        .send(request(
            51,
            "textDocument/references",
            lsp_types::ReferenceParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(0, 12),
                },
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
                context: lsp_types::ReferenceContext {
                    include_declaration: true,
                },
            },
        ))
        .unwrap();
    let locations: Vec<lsp_types::Location> = serde_json::from_value(
        receive_response(&connection, 51)
            .response_result
            .expect("references result"),
    )
    .unwrap();
    assert_eq!(locations, vec![location(key), location(access)]);

    // rename from the access rewrites exactly those two tokens.
    connection
        .sender
        .send(request(
            52,
            "textDocument/rename",
            lsp_types::RenameParams {
                text_document_position: lsp_types::TextDocumentPositionParams {
                    text_document: lsp_types::TextDocumentIdentifier {
                        uri: uri(&document_uri),
                    },
                    position: position(1, 12),
                },
                new_name: "chosen".to_string(),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
            },
        ))
        .unwrap();
    let edit: lsp_types::WorkspaceEdit = serde_json::from_value(
        receive_response(&connection, 52)
            .response_result
            .expect("rename result"),
    )
    .unwrap();
    let mut edits: Vec<(lsp_types::Range, String)> = edit
        .changes
        .expect("changes are keyed per document")
        .into_values()
        .flatten()
        .map(|edit| (edit.range, edit.new_text))
        .collect();
    edits.sort_by_key(|(range, _)| (range.start.line, range.start.character));
    assert_eq!(
        edits,
        vec![(key, "chosen".to_string()), (access, "chosen".to_string())]
    );

    shutdown(&connection, handle);
}

/// One `textDocument/diagnostic` pull, as the raw protocol result.
fn pull_document_report(
    connection: &Connection,
    id: i32,
    document_uri: &str,
    previous_result_id: Option<&str>,
) -> serde_json::Value {
    connection
        .sender
        .send(request(
            id,
            "textDocument/diagnostic",
            lsp_types::DocumentDiagnosticParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(document_uri),
                },
                identifier: None,
                previous_result_id: previous_result_id.map(str::to_string),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    receive_response(connection, id)
        .response_result
        .expect("a document diagnostic report")
}

/// `textDocument/diagnostic`'s closed-buffer policy: a source
/// document the client has no buffer for publishes **no** document
/// diagnostics, even though the project preload has published its text and the
/// workspace entry reports the same file as a check target.
///
/// The answer is a full empty report without a result id — never `Unchanged`,
/// because a closed buffer is not the statement the client cached. Mutation
/// evidence: answering the closed document from its published input (the
/// `ClosedBuffer::PublishedInput` arm) turns the first pull into a full report
/// with an id and the fixture's duplicate-const items, and the second into
/// `Unchanged` for that id.
#[test]
fn a_closed_source_document_publishes_no_document_diagnostics() {
    let (_temp, connection, handle) = start_server();
    initialize(&connection);
    let document_uri = path_to_uri(&fixture_project().join("entry/src/main/ets/pages/Index.ets"));

    // The preload published this file and it is a project check target, so the
    // empty answer below is the buffer rule and not "the server never read it".
    connection
        .sender
        .send(request(
            60,
            "workspace/diagnostic",
            lsp_types::WorkspaceDiagnosticParams {
                identifier: None,
                previous_result_ids: Vec::new(),
                work_done_progress_params: lsp_types::WorkDoneProgressParams::default(),
                partial_result_params: lsp_types::PartialResultParams::default(),
            },
        ))
        .unwrap();
    let report: lsp_types::WorkspaceDiagnosticReportResult = serde_json::from_value(
        receive_response(&connection, 60)
            .response_result
            .expect("workspace report"),
    )
    .unwrap();
    let lsp_types::WorkspaceDiagnosticReportResult::Report(report) = report else {
        panic!("expected a workspace report");
    };
    let published = report.items.iter().find_map(|item| match item {
        lsp_types::WorkspaceDocumentDiagnosticReport::Full(item)
            if item.uri.as_str() == document_uri =>
        {
            Some(item.version)
        }
        lsp_types::WorkspaceDocumentDiagnosticReport::Unchanged(item)
            if item.uri.as_str() == document_uri =>
        {
            Some(item.version)
        }
        _ => None,
    });
    assert_eq!(
        published,
        Some(None),
        "the fixture file is a published project target with no open buffer — \
         that is the state under test"
    );

    // An editor buffer does answer, with its own id and its diagnostics.
    let open_uri = open_fixture(&connection);
    let open = pull_document_report(&connection, 61, &open_uri, None);
    assert_eq!(open["kind"], serde_json::json!("full"), "{open}");
    let result_id = open["resultId"]
        .as_str()
        .expect("an open source document carries a result id")
        .to_string();
    assert!(
        !open["items"]
            .as_array()
            .expect("items are an array")
            .is_empty(),
        "the fixture has duplicate-const findings: {open}"
    );

    // …and the same answer comes back as `Unchanged` while it stays open.
    let unchanged = pull_document_report(&connection, 62, &open_uri, Some(&result_id));
    assert_eq!(
        unchanged["kind"],
        serde_json::json!("unchanged"),
        "{unchanged}"
    );
    assert_eq!(
        unchanged["resultId"],
        serde_json::json!(result_id),
        "{unchanged}"
    );

    connection
        .sender
        .send(notify(
            "textDocument/didClose",
            lsp_types::DidCloseTextDocumentParams {
                text_document: lsp_types::TextDocumentIdentifier {
                    uri: uri(&open_uri),
                },
            },
        ))
        .unwrap();

    // Closed: the closed-buffer policy answers nothing — a full report with no
    // result id and no items, even though the client offers the id it holds.
    for (id, previous) in [(63, None), (64, Some(result_id.as_str()))] {
        let closed = pull_document_report(&connection, id, &open_uri, previous);
        assert_eq!(closed["kind"], serde_json::json!("full"), "{closed}");
        assert!(
            closed["resultId"].is_null(),
            "a closed source document carries no result id: {closed}"
        );
        assert_eq!(
            closed["items"],
            serde_json::json!([]),
            "a closed source document publishes no diagnostics: {closed}"
        );
    }

    shutdown(&connection, handle);
}

/// The declaration name an item's label starts with: a rendered scope label
/// keeps the plain name first (`bump(): void`).
fn label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}
