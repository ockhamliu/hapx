//! Capability negotiation (design §15 M0/M1): only implemented features are
//! advertised.
//!
//! # The advertised set, and why each entry is here
//!
//! * `textDocumentSync` — incremental open/change/close; the server owns
//!   versioned document state and applies deltas.
//! * `diagnosticProvider` — pull diagnostics for documents and workspace, with
//!   `identifier: "arkts"`. The **same** provider serves ArkTS and JSON/JSON5;
//!   the document-kind router decides which pipeline answers a URI, so no second
//!   provider or registration exists. `interFileDependencies` and
//!   `workspaceDiagnostics` are true because resource/schema answers depend on
//!   the load-time model, and `workspace/diagnostic` really enumerates the
//!   project's check targets, not only open buffers.
//!
//!   `workDoneProgress` stays unadvertised (the default `None`): this server
//!   never creates a progress token. It reports on a token the **client** put in
//!   the request (`workDoneToken`) and streams partial results under the
//!   client's `partialResultToken`.
//! * `documentSymbol`/`foldingRange` — the ArkTS in-file outline, advertised
//!   globally because LSP 3.17 has no per-language static selector. The
//!   configuration pipeline produces no outline of its own, and a non-source
//!   buffer keeps the two features' historical direct-parse answer
//!   (`features::document_symbol`/`features::folding`) rather than a
//!   document-kind route.
//! * `selectionRange`/`linkedEditingRange` — the same in-file CST, as caret
//!   queries: selection expansion and the provable label pairs
//!   (`features::selection`). Both are source-language capabilities answered
//!   only for an open buffer, so `.json`/`.json5` and closed documents answer
//!   `null` rather than an invented selection model.
//! * `documentLink` — complete links over the frozen resolution facts: the
//!   static import/export specifiers, the proven configuration paths and the
//!   resolved `$r`/`$rawfile`/`sys.*`/`$type:name` references. Links are
//!   returned complete, so no `documentLink/resolve` is advertised or served.
//! * `declaration`, `typeDefinition`, `implementation` — the shared semantic
//!   navigation targets, advertised with their handlers and tests:
//!   alias spellings, nominal type declarations and proven implementations.
//! * `inlayHint` — the shared inference answer's local-binding types and
//!   declared call-parameter names, bounded per request and silent wherever the
//!   shared query cannot prove a definite fact. Its
//!   `inlayHint/resolve` attaches the selected declaration's signature tooltip
//!   only for the hint the current revision still produces.
//! * `definition`, `references`, `documentHighlight`, `hover`, `rename`,
//!   `signatureHelp`, `completion`, `codeAction` — the ArkTS capabilities. The
//!   router extends `definition`/`hover`/`completion` to JSON/JSON5 (config
//!   schema answers and resource references) and answers them empty for a
//!   document no pipeline claims. `references`, `rename` (with
//!   `prepareRename`) and `signatureHelp` are source-language capabilities: the
//!   configuration pipeline owns no source parse for them, so they answer empty
//!   for `.json`/`.json5`, while an open unclaimed buffer keeps the ArkTS answer
//!   the host declares on open.
//! * `documentFormattingProvider`/`documentRangeFormattingProvider` — the shared
//!   source and configuration formatters, routed by the same
//!   document-kind router. They are advertised globally because LSP 3.17 has no
//!   per-language static formatter selector; unsupported documents (including
//!   XML) answer `[]`. `documentOnTypeFormattingProvider` and `rangesFormatting`
//!   stay unadvertised because neither is implemented.
//! * `completion.triggerCharacters` is exactly the four characters this server
//!   answers candidates on: `"."` for ArkTS member access and an ETS
//!   `$r('app.string.` resource segment; `/` and `@` for a static module
//!   specifier (`./sub`, a package sub-path, a scoped package or an SDK
//!   `@kit.`/`@ohos.` name); and `"\""` for a JSON/JSON5 quoted property key or
//!   string value. Nothing else is advertised: `$r('` is a string literal
//!   (identifier characters already trigger implicit completion), and a trigger
//!   this server did not answer on would make the client ask a question that
//!   yields nothing. The `"` trigger also fires on ArkTS string literals, where
//!   the request answers empty; that editor behaviour is awaiting GUI
//!   acceptance (`docs/arkts-lsp.md`).
//! * `completionItem/resolve` — ArkTS cross-file candidates defer their
//!   documentation; configuration items are returned complete.
//! * `codeAction` — the one kind produced (`quickfix`), with no `resolve` step
//!   because actions are returned complete.
//! * `executeCommandProvider` — the namespaced command ids from
//!   [`commands::COMMANDS`], served by the request table. The command set is
//!   advertised exactly so a generic client can discover the explicit reload
//!   without hard-coding a protocol-external request.
//!
//! # Negotiation
//!
//! [`capabilities`] takes the client's `initialize` capabilities. Two claims are
//! negotiated there, and the document-sync claims are settled from the catalog:
//!
//! * **Position encoding** — this server speaks UTF-16 only
//!   ([`SUPPORTED_POSITION_ENCODINGS`]). LSP 3.17 makes UTF-16 mandatory (a
//!   client missing it may assume UTF-16), so the server's only supported
//!   encoding is also the guaranteed answer: the first encoding the client offers
//!   that this server implements, else UTF-16. It never advertises an encoding it
//!   cannot keep.
//! * **Hover markup** — [`negotiate_hover_markup`] reads
//!   `textDocument.hover.contentFormat`: the first format the client offers that
//!   this server can render, else Markdown
//!   (the protocol default). It is a client capability and is not advertised
//!   back; the chosen kind is declared on each `Hover` answer.
//! * **Document sync** — settled from [`catalog::DOCUMENT_SYNC`], not from a
//!   client preference: the open/close/change/save claims are the record the
//!   coverage document renders, so the wire declaration and the
//!   `textDocument/did*` statuses cannot disagree. `save` is declared because
//!   the didSave handler exists, with `includeText = false` because that handler
//!   republishes the server's own overlay.
//! * **File operations** — [`supports_will_rename`] reads
//!   `workspace.fileOperations.willRename`. Only a client that opted in
//!   receives the static `workspace.fileOperations.willRename` filters; the
//!   request itself stays in the handler table either way, so a client that
//!   sends the standard request directly is answered. No dynamic
//!   `client/registerCapability` request is sent for this capability. The
//!   shared `hapx lsp-host` technical preview serves no file operations.
//!
//! Everything else is advertised unconditionally; the remaining client capability
//! gates belong to the features that evaluate them (e.g.
//! `workspace.didChangeWatchedFiles` gates the watcher registration).

use lsp_types::{
    ClientCapabilities, CodeActionKind, CodeActionOptions, CodeActionProviderCapability,
    DiagnosticOptions, DiagnosticServerCapabilities, DocumentLinkOptions, ExecuteCommandOptions,
    FileOperationFilter, FileOperationPattern, FileOperationPatternKind,
    FileOperationRegistrationOptions, HoverProviderCapability, MarkupKind, OneOf,
    PositionEncodingKind, SaveOptions, SemanticTokensFullOptions, SemanticTokensOptions,
    SemanticTokensServerCapabilities, ServerCapabilities, TextDocumentSyncCapability,
    TextDocumentSyncKind, TextDocumentSyncOptions, TextDocumentSyncSaveOptions,
    WorkspaceFileOperationsServerCapabilities, WorkspaceSymbolOptions,
};
use serde::Serialize;

use super::catalog;
use super::commands;

/// The position encodings this server implements.
///
/// UTF-16 only: every offset the document store, the parser and the feature
/// layer speak is a UTF-16 code unit, and UTF-8/UTF-32 support is an explicit
/// non-goal. This is the set [`negotiate_position_encoding`] filters the
/// client's offer through.
pub const SUPPORTED_POSITION_ENCODINGS: &[PositionEncodingKind] = &[PositionEncodingKind::UTF16];

/// The position encoding for a session with these client capabilities.
///
/// The first encoding the client offers that this server implements, else
/// UTF-16. UTF-16 is the LSP 3.17 mandatory default, so a client that offers
/// only unknown or unimplemented encodings (or nothing at all) still gets an
/// encoding both sides support, and the server never advertises one it cannot
/// keep.
pub fn negotiate_position_encoding(client: &ClientCapabilities) -> PositionEncodingKind {
    client
        .general
        .as_ref()
        .and_then(|general| general.position_encodings.as_ref())
        .and_then(|offered| {
            offered
                .iter()
                .find(|encoding| SUPPORTED_POSITION_ENCODINGS.contains(encoding))
        })
        .cloned()
        .unwrap_or(PositionEncodingKind::UTF16)
}

/// The hover markup kind for a session with these client capabilities
///
/// The **first** format the client offers that this server can render, in the
/// client's own preference order: `markdown` and `plaintext` are both
/// implemented, so the client's first supported choice is kept rather than a
/// server preference. A client that names no format (or only one this server
/// cannot render) gets Markdown, which LSP 3.17 defines as the default
/// (`["markdown", "plaintext"]`).
///
/// The kind is a per-answer `MarkupContent.kind`, not a server capability, so
/// nothing about the advertised set depends on it.
pub fn negotiate_hover_markup(client: &ClientCapabilities) -> MarkupKind {
    client
        .text_document
        .as_ref()
        .and_then(|text_document| text_document.hover.as_ref())
        .and_then(|hover| hover.content_format.as_ref())
        .and_then(|offered| {
            offered
                .iter()
                .find(|format| matches!(format, MarkupKind::Markdown | MarkupKind::PlainText))
        })
        .cloned()
        .unwrap_or(MarkupKind::Markdown)
}

/// Whether a client announced `workspaceSymbol/resolve` support for the
/// location range (`workspace.symbol.resolveSupport`, LSP 3.17).
///
/// Only a client that named `location.range` (or the broader `location`) may
/// receive an initial workspace symbol with a URI and no range; one that did
/// not must get full locations, because it will never send the resolve request.
pub fn supports_workspace_symbol_location_resolve(client: &ClientCapabilities) -> bool {
    client
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.symbol.as_ref())
        .and_then(|symbol| symbol.resolve_support.as_ref())
        .is_some_and(|support| {
            support
                .properties
                .iter()
                .any(|property| property == "location.range" || property == "location")
        })
}

/// The file-name pattern the server asks file-rename operations about.
///
/// One glob covers every source extension the parser knows (`.ets`, `.ts`,
/// `.js`, with `.d.ets`/`.d.ts` covered by the same suffixes). The request is
/// still answered from the file table, so a `.json`/`.json5` rename is ignored
/// without ever asking for it.
pub const WILL_RENAME_FILE_GLOB: &str = "**/*.{ets,ts,js}";

/// Whether the client opted into sending `workspace/willRenameFiles` requests
/// (LSP 3.17 `workspace.fileOperations.willRename`).
///
/// Only a client that announced this receives the server's static
/// `workspace.fileOperations.willRename` filters. The handler itself is always
/// served: a client that sends the standard request without announcing the
/// capability still gets the answer. The advertisement is what the client
/// opted into, not a precondition for answering.
pub fn supports_will_rename(client: &ClientCapabilities) -> bool {
    client
        .workspace
        .as_ref()
        .and_then(|workspace| workspace.file_operations.as_ref())
        .and_then(|operations| operations.will_rename)
        .unwrap_or(false)
}

/// The static `workspace.fileOperations.willRename` filters this server
/// advertises: file renames of the source extensions, in the `file` scheme.
fn will_rename_registration() -> lsp_types::FileOperationRegistrationOptions {
    FileOperationRegistrationOptions {
        filters: vec![FileOperationFilter {
            scheme: Some("file".to_string()),
            pattern: FileOperationPattern {
                glob: WILL_RENAME_FILE_GLOB.to_string(),
                matches: Some(FileOperationPatternKind::File),
                options: None,
            },
        }],
    }
}

/// The `initialize` capabilities on the LSP 3.17 wire.
///
/// `lsp-types 0.97` carries every `typeHierarchy/*` request and registration
/// type but has no `ServerCapabilities::type_hierarchy_provider` field. This
/// wrapper flattens the library type and adds that **standard** 3.17 field, so
/// the server declares the capability in `initialize` instead of putting it in
/// `experimental` or reporting a capability it cannot express.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerCapabilitiesWire {
    #[serde(flatten)]
    pub base: ServerCapabilities,
    /// `typeHierarchyProvider?: boolean | TypeHierarchyOptions` (LSP 3.17).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_hierarchy_provider: Option<bool>,
}

impl std::ops::Deref for ServerCapabilitiesWire {
    type Target = ServerCapabilities;

    fn deref(&self) -> &ServerCapabilities {
        &self.base
    }
}

/// The `initialize` result on the wire: the capabilities above plus the
/// server identity.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResultWire {
    pub capabilities: ServerCapabilitiesWire,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_info: Option<lsp_types::ServerInfo>,
}

/// Build the M0/M1 capability set:
///
/// * incremental text sync (open/change/close);
/// * pull diagnostics for documents and workspace (full/unchanged), the
///   workspace form bounded, cancellable and pageable;
/// * whole-document and range formatting, over the shared source/configuration
///   backends;
/// * document symbols;
/// * folding ranges;
/// * selection ranges and linked editing ranges over that same CST;
/// * go-to-definition, references, and hover over the in-file model;
/// * document highlight, computed from the same resolved occurrence set, so
///   the file's own occurrences of the caret symbol carry their read/write/
///   text kind;
/// * rename (with `prepareRename`), signature help, and completion over that
///   same model, plus `completionItem/resolve` for the cross-file candidates
///   that defer their documentation/detail;
/// * automatic import, unused write-only declaration removal, and SDK exception
///   quickfixes: the advertised code action kind list is exactly `quickfix`
///   and no `codeAction/resolve` step is advertised because every action is
///   returned complete;
/// * semantic tokens for a full document plus the `range` and `full/delta`
///   refinements, with the legend
///   [`crate::features::semantic_tokens::legend`] publishes. `range` is
///   advertised because the range request is served over the same absolute
///   token model, and `full` is advertised as the delta refinement because
///   `textDocument/semanticTokens/full/delta` is served from the session's
///   bounded cache with a full fallback.
/// * type hierarchy — `textDocument/prepareTypeHierarchy` and the two edge
///   requests over the shared nominal heritage model, declared
///   through the standard 3.17 `typeHierarchyProvider` field.
pub fn capabilities(client: &ClientCapabilities) -> ServerCapabilitiesWire {
    let sync = catalog::DOCUMENT_SYNC;
    let text_document_sync = TextDocumentSyncCapability::Options(TextDocumentSyncOptions {
        open_close: Some(sync.open_close),
        change: sync
            .incremental
            .then_some(TextDocumentSyncKind::INCREMENTAL),
        save: sync.save_include_text.map(|include_text| {
            TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                include_text: Some(include_text),
            })
        }),
        ..TextDocumentSyncOptions::default()
    });
    let diagnostic_provider = DiagnosticServerCapabilities::Options(DiagnosticOptions {
        identifier: Some("arkts".to_string()),
        inter_file_dependencies: true,
        workspace_diagnostics: true,
        work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
    });
    let base = ServerCapabilities {
        position_encoding: Some(negotiate_position_encoding(client)),
        text_document_sync: Some(text_document_sync),
        diagnostic_provider: Some(diagnostic_provider),
        workspace: Some(lsp_types::WorkspaceServerCapabilities {
            workspace_folders: Some(lsp_types::WorkspaceFoldersServerCapabilities {
                supported: Some(true),
                change_notifications: Some(OneOf::Left(true)),
            }),
            // Both sides opt in: the client by announcing
            // `workspace.fileOperations.willRename`, the server by these
            // static filters. No dynamic registration request is sent, so
            // the client capability `dynamicRegistration` changes nothing.
            file_operations: supports_will_rename(client).then(|| {
                WorkspaceFileOperationsServerCapabilities {
                    will_rename: Some(will_rename_registration()),
                    ..WorkspaceFileOperationsServerCapabilities::default()
                }
            }),
        }),
        execute_command_provider: Some(ExecuteCommandOptions {
            // The advertised list is exactly the shared command table; the
            // handler rejects every other id with `InvalidParams`, so a client
            // never discovers a command this server does not serve.
            commands: commands::COMMANDS
                .iter()
                .map(|command| (*command).to_string())
                .collect(),
            work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
        }),
        document_formatting_provider: Some(OneOf::Left(true)),
        document_range_formatting_provider: Some(OneOf::Left(true)),
        document_symbol_provider: Some(OneOf::Left(true)),
        // Document links are returned complete: `resolve_provider: false` is the
        // wire claim that the server has no `documentLink/resolve` handler, and
        // the dispatcher's symmetry test proves the method is not served.
        document_link_provider: Some(DocumentLinkOptions {
            resolve_provider: Some(false),
            work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
        }),
        folding_range_provider: Some(lsp_types::FoldingRangeProviderCapability::Simple(true)),
        selection_range_provider: Some(lsp_types::SelectionRangeProviderCapability::Simple(true)),
        linked_editing_range_provider: Some(
            lsp_types::LinkedEditingRangeServerCapabilities::Simple(true),
        ),
        definition_provider: Some(OneOf::Left(true)),
        declaration_provider: Some(lsp_types::DeclarationCapability::Simple(true)),
        type_definition_provider: Some(lsp_types::TypeDefinitionProviderCapability::Simple(true)),
        implementation_provider: Some(lsp_types::ImplementationProviderCapability::Simple(true)),
        // Inlay hints are returned lightweight but complete: label, kind and
        // padding are final, and `inlayHint/resolve` only attaches the selected
        // declaration's signature as a tooltip for a hint the current snapshot
        // still proves. The handler exists, so the resolve claim is
        // advertised.
        inlay_hint_provider: Some(OneOf::Right(
            lsp_types::InlayHintServerCapabilities::Options(lsp_types::InlayHintOptions {
                resolve_provider: Some(true),
                work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
            }),
        )),
        // Call hierarchy is answered from the shared declaration/occurrence
        // queries: prepare resolves the caret's callable, incoming/outgoing
        // project the same identity. No resolve step exists, so `Simple(true)`
        // is the whole claim.
        call_hierarchy_provider: Some(lsp_types::CallHierarchyServerCapability::Simple(true)),
        references_provider: Some(OneOf::Left(true)),
        document_highlight_provider: Some(OneOf::Left(true)),
        hover_provider: Some(HoverProviderCapability::Simple(true)),
        rename_provider: Some(OneOf::Right(lsp_types::RenameOptions {
            prepare_provider: Some(true),
            work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
        })),
        signature_help_provider: Some(lsp_types::SignatureHelpOptions {
            // The characters a client auto-triggers signature help on: the
            // opening parenthesis of an argument list and a top-level
            // argument separator.
            trigger_characters: Some(vec!["(".to_string(), ",".to_string()]),
            retrigger_characters: None,
            work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
        }),
        completion_provider: Some(lsp_types::CompletionOptions {
            // Four trigger characters, each owned by one answer this server
            // already gives:
            //
            // * `.` — member access on a receiver, and the segments of an ETS
            //   `$r(...)` resource reference.
            // * `/` and `@` — the two characters a static module specifier is
            //   written with: `/` (a relative or package sub-path) and `@` (a
            //   scoped package or an SDK `@kit.`/`@ohos.` name).
            // * `"` — the opening quote of a JSON/JSON5 key or string value,
            //   so configuration completion fires without a manual request.
            //   The tradeoff is deliberate: in an ArkTS file this also fires
            //   on every string literal, where the request answers empty
            //   because the path list needs a character inside the quotes to
            //   filter by. The trigger's editor behaviour is still awaiting
            //   GUI acceptance (see `docs/arkts-lsp.md`).
            //
            // Auto-import candidates carry their complete edit — the
            // identifier replacement *and* the import insertion — in the
            // initial answer; `completionItem/resolve` only fills
            // `detail`/`documentation`, which is what this flag advertises.
            trigger_characters: Some(vec![
                ".".to_string(),
                "/".to_string(),
                "@".to_string(),
                "\"".to_string(),
            ]),
            resolve_provider: Some(true),
            ..lsp_types::CompletionOptions::default()
        }),
        code_action_provider: Some(CodeActionProviderCapability::Options(CodeActionOptions {
            // Exactly the one kind this server produces; `codeAction/resolve`
            // stays unadvertised because actions are returned complete.
            code_action_kinds: Some(vec![CodeActionKind::QUICKFIX]),
            work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
            resolve_provider: None,
        })),
        // Semantic tokens: the legend comes from the one source of truth the
        // encoder reads (`features::semantic_tokens`), so the advertised set
        // and the emitted indices cannot drift. Both refinements are served:
        // `range` by the range-scoped classifier and `full/delta` by the
        // session cache, which legally falls back to `full` when the client's
        // previous result id has no valid base.
        semantic_tokens_provider: Some(SemanticTokensServerCapabilities::SemanticTokensOptions(
            SemanticTokensOptions {
                work_done_progress_options: lsp_types::WorkDoneProgressOptions::default(),
                legend: crate::features::semantic_tokens::legend(),
                range: Some(true),
                full: Some(SemanticTokensFullOptions::Delta { delta: Some(true) }),
            },
        )),
        // Workspace symbols are answered from the compact declaration catalog,
        // which the session prepares in the background; the handler refuses an
        // unproven or unprepared catalog (the request has no
        // `isIncomplete`), so the advertisement is the capability, not a
        // promise of a partial list. Resolve is advertised because
        // `workspaceSymbol/resolve` is handled and a client that supports it
        // gets URI-only initial symbols.
        workspace_symbol_provider: Some(OneOf::Right(WorkspaceSymbolOptions {
            work_done_progress_options: lsp_types::WorkDoneProgressOptions {
                work_done_progress: Some(true),
            },
            resolve_provider: Some(true),
        })),
        ..ServerCapabilities::default()
    };
    ServerCapabilitiesWire {
        base,
        // Type hierarchy is implemented and served: the three
        // methods have handlers, so the capability is a product claim.
        type_hierarchy_provider: Some(true),
    }
}

/// The client-to-server request methods the advertised [`ServerCapabilitiesWire`]
/// promises, derived from the wire structure rather than a hand list.
///
/// Every `ServerCapabilities` field is destructured without `..`, so a field
/// added to the struct is a compile error here until it is mapped to the method
/// it advertises or asserted unadvertised. An absent (`None`) capability omits
/// its method from the returned set, so the coverage audit reports the missing
/// capability against the method name instead of this extractor failing first;
/// a present capability with the wrong shape still panics, because that is an
/// advertising bug the set derivation cannot express as an absence. The
/// returned set is the capability fact the coverage audit and the symmetry test
/// both consume.
#[cfg(test)]
pub(crate) fn advertised_request_methods(
    capabilities: ServerCapabilitiesWire,
) -> Vec<&'static str> {
    let type_hierarchy_provider = capabilities.type_hierarchy_provider;
    let lsp_types::ServerCapabilities {
        position_encoding,
        text_document_sync,
        notebook_document_sync,
        selection_range_provider,
        hover_provider,
        completion_provider,
        signature_help_provider,
        definition_provider,
        type_definition_provider,
        implementation_provider,
        references_provider,
        document_highlight_provider,
        document_symbol_provider,
        workspace_symbol_provider,
        code_action_provider,
        code_lens_provider,
        document_formatting_provider,
        document_range_formatting_provider,
        document_on_type_formatting_provider,
        rename_provider,
        document_link_provider,
        color_provider,
        folding_range_provider,
        declaration_provider,
        execute_command_provider,
        workspace,
        call_hierarchy_provider,
        semantic_tokens_provider,
        moniker_provider,
        linked_editing_range_provider,
        inline_value_provider,
        inlay_hint_provider,
        diagnostic_provider,
        experimental,
    } = capabilities.base;

    let mut advertised: Vec<&str> = Vec::new();
    if let Some(options) = execute_command_provider {
        // The advertised command ids are the shared command table, and the
        // request table serves the one standard method that carries them.
        assert_eq!(
            options.commands,
            commands::COMMANDS
                .iter()
                .map(|command| (*command).to_string())
                .collect::<Vec<_>>(),
            "the advertised command ids are the shared command table"
        );
        advertised.push(commands::EXECUTE_COMMAND_METHOD);
    }
    match &diagnostic_provider {
        Some(lsp_types::DiagnosticServerCapabilities::Options(options)) => {
            // The advertised options are the claims the two diagnostic
            // handlers keep: one identifier, inter-file dependencies
            // (resource/schema answers come from the load-time model), and
            // whole-project workspace diagnostics. The last one is only
            // honest while the workspace handler exists, which the caller's
            // set equality against the handler table enforces.
            assert_eq!(
                options.identifier.as_deref(),
                Some("arkts"),
                "one identifier names this server's diagnostic family"
            );
            assert!(
                options.inter_file_dependencies,
                "a diagnostic answer depends on the load-time model"
            );
            assert!(
                options.workspace_diagnostics,
                "workspace/diagnostic enumerates the project's check targets"
            );
            advertised.push("textDocument/diagnostic");
            advertised.push("workspace/diagnostic");
        }
        Some(other) => panic!("pull diagnostics must be advertised with options: {other:?}"),
        None => {}
    }
    if document_formatting_provider.is_some() {
        advertised.push("textDocument/formatting");
    }
    if document_range_formatting_provider.is_some() {
        advertised.push("textDocument/rangeFormatting");
    }
    if document_symbol_provider.is_some() {
        advertised.push("textDocument/documentSymbol");
    }
    if let Some(lsp_types::DocumentLinkOptions {
        resolve_provider, ..
    }) = document_link_provider
    {
        assert_eq!(
            resolve_provider,
            Some(false),
            "`documentLink/resolve` is not handled, so it must not be advertised"
        );
        advertised.push("textDocument/documentLink");
    }
    if folding_range_provider.is_some() {
        advertised.push("textDocument/foldingRange");
    }
    if selection_range_provider.is_some() {
        advertised.push("textDocument/selectionRange");
    }
    if linked_editing_range_provider.is_some() {
        advertised.push("textDocument/linkedEditingRange");
    }
    match inlay_hint_provider {
        Some(lsp_types::OneOf::Right(lsp_types::InlayHintServerCapabilities::Options(options))) => {
            assert_eq!(
                options.resolve_provider,
                Some(true),
                "`inlayHint/resolve` is handled, so it must be advertised"
            );
            advertised.push("textDocument/inlayHint");
            advertised.push("inlayHint/resolve");
        }
        Some(other) => panic!("inlay hints must be advertised with resolve options: {other:?}"),
        None => {}
    }
    if definition_provider.is_some() {
        advertised.push("textDocument/definition");
    }
    if declaration_provider.is_some() {
        advertised.push("textDocument/declaration");
    }
    if type_definition_provider.is_some() {
        advertised.push("textDocument/typeDefinition");
    }
    if implementation_provider.is_some() {
        advertised.push("textDocument/implementation");
    }
    match call_hierarchy_provider {
        Some(lsp_types::CallHierarchyServerCapability::Simple(true)) => {
            advertised.push("textDocument/prepareCallHierarchy");
            advertised.push("callHierarchy/incomingCalls");
            advertised.push("callHierarchy/outgoingCalls");
        }
        Some(other) => {
            panic!("call hierarchy is handled, so its three requests must be advertised: {other:?}")
        }
        None => {}
    }
    if references_provider.is_some() {
        advertised.push("textDocument/references");
    }
    if document_highlight_provider.is_some() {
        advertised.push("textDocument/documentHighlight");
    }
    if hover_provider.is_some() {
        advertised.push("textDocument/hover");
    }
    match rename_provider {
        Some(lsp_types::OneOf::Right(options)) => {
            advertised.push("textDocument/rename");
            assert_eq!(
                options.prepare_provider,
                Some(true),
                "`prepareRename` is handled, so it must be advertised"
            );
            advertised.push("textDocument/prepareRename");
        }
        Some(other) => panic!("rename must be advertised with prepare options: {other:?}"),
        None => {}
    }
    if signature_help_provider.is_some() {
        advertised.push("textDocument/signatureHelp");
    }
    if let Some(options) = completion_provider {
        advertised.push("textDocument/completion");
        assert_eq!(
            options.resolve_provider,
            Some(true),
            "`completionItem/resolve` is handled, so it must be advertised"
        );
        advertised.push("completionItem/resolve");
    }
    if code_action_provider.is_some() {
        advertised.push("textDocument/codeAction");
    }
    match semantic_tokens_provider {
        // All three semantic-token requests are served, so the capability
        // must advertise exactly them: `range`, the plain full form and the
        // `full/delta` refinement.
        Some(lsp_types::SemanticTokensServerCapabilities::SemanticTokensOptions(options)) => {
            assert_eq!(
                options.range,
                Some(true),
                "`semanticTokens/range` is handled, so it must be advertised"
            );
            advertised.push("textDocument/semanticTokens/range");
            match options.full {
                Some(lsp_types::SemanticTokensFullOptions::Delta { delta: Some(true) }) => {
                    advertised.push("textDocument/semanticTokens/full");
                    advertised.push("textDocument/semanticTokens/full/delta");
                }
                other => panic!(
                    "`full` and its delta refinement are handled, so both must be \
                         advertised: {other:?}"
                ),
            }
            assert_eq!(
                options.legend,
                crate::features::semantic_tokens::legend(),
                "the advertised legend is the encoder's single source of truth"
            );
        }
        Some(other) => panic!("semantic tokens must be advertised with options: {other:?}"),
        None => {}
    }
    match workspace_symbol_provider {
        // The workspace-symbol handler pair is served, so both requests
        // are advertised; `resolve` is only useful because the initial
        // symbols can carry a URI-only location and versioned data.
        Some(lsp_types::OneOf::Right(options)) => {
            assert_eq!(
                options.resolve_provider,
                Some(true),
                "`workspaceSymbol/resolve` is handled, so it must be advertised"
            );
            advertised.push("workspace/symbol");
            advertised.push("workspaceSymbol/resolve");
        }
        Some(other) => panic!("workspace symbols must be advertised with options: {other:?}"),
        None => {}
    }
    // Type hierarchy is not a `ServerCapabilities` field in lsp-types 0.97:
    // the wire wrapper carries the standard 3.17 field. An absent or false
    // field advertises none of the three requests, so they are omitted and the
    // audit reports whichever of them is `Supported`.
    if type_hierarchy_provider == Some(true) {
        advertised.extend([
            "textDocument/prepareTypeHierarchy",
            "typeHierarchy/supertypes",
            "typeHierarchy/subtypes",
        ]);
    }

    // The negotiated position encoding carries no request method, so it is
    // asserted separately: this server implements UTF-16 only.
    assert_eq!(
        position_encoding,
        Some(lsp_types::PositionEncodingKind::UTF16),
        "the one supported position encoding is advertised"
    );

    // Every remaining field: this server does not advertise it. Each is
    // named here so that setting one without mapping it above fails the
    // test rather than advertising a method with no handler.
    // The file-operation capability carries request methods
    // (`workspace/willRenameFiles`) only when the negotiated client support
    // produced the static filters; every other file operation stays absent.
    match workspace
        .as_ref()
        .and_then(|workspace| workspace.file_operations.as_ref())
    {
        Some(lsp_types::WorkspaceFileOperationsServerCapabilities {
            will_rename: Some(options),
            did_create: None,
            will_create: None,
            did_rename: None,
            did_delete: None,
            will_delete: None,
        }) => {
            assert_eq!(
                options.filters.len(),
                1,
                "the one willRename filter covers every source extension"
            );
            assert_eq!(options.filters[0].scheme.as_deref(), Some("file"));
            assert_eq!(options.filters[0].pattern.glob, WILL_RENAME_FILE_GLOB);
            advertised.push("workspace/willRenameFiles");
        }
        Some(other) => panic!(
            "only the negotiated workspace/willRenameFiles file operation is advertised: {other:?}"
        ),
        None => {}
    }
    // The workspace folder capability advertises no request method of its
    // own, so it is asserted here: folder add/remove is served as a
    // notification, and the server plans every context from the folder set.
    match workspace.and_then(|workspace| workspace.workspace_folders) {
        Some(lsp_types::WorkspaceFoldersServerCapabilities {
            supported: Some(true),
            change_notifications: Some(OneOf::Left(true)),
        }) => {}
        other => panic!(
            "workspace folder add/remove is handled as a notification, so the \
             server must advertise exactly that support: {other:?}"
        ),
    }
    let unadvertised = [
        ("notebook_document_sync", notebook_document_sync.is_some()),
        ("code_lens_provider", code_lens_provider.is_some()),
        (
            "document_on_type_formatting_provider",
            document_on_type_formatting_provider.is_some(),
        ),
        ("color_provider", color_provider.is_some()),
        ("moniker_provider", moniker_provider.is_some()),
        ("inline_value_provider", inline_value_provider.is_some()),
        ("experimental", experimental.is_some()),
    ];
    let advertised_but_unsupported: Vec<&str> = unadvertised
        .iter()
        .filter(|(_, set)| *set)
        .map(|(name, _)| *name)
        .collect();
    assert!(
        advertised_but_unsupported.is_empty(),
        "these capabilities are advertised but have no request handler mapped here: \
             {advertised_but_unsupported:?}"
    );

    // The one advertised capability with no request method behind it: the
    // notification-side document sync.
    assert!(
        text_document_sync.is_some(),
        "document sync is advertised and handled on the notification path"
    );

    advertised.sort_unstable();
    advertised
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A client whose only capability is the offered position encodings.
    fn client_with_encodings(encodings: Option<&[&'static str]>) -> ClientCapabilities {
        ClientCapabilities {
            general: Some(lsp_types::GeneralClientCapabilities {
                position_encodings: encodings.map(|list| {
                    list.iter()
                        .map(|tag| PositionEncodingKind::new(tag))
                        .collect()
                }),
                ..lsp_types::GeneralClientCapabilities::default()
            }),
            ..ClientCapabilities::default()
        }
    }

    /// A client whose only capability is the offered hover formats.
    fn client_with_hover_formats(formats: Option<&[MarkupKind]>) -> ClientCapabilities {
        ClientCapabilities {
            text_document: Some(lsp_types::TextDocumentClientCapabilities {
                hover: Some(lsp_types::HoverClientCapabilities {
                    dynamic_registration: None,
                    content_format: formats.map(<[MarkupKind]>::to_vec),
                }),
                ..lsp_types::TextDocumentClientCapabilities::default()
            }),
            ..ClientCapabilities::default()
        }
    }

    /// A client that says nothing gets the protocol's default: Markdown.
    #[test]
    fn a_client_with_no_hover_capability_gets_markdown() {
        assert_eq!(
            negotiate_hover_markup(&ClientCapabilities::default()),
            MarkupKind::Markdown
        );
    }

    /// An empty offered list is still Markdown: LSP 3.17 defines Markdown as
    /// what a client that names nothing supports.
    #[test]
    fn a_client_with_an_empty_hover_format_list_gets_markdown() {
        assert_eq!(
            negotiate_hover_markup(&client_with_hover_formats(Some(&[]))),
            MarkupKind::Markdown
        );
    }

    /// The client's own preference order decides when it offers both: the
    /// first format is the one it would rather read.
    #[test]
    fn the_clients_first_supported_hover_format_is_selected() {
        assert_eq!(
            negotiate_hover_markup(&client_with_hover_formats(Some(&[
                MarkupKind::PlainText,
                MarkupKind::Markdown,
            ]))),
            MarkupKind::PlainText
        );
        assert_eq!(
            negotiate_hover_markup(&client_with_hover_formats(Some(&[
                MarkupKind::Markdown,
                MarkupKind::PlainText,
            ]))),
            MarkupKind::Markdown
        );
    }

    /// An unsupported format is skipped rather than answered with a kind this
    /// server cannot render, whatever its position in the list.
    #[test]
    fn an_unsupported_hover_format_is_skipped() {
        let caps = client_with_hover_formats(Some(&[MarkupKind::PlainText, MarkupKind::Markdown]));
        assert_eq!(negotiate_hover_markup(&caps), MarkupKind::PlainText);
        // A single unknown format leaves the default in place. `MarkupKind`
        // has exactly two values, so "unknown" is expressed by an empty list,
        // which the test above covers; this one pins that the choice is a
        // *filter* over the offer rather than its first element.
        assert_eq!(
            negotiate_hover_markup(&client_with_hover_formats(Some(&[MarkupKind::Markdown]))),
            MarkupKind::Markdown
        );
    }

    /// Workspace-symbol resolve is only a lazy-location claim when the client
    /// named the range property; otherwise the initial symbol must carry it.
    #[test]
    fn workspace_symbol_resolve_support_requires_the_range_property() {
        let with = |properties: &[&str]| ClientCapabilities {
            workspace: Some(lsp_types::WorkspaceClientCapabilities {
                symbol: Some(lsp_types::WorkspaceSymbolClientCapabilities {
                    resolve_support: Some(lsp_types::WorkspaceSymbolResolveSupportCapability {
                        properties: properties.iter().map(|p| (*p).to_string()).collect(),
                    }),
                    ..lsp_types::WorkspaceSymbolClientCapabilities::default()
                }),
                ..lsp_types::WorkspaceClientCapabilities::default()
            }),
            ..ClientCapabilities::default()
        };
        assert!(!supports_workspace_symbol_location_resolve(
            &ClientCapabilities::default()
        ));
        assert!(supports_workspace_symbol_location_resolve(&with(&[
            "location.range"
        ])));
        assert!(supports_workspace_symbol_location_resolve(&with(&[
            "location"
        ])));
        assert!(!supports_workspace_symbol_location_resolve(&with(&[])));
        assert!(!supports_workspace_symbol_location_resolve(&with(&[
            "documentation"
        ])));
    }

    /// The workspace-symbol provider advertises exactly the progress and
    /// resolve support its handler implements.
    #[test]
    fn workspace_symbol_provider_advertises_progress_and_resolve() {
        match &capabilities(&ClientCapabilities::default()).workspace_symbol_provider {
            Some(lsp_types::OneOf::Right(options)) => {
                assert_eq!(options.resolve_provider, Some(true));
                assert_eq!(
                    options.work_done_progress_options.work_done_progress,
                    Some(true)
                );
            }
            other => panic!("workspace symbols must be advertised with options: {other:?}"),
        }
    }

    /// Only a client that announced `workspace.fileOperations.willRename`
    /// receives the static file-rename filter. The filter names the file
    /// scheme, file-only matches and the one glob over every source extension.
    #[test]
    fn will_rename_is_advertised_only_to_an_opted_in_client() {
        let quiet = capabilities(&ClientCapabilities::default());
        assert!(
            quiet
                .workspace
                .as_ref()
                .and_then(|workspace| workspace.file_operations.as_ref())
                .is_none(),
            "the client did not opt into file operations"
        );

        let client = ClientCapabilities {
            workspace: Some(lsp_types::WorkspaceClientCapabilities {
                file_operations: Some(lsp_types::WorkspaceFileOperationsClientCapabilities {
                    will_rename: Some(true),
                    ..lsp_types::WorkspaceFileOperationsClientCapabilities::default()
                }),
                ..lsp_types::WorkspaceClientCapabilities::default()
            }),
            ..ClientCapabilities::default()
        };
        let advertised = capabilities(&client);
        let operations = advertised
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.file_operations.as_ref())
            .expect("the client opted into file operations");
        let registration = operations
            .will_rename
            .as_ref()
            .expect("the static willRename filter");
        assert_eq!(registration.filters.len(), 1);
        assert_eq!(registration.filters[0].scheme.as_deref(), Some("file"));
        assert_eq!(registration.filters[0].pattern.glob, WILL_RENAME_FILE_GLOB);
        assert_eq!(WILL_RENAME_FILE_GLOB, "**/*.{ets,ts,js}");
        assert_eq!(
            registration.filters[0].pattern.matches,
            Some(lsp_types::FileOperationPatternKind::File)
        );
        assert!(operations.did_create.is_none());
        assert!(operations.will_create.is_none());
        assert!(operations.did_rename.is_none());
        assert!(operations.did_delete.is_none());
        assert!(operations.will_delete.is_none());

        // An explicit `false` is the same as not opting in.
        assert!(!supports_will_rename(&ClientCapabilities {
            workspace: Some(lsp_types::WorkspaceClientCapabilities {
                file_operations: Some(lsp_types::WorkspaceFileOperationsClientCapabilities {
                    will_rename: Some(false),
                    ..lsp_types::WorkspaceFileOperationsClientCapabilities::default()
                }),
                ..lsp_types::WorkspaceClientCapabilities::default()
            }),
            ..ClientCapabilities::default()
        }));
        assert!(supports_will_rename(&client));
    }

    /// The advertised set is independent of the hover format: `contentFormat`
    /// is a client capability and the chosen kind travels on each answer.
    #[test]
    fn the_advertised_set_does_not_depend_on_the_hover_format() {
        let markdown = capabilities(&client_with_hover_formats(Some(&[MarkupKind::Markdown])));
        let plain = capabilities(&client_with_hover_formats(Some(&[MarkupKind::PlainText])));
        assert_eq!(markdown.hover_provider, plain.hover_provider);
    }

    /// The advertised sync options, as a client sees them.
    fn sync_options(caps: &ServerCapabilities) -> &TextDocumentSyncOptions {
        match caps
            .text_document_sync
            .as_ref()
            .expect("document sync is advertised")
        {
            TextDocumentSyncCapability::Options(options) => options,
            other => panic!("document sync must be advertised with options: {other:?}"),
        }
    }

    /// A client that says nothing gets the mandatory default.
    #[test]
    fn a_client_with_no_general_capability_gets_utf16() {
        assert_eq!(
            negotiate_position_encoding(&ClientCapabilities::default()),
            PositionEncodingKind::UTF16
        );
    }

    /// An empty offered list is still UTF-16: the server has no other encoding.
    #[test]
    fn a_client_with_an_empty_encoding_list_gets_utf16() {
        assert_eq!(
            negotiate_position_encoding(&client_with_encodings(Some(&[]))),
            PositionEncodingKind::UTF16
        );
    }

    /// A client that names UTF-16 gets UTF-16.
    #[test]
    fn an_offered_utf16_is_selected() {
        assert_eq!(
            negotiate_position_encoding(&client_with_encodings(Some(&["utf-16"]))),
            PositionEncodingKind::UTF16
        );
    }

    /// UTF-8 is not implemented, so a client offering only UTF-8 still gets the
    /// mandatory UTF-16 rather than a capability this server cannot keep — and
    /// the server never advertises UTF-8.
    #[test]
    fn an_unimplemented_encoding_is_skipped_for_the_mandatory_utf16() {
        assert_eq!(
            negotiate_position_encoding(&client_with_encodings(Some(&["utf-8"]))),
            PositionEncodingKind::UTF16
        );
    }

    /// An unknown encoding is ignored, whatever its position in the list.
    #[test]
    fn an_unknown_encoding_is_ignored() {
        assert_eq!(
            negotiate_position_encoding(&client_with_encodings(Some(&["utf-7", "shift_jis"]))),
            PositionEncodingKind::UTF16
        );
        assert_eq!(
            negotiate_position_encoding(&client_with_encodings(Some(&[
                "utf-8", "utf-32", "utf-16"
            ]))),
            PositionEncodingKind::UTF16
        );
    }

    /// Only the encodings in [`SUPPORTED_POSITION_ENCODINGS`] can ever be
    /// advertised, and the set is exactly UTF-16.
    #[test]
    fn only_utf16_is_a_supported_encoding() {
        assert_eq!(SUPPORTED_POSITION_ENCODINGS, &[PositionEncodingKind::UTF16]);
        let caps = capabilities(&client_with_encodings(Some(&["utf-8", "utf-32"])));
        assert_eq!(
            caps.position_encoding,
            Some(PositionEncodingKind::UTF16),
            "the advertised encoding must be one this server implements"
        );
    }

    /// The wire `textDocumentSync` is the catalog's `DOCUMENT_SYNC` claim: an
    /// incremental open/change/close/save declaration with `includeText=false`,
    /// matching the didSave handler, which reads no saved text.
    #[test]
    fn the_wire_sync_declaration_is_the_catalogs_claim() {
        let caps = capabilities(&ClientCapabilities::default());
        let sync = sync_options(&caps);
        assert_eq!(sync.open_close, Some(catalog::DOCUMENT_SYNC.open_close));
        assert_eq!(sync.change, Some(TextDocumentSyncKind::INCREMENTAL));
        assert_eq!(
            sync.save,
            Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                include_text: Some(false),
            })),
            "didSave is handled, so save is declared; the handler needs no text"
        );
        assert_eq!(
            sync.will_save, None,
            "willSave is not handled, so it must not be declared"
        );
        assert_eq!(
            sync.will_save_wait_until, None,
            "willSaveWaitUntil is not handled, so it must not be declared"
        );
    }

    /// Document links are advertised because the request table serves
    /// `textDocument/documentLink`, and no `resolve` step is advertised because
    /// no `documentLink/resolve` handler exists: every link is returned
    /// complete.
    #[test]
    fn document_links_are_advertised_complete_and_without_resolve() {
        let caps = capabilities(&ClientCapabilities::default());
        let Some(DocumentLinkOptions {
            resolve_provider, ..
        }) = caps.document_link_provider
        else {
            panic!("the document-link handler must be advertised");
        };
        assert_eq!(
            resolve_provider,
            Some(false),
            "documentLink/resolve is not handled, so it must not be advertised"
        );
    }

    /// Type hierarchy is declared with the standard LSP 3.17 field, not in
    /// `experimental`. `lsp-types 0.97` cannot express the field on
    /// `ServerCapabilities`, so this pins the wire wrapper's output.
    #[test]
    fn type_hierarchy_is_declared_with_the_standard_wire_field() {
        let result = InitializeResultWire {
            capabilities: capabilities(&ClientCapabilities::default()),
            server_info: None,
        };
        let value = serde_json::to_value(result).expect("the initialize result serializes");
        assert_eq!(
            value["capabilities"]["typeHierarchyProvider"],
            serde_json::Value::Bool(true),
            "the standard 3.17 field must be present"
        );
        assert!(
            value["capabilities"].get("experimental").is_none(),
            "type hierarchy must not be hidden in experimental"
        );
    }
}
