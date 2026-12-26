//! The LSP 3.17 protocol coverage catalog.
//!
//! One pure-data record per standard method the server can receive or send: its
//! direction, product status, dispatch entry point (when one exists), the client
//! capability that gates it (when one is evaluated), and the reason for the
//! status.
//!
//! # The single source of truth, and how it is kept one
//!
//! The catalog is the **only** place the per-method product status lives, and it
//! is not a second implementation: for every `Supported` client-to-server request
//! it names the same method key the handler table uses, records the test target
//! that exercises it ([`TEST_EVIDENCE`]), and `server::coverage` audits four
//! views together — the request capabilities `capabilities()` advertises, the
//! methods `handler_table()` serves, this catalog's statuses and the recorded
//! test evidence. A `Supported` method missing any of them, an advertised method
//! with no catalog entry, a duplicate route and a handler or advertisement on a
//! non-`Supported` method all fail the audit naming the method.
//!
//! The document-sync claims are data here too, and `capabilities()` builds the
//! `TextDocumentSyncOptions` from [`DOCUMENT_SYNC`], so the wire advertisement
//! cannot disagree with the `textDocument/did*` statuses the matrix renders. The
//! rendered matrix ([`markdown`]) can be generated on demand.
//!
//! The pinned reference table [`LSP_3_17_BASELINE`] fixes the published 3.17
//! method set and directions in source, so
//! `catalog_covers_the_published_lsp_3_17_baseline` proves completeness and
//! direction without a network fetch or temp file.
//!
//! # What is compiled where
//!
//! The coverage database — [`METHODS`], [`TEST_EVIDENCE`], [`LSP_3_17_BASELINE`],
//! the matrix renderer and the zero-write synchronization helper — is a
//! test-and-documentation artifact compiled only for tests (`#[cfg(test)]`), as
//! is the audit in `server::coverage`. Production consumes only
//! [`DOCUMENT_SYNC`], the
//! document-sync claim [`capabilities`](super::capabilities::capabilities) builds
//! the wire options from, so keeping the module `pub(crate)` is honest about its
//! reach: no external consumer and no dead runtime data.
//!
//! # Statuses are a product statement, not a promise
//!
//! * `Supported` — implemented and served today;
//! * `Planned` — a committed near-term item;
//! * `NotApplicable` — a standard method whose concept does not fit a
//!   single-project ArkTS language server (notebooks, telemetry, client-side
//!   configuration, a command surface, …);
//! * `Deferred` — standard and meaningful, not implemented and not scheduled.

/// One LSP 3.17 specification section, used to group the coverage matrix and to
/// keep every section populated (the acceptance criterion is per-section
/// coverage, not a flat list).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(test)]
pub enum Section {
    Lifecycle,
    DocumentSync,
    /// `notebookDocument/*` synchronization: standard LSP 3.17 methods this
    /// file-serving language server does not participate in.
    Notebook,
    Language,
    Workspace,
    Window,
    Misc,
    /// Methods that are not part of LSP 3.17 but are part of this server's
    /// protocol surface.
    Extension,
}

#[cfg(test)]
impl Section {
    /// The matrix heading for this section.
    pub fn label(self) -> &'static str {
        match self {
            Section::Lifecycle => "Lifecycle",
            Section::DocumentSync => "Document sync",
            Section::Notebook => "Notebook document sync",
            Section::Language => "Language features",
            Section::Workspace => "Workspace features",
            Section::Window => "Window features",
            Section::Misc => "Miscellaneous and base protocol",
            Section::Extension => "Extensions (non-standard)",
        }
    }
}

/// The sections in the order the matrix renders them.
#[cfg(test)]
pub const SECTIONS: &[Section] = &[
    Section::Lifecycle,
    Section::DocumentSync,
    Section::Notebook,
    Section::Language,
    Section::Workspace,
    Section::Window,
    Section::Misc,
    Section::Extension,
];

/// Which side of the connection sends a method.
///
/// [`Both`](Direction::Both) is the LSP meta model's `both` direction: the same
/// method name is defined for either side (for example `$/progress`, which both
/// the server and the client send). It is one direction value, **not** "two
/// entries" and not a capability: a `Both` method is never a server request
/// capability, so the advertised-set filter
/// ([`advertised_request_methods`]) does not accept it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(test)]
pub enum Direction {
    ClientToServerRequest,
    ClientToServerNotification,
    ServerToClientRequest,
    ServerToClientNotification,
    Both,
}

#[cfg(test)]
impl Direction {
    /// The matrix label for this direction.
    pub fn label(self) -> &'static str {
        match self {
            Direction::ClientToServerRequest => "client -> server request",
            Direction::ClientToServerNotification => "client -> server notification",
            Direction::ServerToClientRequest => "server -> client request",
            Direction::ServerToClientNotification => "server -> client notification",
            Direction::Both => "both",
        }
    }

    /// Whether this direction is a **server-sent request capability**: a
    /// request this server sends to the client. `Both` is deliberately not one:
    /// the model says the method exists in either direction, not that this
    /// server registers or serves a request.
    pub fn is_server_request(self) -> bool {
        self == Direction::ServerToClientRequest
    }
}

/// The product status of a method in this server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(test)]
pub enum Status {
    Supported,
    Planned,
    NotApplicable,
    Deferred,
}

#[cfg(test)]
impl Status {
    /// The matrix label for this status; `label` is what the acceptance
    /// criterion names.
    pub fn label(self) -> &'static str {
        match self {
            Status::Supported => "Supported",
            Status::Planned => "Planned",
            Status::NotApplicable => "Not applicable",
            Status::Deferred => "Deferred",
        }
    }

    /// Every status, for the summary table.
    pub const ALL: &'static [Status] = &[
        Status::Supported,
        Status::Planned,
        Status::NotApplicable,
        Status::Deferred,
    ];
}

/// Where a method is served, when it is served at all.
///
/// Keeping this an enum rather than an `Option<&str>` is what makes "a
/// `Supported` request must have a handler" checkable: the two ways a request
/// can be served (the request table, the session loop) are distinct from
/// `Absent`, so the catalog cannot claim a handler by naming a method the table
/// does not contain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(test)]
pub enum Entry {
    /// The `handler_table()` request key that serves this method. By
    /// construction it is the same string as [`MethodEntry::method`], and the
    /// symmetry test proves the key exists.
    RequestTable(&'static str),
    /// Served directly by the session loop (the handshake and shutdown) or by
    /// the reload entry point, rather than by a request-table capability.
    SessionLoop,
    /// No server-side entry point: a notification, a server-to-client method, or
    /// a method this server does not implement.
    Absent,
}

#[cfg(test)]
impl Entry {
    /// The matrix cell for this entry.
    pub fn label(self) -> &'static str {
        match self {
            Entry::RequestTable(method) => method,
            Entry::SessionLoop => "session loop",
            Entry::Absent => "—",
        }
    }
}

/// One standard method and its product status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(test)]
pub struct MethodEntry {
    pub section: Section,
    pub method: &'static str,
    pub direction: Direction,
    pub status: Status,
    pub entry: Entry,
    /// The client capability this server evaluates for the method, or `None`
    /// when the capability is advertised unconditionally (the client decides
    /// whether to send the request). Gated today: the dynamic watched-files
    /// registration and the coalesced diagnostic refresh request.
    pub gate: Option<&'static str>,
    /// Why the method has this status, and where it is served when it is.
    pub reason: &'static str,
}

/// The client capability that gates the dynamic watched-files registration.
#[cfg(test)]
pub const WATCHED_FILES_GATE: &str = "workspace.didChangeWatchedFiles.dynamicRegistration";

/// The client capability that gates the coalesced diagnostic refresh request.
#[cfg(test)]
pub const DIAGNOSTIC_REFRESH_GATE: &str = "workspace.diagnostic.refreshSupport";

/// The document-sync claims as data.
///
/// [`capabilities()`](super::capabilities::capabilities) builds the wire
/// `TextDocumentSyncOptions` from this record, so the advertisement cannot
/// disagree with the `textDocument/did*` statuses below; the catalog's unit
/// test proves the two directions of that equivalence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DocumentSync {
    /// Whether `textDocument/didOpen` and `textDocument/didClose` are declared.
    pub open_close: bool,
    /// Whether `textDocument/didChange` is declared, and with which change kind.
    pub incremental: bool,
    /// Whether `textDocument/didSave` is declared, and whether the client is
    /// asked to include the saved text. `None` means save is not declared.
    ///
    /// The didSave handler republishes the server's own overlay as the file's
    /// text and never reads `params.text`, so the declaration is
    /// `Some(false)`: the client is asked to send saves, not their content.
    pub save_include_text: Option<bool>,
}

/// The document-sync claims this server makes. See [`DocumentSync`].
pub const DOCUMENT_SYNC: DocumentSync = DocumentSync {
    open_close: true,
    incremental: true,
    save_include_text: Some(false),
};

// Direction/status shorthands: the table below is a data literal, and the full
// enum paths on every row would hide the method/status pair a reader is
// scanning for.
#[cfg(test)]
const C2S_REQUEST: Direction = Direction::ClientToServerRequest;
#[cfg(test)]
const C2S_NOTIFICATION: Direction = Direction::ClientToServerNotification;
#[cfg(test)]
const S2C_REQUEST: Direction = Direction::ServerToClientRequest;
#[cfg(test)]
const S2C_NOTIFICATION: Direction = Direction::ServerToClientNotification;
/// The meta model's `both`: one entry, valid in either direction.
#[cfg(test)]
const BOTH: Direction = Direction::Both;
#[cfg(test)]
const SUPPORTED: Status = Status::Supported;
#[cfg(test)]
const PLANNED: Status = Status::Planned;
#[cfg(test)]
const NOT_APPLICABLE: Status = Status::NotApplicable;
#[cfg(test)]
const DEFERRED: Status = Status::Deferred;

#[cfg(test)]
const fn entry(
    section: Section,
    method: &'static str,
    direction: Direction,
    status: Status,
    entry: Entry,
    gate: Option<&'static str>,
    reason: &'static str,
) -> MethodEntry {
    MethodEntry {
        section,
        method,
        direction,
        status,
        entry,
        gate,
        reason,
    }
}

/// Every method of the LSP 3.17 surface (`lsp-types` 0.97's request and
/// notification set), plus the two methods where 3.17 and 0.97 differ
/// (`textDocument/rangesFormatting` is in the specification but has no binding
/// in 0.97; `textDocument/inlineCompletion` is a 3.18 proposal 0.97 still
/// carries), plus this server's own `arkts/reloadProject` and `arkts/runtimeStats`
/// extensions.
#[cfg(test)]
pub const METHODS: &[MethodEntry] = &[
    // ------------------------------------------------------------ lifecycle
    entry(
        Section::Lifecycle,
        "initialize",
        C2S_REQUEST,
        SUPPORTED,
        Entry::SessionLoop,
        None,
        "Handled by the session handshake; not an advertised request capability. The `initialize` response is sent as soon as the project build is in flight, and the state owner steps that build while serving the message loop (): the total `LoadBudget` is the completeness ceiling, the per-batch budget only suspends, and one generation is published atomically at the terminal step.",
    ),
    entry(
        Section::Lifecycle,
        "initialized",
        C2S_NOTIFICATION,
        SUPPORTED,
        Entry::Absent,
        None,
        "Consumed by the handshake (lsp-server's initialize_finish) before the loop observes it.",
    ),
    entry(
        Section::Lifecycle,
        "shutdown",
        C2S_REQUEST,
        SUPPORTED,
        Entry::SessionLoop,
        None,
        "Handled by the session loop; the client is answered and later requests are refused.",
    ),
    entry(
        Section::Lifecycle,
        "exit",
        C2S_NOTIFICATION,
        SUPPORTED,
        Entry::Absent,
        None,
        "Handled by the session loop; exit without a preceding shutdown is a protocol violation.",
    ),
    // ---------------------------------------------- miscellaneous/base protocol
    entry(
        Section::Misc,
        "$/cancelRequest",
        BOTH,
        SUPPORTED,
        Entry::Absent,
        None,
        "The client cancels a request and the server cancels a request it sent; a parked client request is answered RequestCanceled immediately, and a shared preparation build stops only when its last waiter is cancelled. Shutdown/exit answer parked preparation requests RequestFailed and abandon the in-flight build.",
    ),
    entry(
        Section::Misc,
        "$/progress",
        BOTH,
        SUPPORTED,
        Entry::Absent,
        None,
        "Either side reports progress on a token; this server sends workspace-pull work-done and bounded partial results.",
    ),
    entry(
        Section::Misc,
        "$/setTrace",
        C2S_NOTIFICATION,
        SUPPORTED,
        Entry::Absent,
        None,
        "Sets the session's one trace policy. An unset policy keeps the historical window/logMessage channel; off silences trace output; messages and verbose move it to $/logTrace. Necessary user errors (refused oversized text, desynchronisation) keep a policy-independent window/logMessage, and protocol error responses and window/showMessage stay outside the policy. Invalid values are ignored with one bounded warning.",
    ),
    entry(
        Section::Misc,
        "$/logTrace",
        S2C_NOTIFICATION,
        SUPPORTED,
        Entry::Absent,
        None,
        "Carries every session trace line once the client's $/setTrace asks for messages or verbose. The message may name the client's document URI; load-gap failures are published only as path categories and reasons, and server-configured roots and panic payloads are omitted. Verbose adds only a bounded severity/sequence companion, never source text or credentials.",
    ),
    entry(
        Section::Misc,
        "telemetry/event",
        S2C_NOTIFICATION,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "This server emits no telemetry.",
    ),
    entry(
        Section::Misc,
        "client/registerCapability",
        S2C_REQUEST,
        SUPPORTED,
        Entry::Absent,
        Some(WATCHED_FILES_GATE),
        "Sent once after initialized, and only when the client advertises dynamic watched-file registration.",
    ),
    entry(
        Section::Misc,
        "client/unregisterCapability",
        S2C_REQUEST,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "A session's registrations die with the connection; the server never unregisters one.",
    ),
    // -------------------------------------------------------- document sync
    entry(
        Section::DocumentSync,
        "textDocument/didOpen",
        C2S_NOTIFICATION,
        SUPPORTED,
        Entry::Absent,
        None,
        "Publishes the client's overlay after the per-file input limit is checked.",
    ),
    entry(
        Section::DocumentSync,
        "textDocument/didChange",
        C2S_NOTIFICATION,
        SUPPORTED,
        Entry::Absent,
        None,
        "Applies incremental edits to the overlay; an invalid position marks the document desynchronised.",
    ),
    entry(
        Section::DocumentSync,
        "textDocument/didSave",
        C2S_NOTIFICATION,
        SUPPORTED,
        Entry::Absent,
        None,
        "Republishes the overlay as the file's text; the saved text is not read, so save is declared with includeText=false.",
    ),
    entry(
        Section::DocumentSync,
        "textDocument/didClose",
        C2S_NOTIFICATION,
        SUPPORTED,
        Entry::Absent,
        None,
        "Drops the overlay; the on-disk input remains published.",
    ),
    entry(
        Section::DocumentSync,
        "textDocument/willSave",
        C2S_NOTIFICATION,
        DEFERRED,
        Entry::Absent,
        None,
        "Not declared in textDocumentSync; no pre-save gate exists.",
    ),
    entry(
        Section::DocumentSync,
        "textDocument/willSaveWaitUntil",
        C2S_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not declared in textDocumentSync; no pre-save edits are produced.",
    ),
    entry(
        Section::DocumentSync,
        "textDocument/publishDiagnostics",
        S2C_NOTIFICATION,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "Diagnostics are pulled (textDocument/diagnostic); the push model is not implemented.",
    ),
    // ------------------------------------------------- notebook document sync
    // The 3.17 meta model's notebook synchronization methods. This server
    // serves files under a discovered project root and has no notebook model, so
    // it neither advertises notebook support nor handles these notifications.
    entry(
        Section::Notebook,
        "notebookDocument/didOpen",
        C2S_NOTIFICATION,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "The server has no notebook model; notebook synchronization is not advertised or handled.",
    ),
    entry(
        Section::Notebook,
        "notebookDocument/didChange",
        C2S_NOTIFICATION,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "The server has no notebook model; notebook synchronization is not advertised or handled.",
    ),
    entry(
        Section::Notebook,
        "notebookDocument/didSave",
        C2S_NOTIFICATION,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "The server has no notebook model; notebook synchronization is not advertised or handled.",
    ),
    entry(
        Section::Notebook,
        "notebookDocument/didClose",
        C2S_NOTIFICATION,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "The server has no notebook model; notebook synchronization is not advertised or handled.",
    ),
    // ----------------------------------------------------- language features
    entry(
        Section::Language,
        "textDocument/diagnostic",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/diagnostic"),
        None,
        "Pull diagnostics for one document, routed by document kind (ArkTS or configuration).",
    ),
    entry(
        Section::Language,
        "textDocument/completion",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/completion"),
        None,
        "Member, module-specifier and configuration completion over the shared candidate plan. A whole-project list is refused with `RequestFailed` while the project generation is `Failed`/`Cancelled`, and a `Building` generation is advanced by a bounded wait before that ().",
    ),
    entry(
        Section::Language,
        "completionItem/resolve",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("completionItem/resolve"),
        None,
        "Fills detail/documentation for the cross-file candidates that defer them.",
    ),
    entry(
        Section::Language,
        "textDocument/hover",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/hover"),
        None,
        "Type and documentation hover over the in-file model, extended to configuration documents.",
    ),
    entry(
        Section::Language,
        "textDocument/signatureHelp",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/signatureHelp"),
        None,
        "Signature help over the resolved call's argument list.",
    ),
    entry(
        Section::Language,
        "textDocument/declaration",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/declaration"),
        None,
        "Declaration spelling at the use site: an import/re-export alias answers the alias token, a local symbol its declaration set ().",
    ),
    entry(
        Section::Language,
        "textDocument/definition",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/definition"),
        None,
        "In-file and cross-file go-to-definition, extended to configuration resource references.",
    ),
    entry(
        Section::Language,
        "textDocument/typeDefinition",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/typeDefinition"),
        None,
        "Static type declarations from inference's definite nominal identity; union/intersection sets are stable and fail closed on an unprovable constituent ().",
    ),
    entry(
        Section::Language,
        "textDocument/implementation",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/implementation"),
        None,
        "Proven implementations from the revision-cached reverse heritage index: subtypes, concrete interface/abstract members, and overload bodies ().",
    ),
    entry(
        Section::Language,
        "textDocument/references",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/references"),
        None,
        "Workspace references over the occurrence index; an app-resource caret answers its declarations and static `$r`/`$type:name` uses.",
    ),
    entry(
        Section::Language,
        "textDocument/documentHighlight",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/documentHighlight"),
        None,
        "Read/write/text occurrences of the caret symbol in the open document.",
    ),
    entry(
        Section::Language,
        "textDocument/documentSymbol",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/documentSymbol"),
        None,
        "The in-file ArkTS outline; deliberately not advertised for configuration documents.",
    ),
    entry(
        Section::Language,
        "textDocument/codeAction",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/codeAction"),
        None,
        "Automatic-import, unused write-only declaration, and SDK exception quickfixes; returned complete, so no resolve step. Refused with `RequestFailed` while the project generation is `Failed`/`Cancelled`, like completion ().",
    ),
    entry(
        Section::Language,
        "codeAction/resolve",
        C2S_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not advertised; code actions are returned complete.",
    ),
    entry(
        Section::Language,
        "textDocument/codeLens",
        C2S_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not advertised; no lens surface is computed.",
    ),
    entry(
        Section::Language,
        "codeLens/resolve",
        C2S_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not advertised; no lens surface is computed.",
    ),
    entry(
        Section::Language,
        "textDocument/documentLink",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/documentLink"),
        None,
        "Static import/export specifiers, proven configuration paths and resolved resource references, returned complete; no `documentLink/resolve`.",
    ),
    entry(
        Section::Language,
        "documentLink/resolve",
        C2S_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not advertised; document links are returned complete, so there is no resolve step.",
    ),
    entry(
        Section::Language,
        "textDocument/documentColor",
        C2S_REQUEST,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "ArkTS has no color-literal surface this server models.",
    ),
    entry(
        Section::Language,
        "textDocument/colorPresentation",
        C2S_REQUEST,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "ArkTS has no color-literal surface this server models.",
    ),
    entry(
        Section::Language,
        "textDocument/formatting",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/formatting"),
        None,
        "Whole-document formatting over the shared ArkTS/ETS/TS/JS () and JSON/JSON5 () backends; malformed/unsupported/budget failures return no edits plus a bounded log.",
    ),
    entry(
        Section::Language,
        "textDocument/rangeFormatting",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/rangeFormatting"),
        None,
        "Range formatting expanded to the smallest independently formattable CST node; edits stay inside that node, are sorted/non-overlapping UTF-16 ranges, and the edited text is re-parsed before publication.",
    ),
    entry(
        Section::Language,
        "textDocument/rangesFormatting",
        C2S_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not advertised; only single-range formatting is implemented. The 3.17 meta model records it with a `since: 3.18.0` annotation, and lsp-types 0.97 has no binding for it.",
    ),
    entry(
        Section::Language,
        "textDocument/onTypeFormatting",
        C2S_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not advertised; on-type formatting is not implemented.",
    ),
    entry(
        Section::Language,
        "textDocument/rename",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/rename"),
        None,
        "Index-first rename that fails closed when the occurrence closure cannot be proven complete, including an app-resource identity whose edit set spans the file table.",
    ),
    entry(
        Section::Language,
        "textDocument/prepareRename",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/prepareRename"),
        None,
        "Advertised with prepare_provider=true and shares the rename gate's index-first preparation; an app-resource caret advertises its name token.",
    ),
    entry(
        Section::Language,
        "textDocument/foldingRange",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/foldingRange"),
        None,
        "The in-file ArkTS folding structure.",
    ),
    entry(
        Section::Language,
        "textDocument/selectionRange",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/selectionRange"),
        None,
        "Caret-local CST selection expansion for an open source buffer: token to node ancestors to the document, deduplicated, strictly nested and depth-bounded; trivia is never a unit and malformed recovery still climbs.",
    ),
    entry(
        Section::Language,
        "textDocument/prepareCallHierarchy",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/prepareCallHierarchy"),
        None,
        "Resolves the caret's callable declaration to its stable declaration-group identity: function/method/constructor/arrow-function value, including a class name at its `new` call site; no name-only guess.",
    ),
    entry(
        Section::Language,
        "callHierarchy/incomingCalls",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("callHierarchy/incomingCalls"),
        None,
        "Call sites from the declaration's occurrence set over the complete project table: cross-file, `this`/`super`, optional and generic calls, grouped by caller callable; an incomplete table, cancelled request or budget overrun answers `RequestFailed` instead of a partial set.",
    ),
    entry(
        Section::Language,
        "callHierarchy/outgoingCalls",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("callHierarchy/outgoingCalls"),
        None,
        "Call sites inside the callable's own body, resolved through the same navigation anchor; a callee the model cannot place is not an edge.",
    ),
    entry(
        Section::Language,
        "textDocument/semanticTokens/full",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/semanticTokens/full"),
        None,
        "Full-document semantic tokens; the legend comes from the encoder's single source of truth, and the answer is retained as the session's delta base.",
    ),
    entry(
        Section::Language,
        "textDocument/semanticTokens/full/delta",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/semanticTokens/full/delta"),
        None,
        "Delta from the session's bounded cache of previous semantic-token answers, keyed by an answer-derived result id; an unknown or expired result id, a version/legend mismatch or a delta no smaller than full answers the full form.",
    ),
    entry(
        Section::Language,
        "textDocument/semanticTokens/range",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/semanticTokens/range"),
        None,
        "Range-scoped classification over the same absolute token model; complete tokens intersecting a strictly mapped UTF-16 range, never a half token.",
    ),
    entry(
        Section::Language,
        "textDocument/linkedEditingRange",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/linkedEditingRange"),
        None,
        "Label pairs the CST proves: a labeled statement and the break/continue labels resolving to it. Same-named identifiers elsewhere are never linked, and ArkUI has no closing tags to pair.",
    ),
    entry(
        Section::Language,
        "textDocument/moniker",
        C2S_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not advertised; the server emits no LSIF monikers.",
    ),
    entry(
        Section::Language,
        "textDocument/prepareTypeHierarchy",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/prepareTypeHierarchy"),
        None,
        "Nominal class/interface/struct/annotation declaration or reference under the caret, projected to a `TypeHierarchyItem` with a versioned declaration identity in `data`; non-nominal declarations and unresolved carets answer null.",
    ),
    entry(
        Section::Language,
        "typeHierarchy/supertypes",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("typeHierarchy/supertypes"),
        None,
        "The declaration's direct `extends`/`implements` edges, resolved through alias/re-export imports; a non-nominal, unresolvable or ambiguous written base fails the request instead of returning a partial chain.",
    ),
    entry(
        Section::Language,
        "typeHierarchy/subtypes",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("typeHierarchy/subtypes"),
        None,
        "The direct reverse heritage edges from the revision-cached implementation index; an incomplete project table fails the request instead of returning a partial set.",
    ),
    entry(
        Section::Language,
        "textDocument/inlineValue",
        C2S_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not advertised; no inline-value model is built.",
    ),
    entry(
        Section::Language,
        "textDocument/inlayHint",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("textDocument/inlayHint"),
        None,
        "Served for source-language documents from the shared inference answer: an unannotated local binding's inferred type and a call's declared parameter names, the latter falling back to the callee's own declaration when the shared signature answer erased them, including declarations reached through the `extends` chain and an interface's default implementation (). Hints are emitted only for definite facts; unknown/incomplete/over-long types, ambiguous overloads, rest mappings, same-named arguments and bindings without a single declared name (destructuring, `for-of`, `catch`) stay silent. The answer is bounded to 128 hints per request and, when the bound cuts a prefix, the server says so in one bounded `window/logMessage` because `InlayHint[]` has no incomplete flag.",
    ),
    entry(
        Section::Language,
        "inlayHint/resolve",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("inlayHint/resolve"),
        None,
        "Served: attaches the selected declaration's signature tooltip to a hint whose versioned data still matches the snapshot revision and whose anchor still produces the same family and label; stale, unrelated or out-of-schema data returns the hint unchanged (). The client payload is consumed without a copy, its URI is bounded, and the tooltip itself is bounded.",
    ),
    entry(
        Section::Language,
        "textDocument/inlineCompletion",
        C2S_REQUEST,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "Recorded by the 3.17 meta model with a `since: 3.18.0` annotation; this server does not implement it.",
    ),
    // ------------------------------------------------------ workspace features
    entry(
        Section::Workspace,
        "workspace/symbol",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("workspace/symbol"),
        None,
        "Bounded top-K over the compact declaration catalog, prepared in the background after each publication (). The request reads the prepared generation, joins a preparation in flight, or projects a moved generation itself; an unproven or unprepared catalog is refused with `RequestFailed` and a recovery action instead of a partial or stale list. An empty query answers the stable ranked prefix of every declaration and reports its bound in `data.bounded`.",
    ),
    entry(
        Section::Workspace,
        "workspaceSymbol/resolve",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("workspaceSymbol/resolve"),
        None,
        "Validates the versioned `data` envelope's revision and declaration identity against the current catalog, then fills the full location/container; stale or malformed data is returned unchanged.",
    ),
    entry(
        Section::Workspace,
        "workspace/didChangeWorkspaceFolders",
        C2S_NOTIFICATION,
        SUPPORTED,
        Entry::Absent,
        None,
        "The connection replans project slots within the effective discovery policy and preserves open document overlays.",
    ),
    entry(
        Section::Workspace,
        "workspace/didChangeConfiguration",
        C2S_NOTIFICATION,
        PLANNED,
        Entry::Absent,
        None,
        "The discovery strategy is fixed at initialize; the notification is acknowledged with a restart requirement instead of silently changing the running plan.",
    ),
    entry(
        Section::Workspace,
        "workspace/didChangeWatchedFiles",
        C2S_NOTIFICATION,
        SUPPORTED,
        Entry::Absent,
        Some(WATCHED_FILES_GATE),
        "Accepted with or without a registration; the server asks the client to watch the source and configuration extensions only when dynamic registration is advertised.",
    ),
    entry(
        Section::Workspace,
        "workspace/willCreateFiles",
        C2S_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "File-operation registration is not advertised; the watched-file route covers creations.",
    ),
    entry(
        Section::Workspace,
        "workspace/didCreateFiles",
        C2S_NOTIFICATION,
        DEFERRED,
        Entry::Absent,
        None,
        "File-operation registration is not advertised; the watched-file route covers creations.",
    ),
    entry(
        Section::Workspace,
        "workspace/willRenameFiles",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("workspace/willRenameFiles"),
        Some("workspace.fileOperations.willRename"),
        "Answered for the files the snapshot's whole project table holds: every static relative import/re-export clause whose target or importer is renamed is rewritten from the old path table, with extension/index elision preserved and every candidate re-resolved against the post-rename path set. The static `workspace.fileOperations.willRename` filter is advertised only to a client that announced the client capability; the request itself is served either way, so a direct protocol call still gets the edit. A target the file table does not know answers `null`; a table that is not proven whole refuses rather than returning a partial edit set.",
    ),
    entry(
        Section::Workspace,
        "workspace/didRenameFiles",
        C2S_NOTIFICATION,
        DEFERRED,
        Entry::Absent,
        None,
        "File-operation registration is not advertised; the watched-file route covers deletions and creations.",
    ),
    entry(
        Section::Workspace,
        "workspace/willDeleteFiles",
        C2S_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "File-operation registration is not advertised; the watched-file route covers deletions.",
    ),
    entry(
        Section::Workspace,
        "workspace/didDeleteFiles",
        C2S_NOTIFICATION,
        DEFERRED,
        Entry::Absent,
        None,
        "File-operation registration is not advertised; the watched-file route covers deletions.",
    ),
    entry(
        Section::Workspace,
        "workspace/executeCommand",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("workspace/executeCommand"),
        None,
        "Carries the namespaced `arkts.reloadProject` and `arkts.unloadProject` commands advertised in `executeCommandProvider.commands`. The handler validates the command id and the optional `arguments[0].uri`; reload resumes an explicitly unloaded root and reuses the discovery, stepped build and `ReloadReport` of the deprecated request, while unload releases one project slot and answers the workspace host's `UnloadReport`. An unknown command is refused with `InvalidParams`.",
    ),
    entry(
        Section::Workspace,
        "workspace/applyEdit",
        S2C_REQUEST,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "The server returns edits inside responses; it never pushes an edit.",
    ),
    entry(
        Section::Workspace,
        "workspace/configuration",
        S2C_REQUEST,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "Configuration is read from the project's JSON5 files, not from client settings.",
    ),
    entry(
        Section::Workspace,
        "workspace/workspaceFolders",
        S2C_REQUEST,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "The server discovers its own project root; it never asks the client for folders.",
    ),
    entry(
        Section::Workspace,
        "workspace/diagnostic",
        C2S_REQUEST,
        SUPPORTED,
        Entry::RequestTable("workspace/diagnostic"),
        None,
        "Project-wide pull diagnostics over the check-target plan, bounded, cancellable and pageable.",
    ),
    entry(
        Section::Workspace,
        "workspace/diagnostic/refresh",
        S2C_REQUEST,
        SUPPORTED,
        Entry::Absent,
        Some(DIAGNOSTIC_REFRESH_GATE),
        "Sent by `server::refresh` after an input commit that **moved the published revision** (a `no_revision_change` commit asks for nothing, ), and coalesced to one request in flight.",
    ),
    entry(
        Section::Workspace,
        "workspace/semanticTokens/refresh",
        S2C_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not sent; semantic-token answers are request-scoped.",
    ),
    entry(
        Section::Workspace,
        "workspace/inlayHint/refresh",
        S2C_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not sent; inlay hints are request-scoped answers and the server pushes no refresh.",
    ),
    entry(
        Section::Workspace,
        "workspace/inlineValue/refresh",
        S2C_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not sent; inline values are not implemented.",
    ),
    entry(
        Section::Workspace,
        "workspace/codeLens/refresh",
        S2C_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not sent; code lenses are not implemented.",
    ),
    entry(
        Section::Workspace,
        "workspace/foldingRange/refresh",
        S2C_REQUEST,
        DEFERRED,
        Entry::Absent,
        None,
        "Not sent; folding ranges are answered per request. The 3.17 meta model records it with a `since: 3.18.0` annotation.",
    ),
    // --------------------------------------------------------- window features
    entry(
        Section::Window,
        "window/showMessage",
        S2C_NOTIFICATION,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "The native server never sends it; its user-facing reports are window/logMessage traces. The multi-project broker sends it for a backend crash, which is a user error outside the trace policy.",
    ),
    entry(
        Section::Window,
        "window/showMessageRequest",
        S2C_REQUEST,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "The server never asks the user a question through the client.",
    ),
    entry(
        Section::Window,
        "window/logMessage",
        S2C_NOTIFICATION,
        SUPPORTED,
        Entry::Absent,
        None,
        "The historical trace channel, kept while the client has not sent $/setTrace: bounded warnings about load gaps, refused notifications and policy degradation. Once the client asks for messages/verbose the same lines move to $/logTrace, and off silences them. Necessary user errors (refused oversized text, desynchronisation) always use this channel, outside the policy.",
    ),
    entry(
        Section::Window,
        "window/workDoneProgress/create",
        S2C_REQUEST,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "The server never creates a progress token; it reports on tokens the client sent.",
    ),
    entry(
        Section::Window,
        "window/workDoneProgress/cancel",
        C2S_NOTIFICATION,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "A client -> server notification cancelling a progress token the server created; this server never creates one (it reports on the client's own tokens), so there is nothing to cancel.",
    ),
    entry(
        Section::Window,
        "window/showDocument",
        S2C_REQUEST,
        NOT_APPLICABLE,
        Entry::Absent,
        None,
        "The server never asks the client to open a document.",
    ),
    // -------------------------------------------------- extensions (non-standard)
    entry(
        Section::Extension,
        "arkts/reloadProject",
        C2S_REQUEST,
        SUPPORTED,
        Entry::SessionLoop,
        None,
        "Deprecated compatibility alias for `workspace/executeCommand` with the `arkts.reloadProject` command; still served with the same stepped build and report so clients built before the standard command keep working. New clients discover the command from `executeCommandProvider.commands`.",
    ),
    entry(
        Section::Extension,
        "arkts/runtimeStats",
        C2S_REQUEST,
        SUPPORTED,
        Entry::SessionLoop,
        None,
        "hapx extension (): one explicit memory-statistics snapshot, read at the requested level (basic/detailed/deep) or the session's configured level. It touches only the owning modules' existing accounting, performs no query and changes no session state; the periodic sampler, when one exists, is a message-loop tick rather than this request, and it logs a bounded summary through window/logMessage. Deliberately not advertised as a standard capability.",
    ),
];

/// The committed test evidence for one method.
///
/// `path` is crate-relative and names a registered integration target;
/// `anchor` is a token that test target must contain (the protocol method name,
/// or the routing entry point when the target drives the feature directly).
/// The evidence audit opens the file and requires both a `#[test]` and the
/// anchor, so a renamed or deleted test cannot keep claiming the method.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TestEvidence {
    pub path: &'static str,
    pub anchor: &'static str,
}

#[cfg(test)]
const fn test(
    method: &'static str,
    path: &'static str,
    anchor: &'static str,
) -> (&'static str, TestEvidence) {
    (method, TestEvidence { path, anchor })
}

/// The test evidence for every `Supported` method, keyed by method name.
///
/// Sorted by method so the rendered document is deterministic. The catalog is
/// the only status source; this table adds the evidence fact the audit needs,
/// and both directions are checked: a `Supported` method here without an entry
/// fails, and an entry for a method that is not `Supported` (or not catalogued)
/// fails.
#[cfg(test)]
pub const TEST_EVIDENCE: &[(&str, TestEvidence)] = &[
    test(
        "$/cancelRequest",
        "tests/features/workspace_symbol.rs",
        "$/cancelRequest",
    ),
    test("$/logTrace", "tests/protocol/trace_policy.rs", "$/logTrace"),
    test(
        "$/progress",
        "tests/features/workspace_symbol.rs",
        "$/progress",
    ),
    test("$/setTrace", "tests/protocol/trace_policy.rs", "$/setTrace"),
    test(
        "arkts/reloadProject",
        "tests/project/server_preload.rs",
        "arkts/reloadProject",
    ),
    test(
        "arkts/runtimeStats",
        "tests/protocol/arkui_chain.rs",
        "arkts/runtimeStats",
    ),
    test(
        "callHierarchy/incomingCalls",
        "tests/protocol/call_hierarchy.rs",
        "callHierarchy/incomingCalls",
    ),
    test(
        "callHierarchy/outgoingCalls",
        "tests/protocol/call_hierarchy.rs",
        "callHierarchy/outgoingCalls",
    ),
    test(
        "client/registerCapability",
        "tests/project/watcher_observation.rs",
        "client/registerCapability",
    ),
    test(
        "completionItem/resolve",
        "tests/protocol/initialize.rs",
        "completionItem/resolve",
    ),
    test("exit", "tests/protocol/diagnostics.rs", "\"exit\""),
    test(
        "initialize",
        "tests/protocol/initialize.rs",
        "\"initialize\"",
    ),
    test(
        "initialized",
        "tests/protocol/initialize.rs",
        "\"initialized\"",
    ),
    test(
        "inlayHint/resolve",
        "tests/protocol/inlay_hints.rs",
        "inlayHint/resolve",
    ),
    test("shutdown", "tests/protocol/diagnostics.rs", "\"shutdown\""),
    test(
        "textDocument/codeAction",
        "tests/protocol/initialize.rs",
        "textDocument/codeAction",
    ),
    test(
        "textDocument/completion",
        "tests/protocol/import_completion.rs",
        "textDocument/completion",
    ),
    test(
        "textDocument/declaration",
        "tests/features/semantic_navigation.rs",
        "document_declaration",
    ),
    test(
        "textDocument/definition",
        "tests/protocol/diagnostics.rs",
        "textDocument/definition",
    ),
    test(
        "textDocument/diagnostic",
        "tests/protocol/diagnostics.rs",
        "textDocument/diagnostic",
    ),
    test(
        "textDocument/didChange",
        "tests/protocol/diagnostics.rs",
        "textDocument/didChange",
    ),
    test(
        "textDocument/didClose",
        "tests/protocol/diagnostics.rs",
        "textDocument/didClose",
    ),
    test(
        "textDocument/didOpen",
        "tests/protocol/diagnostics.rs",
        "textDocument/didOpen",
    ),
    test(
        "textDocument/didSave",
        "tests/protocol/trace_policy.rs",
        "textDocument/didSave",
    ),
    test(
        "textDocument/documentHighlight",
        "tests/protocol/highlight.rs",
        "textDocument/documentHighlight",
    ),
    test(
        "textDocument/documentLink",
        "tests/features/document_link.rs",
        "routing::document_links",
    ),
    test(
        "textDocument/documentSymbol",
        "tests/protocol/diagnostics.rs",
        "textDocument/documentSymbol",
    ),
    test(
        "textDocument/foldingRange",
        "tests/protocol/diagnostics.rs",
        "textDocument/foldingRange",
    ),
    test(
        "textDocument/formatting",
        "tests/protocol/formatting.rs",
        "textDocument/formatting",
    ),
    test(
        "textDocument/hover",
        "tests/protocol/diagnostics.rs",
        "textDocument/hover",
    ),
    test(
        "textDocument/implementation",
        "tests/features/semantic_navigation.rs",
        "document_implementation",
    ),
    test(
        "textDocument/inlayHint",
        "tests/protocol/inlay_hints.rs",
        "textDocument/inlayHint",
    ),
    test(
        "textDocument/linkedEditingRange",
        "tests/protocol/selection_range.rs",
        "textDocument/linkedEditingRange",
    ),
    test(
        "textDocument/prepareCallHierarchy",
        "tests/protocol/call_hierarchy.rs",
        "textDocument/prepareCallHierarchy",
    ),
    test(
        "textDocument/prepareRename",
        "tests/protocol/diagnostics.rs",
        "textDocument/prepareRename",
    ),
    test(
        "textDocument/prepareTypeHierarchy",
        "tests/protocol/type_hierarchy.rs",
        "textDocument/prepareTypeHierarchy",
    ),
    test(
        "textDocument/rangeFormatting",
        "tests/protocol/formatting.rs",
        "textDocument/rangeFormatting",
    ),
    test(
        "textDocument/references",
        "tests/protocol/diagnostics.rs",
        "textDocument/references",
    ),
    test(
        "textDocument/rename",
        "tests/protocol/diagnostics.rs",
        "textDocument/rename",
    ),
    test(
        "textDocument/selectionRange",
        "tests/protocol/selection_range.rs",
        "textDocument/selectionRange",
    ),
    test(
        "textDocument/semanticTokens/full",
        "tests/protocol/semantic_tokens.rs",
        "textDocument/semanticTokens/full",
    ),
    test(
        "textDocument/semanticTokens/full/delta",
        "tests/protocol/semantic_tokens.rs",
        "textDocument/semanticTokens/full/delta",
    ),
    test(
        "textDocument/semanticTokens/range",
        "tests/protocol/semantic_tokens.rs",
        "textDocument/semanticTokens/range",
    ),
    test(
        "textDocument/signatureHelp",
        "tests/protocol/diagnostics.rs",
        "textDocument/signatureHelp",
    ),
    test(
        "textDocument/typeDefinition",
        "tests/features/semantic_navigation.rs",
        "document_type_definition",
    ),
    test(
        "typeHierarchy/subtypes",
        "tests/protocol/type_hierarchy.rs",
        "typeHierarchy/subtypes",
    ),
    test(
        "typeHierarchy/supertypes",
        "tests/protocol/type_hierarchy.rs",
        "typeHierarchy/supertypes",
    ),
    test(
        "window/logMessage",
        "tests/protocol/trace_policy.rs",
        "window/logMessage",
    ),
    test(
        "workspace/diagnostic",
        "tests/protocol/diagnostics.rs",
        "workspace/diagnostic",
    ),
    test(
        "workspace/diagnostic/refresh",
        "tests/protocol/diagnostic_refresh.rs",
        "workspace/diagnostic/refresh",
    ),
    test(
        "workspace/didChangeWatchedFiles",
        "tests/project/watcher_observation.rs",
        "workspace/didChangeWatchedFiles",
    ),
    test(
        "workspace/didChangeWorkspaceFolders",
        "tests/detached_workspace.rs",
        "a_workspace_folder_change_replans_and_preserves_open_text",
    ),
    test(
        "workspace/executeCommand",
        "tests/project/server_preload.rs",
        "workspace/executeCommand",
    ),
    test(
        "workspace/symbol",
        "tests/features/workspace_symbol.rs",
        "workspace/symbol",
    ),
    test(
        "workspace/willRenameFiles",
        "tests/protocol/file_rename.rs",
        "workspace/willRenameFiles",
    ),
    test(
        "workspaceSymbol/resolve",
        "tests/features/workspace_symbol.rs",
        "workspaceSymbol/resolve",
    ),
];

/// The evidence entry for `method`, when one is declared.
#[cfg(test)]
pub fn evidence_for(method: &str) -> Option<TestEvidence> {
    TEST_EVIDENCE
        .iter()
        .find(|(candidate, _)| *candidate == method)
        .map(|(_, evidence)| *evidence)
}

/// The LSP 3.17 method set and directions, fixed from the published meta model.
///
/// Source: the official 3.17 meta model at
/// `_specifications/lsp/3.17/metaModel/metaModel.json` in
/// `microsoft/language-server-protocol` (gh-pages blob
/// `ed0511f8b027f5968616656eae9a32724e187ae7`, `metaData.version == "3.17.0"`).
/// 93 methods: 67 requests and 26 notifications; 72 `clientToServer`, 19
/// `serverToClient`, 2 `both`.
///
/// The table is inlined as data rather than fetched or read from disk, so the
/// completeness test is hermetic and the baseline is auditable in review.
/// Three of the 93 carry a `since: 3.18.0` annotation even though the file's
/// `metaData.version` is `3.17.0` — `textDocument/inlineCompletion`,
/// `textDocument/rangesFormatting` and `workspace/foldingRange/refresh` — and
/// are part of this baseline because the published 3.17 meta model lists them.
///
/// [`METHODS`] must cover exactly these methods, with exactly these directions,
/// once its [`Section::Extension`] entries are excluded;
/// `catalog_covers_the_published_lsp_3_17_baseline` is the guard.
#[cfg(test)]
pub const LSP_3_17_BASELINE: &[(&str, Direction)] = &[
    ("$/cancelRequest", Direction::Both),
    ("$/logTrace", Direction::ServerToClientNotification),
    ("$/progress", Direction::Both),
    ("$/setTrace", Direction::ClientToServerNotification),
    (
        "callHierarchy/incomingCalls",
        Direction::ClientToServerRequest,
    ),
    (
        "callHierarchy/outgoingCalls",
        Direction::ClientToServerRequest,
    ),
    (
        "client/registerCapability",
        Direction::ServerToClientRequest,
    ),
    (
        "client/unregisterCapability",
        Direction::ServerToClientRequest,
    ),
    ("codeAction/resolve", Direction::ClientToServerRequest),
    ("codeLens/resolve", Direction::ClientToServerRequest),
    ("completionItem/resolve", Direction::ClientToServerRequest),
    ("documentLink/resolve", Direction::ClientToServerRequest),
    ("exit", Direction::ClientToServerNotification),
    ("initialize", Direction::ClientToServerRequest),
    ("initialized", Direction::ClientToServerNotification),
    ("inlayHint/resolve", Direction::ClientToServerRequest),
    (
        "notebookDocument/didChange",
        Direction::ClientToServerNotification,
    ),
    (
        "notebookDocument/didClose",
        Direction::ClientToServerNotification,
    ),
    (
        "notebookDocument/didOpen",
        Direction::ClientToServerNotification,
    ),
    (
        "notebookDocument/didSave",
        Direction::ClientToServerNotification,
    ),
    ("shutdown", Direction::ClientToServerRequest),
    ("telemetry/event", Direction::ServerToClientNotification),
    ("textDocument/codeAction", Direction::ClientToServerRequest),
    ("textDocument/codeLens", Direction::ClientToServerRequest),
    (
        "textDocument/colorPresentation",
        Direction::ClientToServerRequest,
    ),
    ("textDocument/completion", Direction::ClientToServerRequest),
    ("textDocument/declaration", Direction::ClientToServerRequest),
    ("textDocument/definition", Direction::ClientToServerRequest),
    ("textDocument/diagnostic", Direction::ClientToServerRequest),
    (
        "textDocument/didChange",
        Direction::ClientToServerNotification,
    ),
    (
        "textDocument/didClose",
        Direction::ClientToServerNotification,
    ),
    (
        "textDocument/didOpen",
        Direction::ClientToServerNotification,
    ),
    (
        "textDocument/didSave",
        Direction::ClientToServerNotification,
    ),
    (
        "textDocument/documentColor",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/documentHighlight",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/documentLink",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/documentSymbol",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/foldingRange",
        Direction::ClientToServerRequest,
    ),
    ("textDocument/formatting", Direction::ClientToServerRequest),
    ("textDocument/hover", Direction::ClientToServerRequest),
    (
        "textDocument/implementation",
        Direction::ClientToServerRequest,
    ),
    ("textDocument/inlayHint", Direction::ClientToServerRequest),
    (
        "textDocument/inlineCompletion",
        Direction::ClientToServerRequest,
    ), // since: 3.18.0
    ("textDocument/inlineValue", Direction::ClientToServerRequest),
    (
        "textDocument/linkedEditingRange",
        Direction::ClientToServerRequest,
    ),
    ("textDocument/moniker", Direction::ClientToServerRequest),
    (
        "textDocument/onTypeFormatting",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/prepareCallHierarchy",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/prepareRename",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/prepareTypeHierarchy",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/publishDiagnostics",
        Direction::ServerToClientNotification,
    ),
    (
        "textDocument/rangeFormatting",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/rangesFormatting",
        Direction::ClientToServerRequest,
    ), // since: 3.18.0
    ("textDocument/references", Direction::ClientToServerRequest),
    ("textDocument/rename", Direction::ClientToServerRequest),
    (
        "textDocument/selectionRange",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/semanticTokens/full",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/semanticTokens/full/delta",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/semanticTokens/range",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/signatureHelp",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/typeDefinition",
        Direction::ClientToServerRequest,
    ),
    (
        "textDocument/willSave",
        Direction::ClientToServerNotification,
    ),
    (
        "textDocument/willSaveWaitUntil",
        Direction::ClientToServerRequest,
    ),
    ("typeHierarchy/subtypes", Direction::ClientToServerRequest),
    ("typeHierarchy/supertypes", Direction::ClientToServerRequest),
    ("window/logMessage", Direction::ServerToClientNotification),
    ("window/showDocument", Direction::ServerToClientRequest),
    ("window/showMessage", Direction::ServerToClientNotification),
    (
        "window/showMessageRequest",
        Direction::ServerToClientRequest,
    ),
    (
        "window/workDoneProgress/cancel",
        Direction::ClientToServerNotification,
    ),
    (
        "window/workDoneProgress/create",
        Direction::ServerToClientRequest,
    ),
    ("workspace/applyEdit", Direction::ServerToClientRequest),
    (
        "workspace/codeLens/refresh",
        Direction::ServerToClientRequest,
    ),
    ("workspace/configuration", Direction::ServerToClientRequest),
    ("workspace/diagnostic", Direction::ClientToServerRequest),
    (
        "workspace/diagnostic/refresh",
        Direction::ServerToClientRequest,
    ),
    (
        "workspace/didChangeConfiguration",
        Direction::ClientToServerNotification,
    ),
    (
        "workspace/didChangeWatchedFiles",
        Direction::ClientToServerNotification,
    ),
    (
        "workspace/didChangeWorkspaceFolders",
        Direction::ClientToServerNotification,
    ),
    (
        "workspace/didCreateFiles",
        Direction::ClientToServerNotification,
    ),
    (
        "workspace/didDeleteFiles",
        Direction::ClientToServerNotification,
    ),
    (
        "workspace/didRenameFiles",
        Direction::ClientToServerNotification,
    ),
    ("workspace/executeCommand", Direction::ClientToServerRequest),
    (
        "workspace/foldingRange/refresh",
        Direction::ServerToClientRequest,
    ), // since: 3.18.0
    (
        "workspace/inlayHint/refresh",
        Direction::ServerToClientRequest,
    ),
    (
        "workspace/inlineValue/refresh",
        Direction::ServerToClientRequest,
    ),
    (
        "workspace/semanticTokens/refresh",
        Direction::ServerToClientRequest,
    ),
    ("workspace/symbol", Direction::ClientToServerRequest),
    (
        "workspace/willCreateFiles",
        Direction::ClientToServerRequest,
    ),
    (
        "workspace/willDeleteFiles",
        Direction::ClientToServerRequest,
    ),
    (
        "workspace/willRenameFiles",
        Direction::ClientToServerRequest,
    ),
    (
        "workspace/workspaceFolders",
        Direction::ServerToClientRequest,
    ),
    ("workspaceSymbol/resolve", Direction::ClientToServerRequest),
];

/// The catalog entry for `method`, if it is part of the surface.
#[cfg(test)]
pub fn entry_for(method: &str) -> Option<&'static MethodEntry> {
    METHODS.iter().find(|entry| entry.method == method)
}

/// The client-to-server requests this catalog marks `Supported` and serves from
/// the request table.
///
/// This is the catalog's half of the three-way symmetry check in
/// `server::dispatch`: it must equal both the advertised request capabilities
/// and the handler table's methods.
///
/// The filter is on [`Direction::ClientToServerRequest`] specifically:
/// [`Direction::Both`] methods (the two base-protocol notifications) and every
/// server-to-client method are excluded, because `Both` says the method exists
/// in either direction, not that this server serves it.
#[cfg(test)]
pub fn advertised_request_methods() -> Vec<&'static str> {
    METHODS
        .iter()
        .filter(|entry| {
            entry.section != Section::Extension
                && entry.status == Status::Supported
                && entry.direction == Direction::ClientToServerRequest
                && matches!(entry.entry, Entry::RequestTable(_))
        })
        .map(|entry| match entry.entry {
            Entry::RequestTable(method) => method,
            Entry::SessionLoop | Entry::Absent => unreachable!("filtered on RequestTable"),
        })
        .collect()
}

/// How many methods carry `status`.
#[cfg(test)]
pub fn count(status: Status) -> usize {
    METHODS
        .iter()
        .filter(|entry| entry.status == status)
        .count()
}

/// The coverage matrix, rendered from [`METHODS`].
///
#[cfg(test)]
pub fn markdown() -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    out.push_str(
        "<!-- Generated from crates/arkts/lsp/src/server/catalog.rs. Do not edit by hand. -->\n\n\
         # ArkTS LSP protocol coverage (LSP 3.17)\n\n\
         `crates/arkts/lsp/src/server/catalog.rs` is the single source of truth for the\n\
         per-method product status and its test evidence. This file is its rendering;\n\
         regenerate it with\n\n\
         ```text\n\
         cargo test -p arkts-lsp --lib -- --ignored regenerate_protocol_coverage_document\n\
         ```\n\n\
         The audit in\n\
         `server::coverage` compares the catalog with the request capabilities\n\
         `capabilities()` advertises, the methods `handler_table()` serves and the recorded\n\
         test evidence; a drift fails the audit naming the method, the rule and the fact.\n\n\
         Status values: **Supported** (implemented and served today), **Planned** (a\n\
         committed near-term item), **Not applicable** (the concept does not fit a\n\
         single-project ArkTS language server), **Deferred** (standard and meaningful, not\n\
         implemented and not scheduled). `Handler` is the dispatch entry point: the\n\
         request-table method key, `session loop`, or `—` when no server entry point\n\
         exists. `Client gate` names an evaluated client capability; `—` means the\n\
         capability is advertised unconditionally and the client decides whether to send\n\
         the request. `Test evidence` names the registered integration target that\n\
         exercises the method (a crate-relative path under `tests/`); `—` means the\n\
         method makes no `Supported` claim.\n\n\
         ## Maintaining a protocol method\n\n\
         1. Implement the handler and register its method key in\n   \
         `server::dispatch::handler_table`; `initialize`, `shutdown` and the `arkts/*`\n   \
         extensions are served by the session loop instead.\n\
         2. Advertise the capability in `server::capabilities::capabilities` when the\n   \
         method is a client-to-server request; do not advertise a method the handler\n   \
         table does not serve.\n\
         3. Update the `METHODS` entry in `server::catalog` (status, handler entry,\n   \
         client gate and reason). A method that is not implemented stays `Deferred`,\n   \
         `Planned` or `Not applicable` with its reason.\n\
         4. Add a real test and record its target path and anchor in\n   \
         `server::catalog::TEST_EVIDENCE`; the audit requires the file to exist, to\n   \
         contain `#[test]`, and to contain the anchor.\n\
         5. Regenerate this file with the ignored test above; an unchanged document is\n   \
         not rewritten. Then run `cargo test -p arkts-lsp --lib protocol_coverage_audit`.\n\n\
         ## Summary\n\n\
         | Status | Methods |\n\
         | --- | ---: |\n",
    );
    for status in Status::ALL {
        let _ = writeln!(out, "| {} | {} |", status.label(), count(*status));
    }
    out.push('\n');

    for section in SECTIONS {
        let _ = writeln!(out, "## {}\n", section.label());
        out.push_str(
            "| Method | Direction | Status | Client gate | Handler | Test evidence | Reason |\n",
        );
        out.push_str("| --- | --- | --- | --- | --- | --- | --- |\n");
        for entry in METHODS.iter().filter(|entry| entry.section == *section) {
            let evidence = evidence_for(entry.method)
                .map(|evidence| {
                    format!(
                        "`{}`",
                        evidence
                            .path
                            .strip_prefix("tests/")
                            .unwrap_or(evidence.path)
                    )
                })
                .unwrap_or_else(|| "—".to_string());
            let _ = writeln!(
                out,
                "| `{}` | {} | {} | {} | {} | {} | {} |",
                entry.method,
                entry.direction.label(),
                entry.status.label(),
                entry.gate.unwrap_or("—"),
                entry.entry.label(),
                evidence,
                entry.reason,
            );
        }
        out.push('\n');
    }
    out
}

/// The outcome of a document synchronization attempt.
#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentUpdate {
    /// The existing document already equals the rendering: nothing was written.
    Unchanged,
    /// The rendering differed and was handed to the writer.
    Written,
}

/// Write `rendered` only when it differs from the current document.
///
/// The comparison is the zero-write path the regeneration command relies on: an
/// unchanged catalog must not touch the generated file. `write` is injected so
/// the decision is testable without a filesystem side effect.
#[cfg(test)]
pub fn update_document(
    current: Option<&str>,
    rendered: &str,
    mut write: impl FnMut(&str) -> std::io::Result<()>,
) -> std::io::Result<DocumentUpdate> {
    if current == Some(rendered) {
        return Ok(DocumentUpdate::Unchanged);
    }
    write(rendered)?;
    Ok(DocumentUpdate::Written)
}

#[cfg(test)]
mod tests {
    use super::*;

    const COVERAGE_DOCUMENT: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../target/arkts-lsp-protocol-coverage.md"
    );

    #[test]
    #[ignore = "requires an explicit operator run to write the coverage matrix under target"]
    fn regenerate_protocol_coverage_document() {
        let output = std::path::Path::new(COVERAGE_DOCUMENT);
        std::fs::create_dir_all(output.parent().expect("a target directory"))
            .expect("create the target directory");
        let rendered = markdown();
        let current = match std::fs::read_to_string(COVERAGE_DOCUMENT) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => panic!("read {COVERAGE_DOCUMENT}: {error}"),
        };
        let update = update_document(current.as_deref(), &rendered, |text| {
            std::fs::write(COVERAGE_DOCUMENT, text)
        })
        .expect("synchronize the coverage document");
        eprintln!("{COVERAGE_DOCUMENT}: {update:?}");
    }

    /// An unchanged rendering must not touch the generated document: the
    /// regeneration command is run often, and a rewrite changes mtimes and
    /// invites accidental noise.
    #[test]
    fn an_unchanged_document_is_not_rewritten() {
        let rendered = markdown();
        let mut writes = 0usize;
        let update = update_document(Some(&rendered), &rendered, |_| {
            writes += 1;
            Ok(())
        })
        .expect("the unchanged path has no IO");
        assert_eq!(update, DocumentUpdate::Unchanged);
        assert_eq!(writes, 0, "an unchanged document writes nothing");

        let mut written = String::new();
        let update = update_document(Some("old"), &rendered, |text| {
            written.push_str(text);
            Ok(())
        })
        .expect("a changed document is written");
        assert_eq!(update, DocumentUpdate::Written);
        assert_eq!(written, rendered);
    }

    /// The evidence table is the method→test fact the audit consumes: a
    /// duplicate key or an out-of-order entry would make both the rendering and
    /// a "first match" lookup order-dependent.
    #[test]
    fn test_evidence_is_sorted_unique_and_supported_only() {
        let mut previous: Option<&str> = None;
        for (method, evidence) in TEST_EVIDENCE {
            if let Some(previous) = previous {
                assert!(
                    previous < *method,
                    "TEST_EVIDENCE must be sorted and unique: `{previous}` then `{method}`"
                );
            }
            previous = Some(method);
            assert!(
                evidence.path.starts_with("tests/") && evidence.path.ends_with(".rs"),
                "{method}: test evidence `{}` must be a tests/ target",
                evidence.path
            );
            let entry = entry_for(method)
                .unwrap_or_else(|| panic!("{method}: test evidence names an unknown method"));
            assert_eq!(
                entry.status,
                Status::Supported,
                "{method}: test evidence exists for a non-Supported method"
            );
        }
        for entry in METHODS
            .iter()
            .filter(|entry| entry.status == Status::Supported)
        {
            assert!(
                evidence_for(entry.method).is_some(),
                "{} is Supported but names no test evidence",
                entry.method
            );
        }
    }

    /// No method is listed twice: a duplicate would make the matrix ambiguous
    /// and let two statuses disagree about one method.
    #[test]
    fn catalog_methods_are_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for entry in METHODS {
            assert!(
                seen.insert(entry.method),
                "{} is listed more than once",
                entry.method
            );
        }
    }

    /// The catalog's standard surface is **exactly** the published LSP 3.17
    /// meta model: no method may be missing and none may be invented, and every
    /// direction must match the model. This is the guard the review asked for;
    /// it is what would have caught the five omissions and three direction
    /// errors this test was written for.
    #[test]
    fn catalog_covers_the_published_lsp_3_17_baseline() {
        let catalog: std::collections::BTreeMap<&str, Direction> = METHODS
            .iter()
            .filter(|entry| entry.section != Section::Extension)
            .map(|entry| (entry.method, entry.direction))
            .collect();
        let baseline: std::collections::BTreeMap<&str, Direction> =
            LSP_3_17_BASELINE.iter().copied().collect();

        assert_eq!(
            LSP_3_17_BASELINE.len(),
            93,
            "the pinned 3.17 baseline is 93 methods (67 requests + 26 notifications)"
        );
        assert_eq!(
            baseline.len(),
            LSP_3_17_BASELINE.len(),
            "the pinned baseline must not repeat a method"
        );

        let missing: Vec<&str> = baseline
            .keys()
            .copied()
            .filter(|method| !catalog.contains_key(method))
            .collect();
        assert!(
            missing.is_empty(),
            "these LSP 3.17 methods are in the published meta model but missing from the catalog: {missing:?}"
        );
        let extra: Vec<&str> = catalog
            .keys()
            .copied()
            .filter(|method| !baseline.contains_key(method))
            .collect();
        assert!(
            extra.is_empty(),
            "these catalog methods are not in the published LSP 3.17 meta model: {extra:?}"
        );

        let wrong: Vec<String> = baseline
            .iter()
            .filter_map(|(method, baseline_direction)| {
                let catalog_direction = catalog.get(method)?;
                (catalog_direction != baseline_direction).then(|| {
                    format!(
                        "{method}: catalog {} != baseline {}",
                        catalog_direction.label(),
                        baseline_direction.label()
                    )
                })
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "these catalog directions disagree with the published LSP 3.17 meta model: {wrong:?}"
        );
    }

    /// `Both` is one meta-model direction, not a capability: a `both` method
    /// (the two base-protocol notifications) is never an advertised
    /// client-to-server request.
    #[test]
    fn both_direction_is_not_a_server_capability() {
        let both: Vec<&str> = LSP_3_17_BASELINE
            .iter()
            .filter(|(_, direction)| *direction == Direction::Both)
            .map(|(method, _)| *method)
            .collect();
        assert_eq!(both, vec!["$/cancelRequest", "$/progress"]);
        for method in both {
            assert_eq!(
                entry_for(method).map(|entry| entry.direction),
                Some(Direction::Both),
                "{method} is a `both` method"
            );
            assert!(
                !advertised_request_methods().contains(&method),
                "{method} must not be counted as an advertised request capability"
            );
        }
        assert!(!Direction::Both.is_server_request());
    }

    /// Every entry carries a reason, and every section is populated: the
    /// acceptance criterion is per-section coverage with a reason, not a flat
    /// list.
    #[test]
    fn every_section_is_present_and_every_entry_has_a_reason() {
        for section in SECTIONS {
            assert!(
                METHODS.iter().any(|entry| entry.section == *section),
                "section {:?} has no methods",
                section
            );
        }
        for entry in METHODS {
            assert!(
                !entry.reason.trim().is_empty(),
                "{} has no reason",
                entry.method
            );
        }
    }

    /// A `Supported` client-to-server request is either served by the request
    /// table under its own method name or explicitly by the session loop, and
    /// nothing else claims an entry point. The request-table names are then
    /// cross-checked against `handler_table()` in `server::dispatch`.
    #[test]
    fn supported_requests_name_a_handler_and_nothing_else_does() {
        for entry in METHODS {
            let supported_request = entry.status == Status::Supported
                && entry.direction == Direction::ClientToServerRequest;
            match entry.entry {
                Entry::RequestTable(method) => {
                    assert!(
                        supported_request,
                        "{} names a request-table handler but is not a supported client request",
                        entry.method
                    );
                    assert_eq!(
                        method, entry.method,
                        "the request-table key must be the method's own name"
                    );
                }
                Entry::SessionLoop => assert!(
                    supported_request,
                    "{} claims the session loop but is not a supported client request",
                    entry.method
                ),
                Entry::Absent => assert!(
                    !supported_request
                        || matches!(
                            entry.method,
                            // The three supported client requests the session
                            // loop serves rather than the request table.
                            "initialize" | "shutdown" | "arkts/reloadProject"
                        ),
                    "{} is a supported client request with no entry point",
                    entry.method
                ),
            }
        }
    }

    /// The document-sync statuses and the `DOCUMENT_SYNC` claims are two views
    /// of one fact; either direction drifting fails here, and `capabilities()`
    /// builds the wire options from the claims.
    #[test]
    fn document_sync_status_matches_the_sync_claims() {
        let supported = |method: &str| {
            let entry = entry_for(method).unwrap_or_else(|| panic!("{method} is catalogued"));
            assert_eq!(
                entry.status,
                Status::Supported,
                "{method} must be supported"
            );
        };
        let deferred = |method: &str| {
            let entry = entry_for(method).unwrap_or_else(|| panic!("{method} is catalogued"));
            assert_eq!(entry.status, Status::Deferred, "{method} must be deferred");
        };

        if DOCUMENT_SYNC.open_close {
            supported("textDocument/didOpen");
            supported("textDocument/didClose");
        } else {
            deferred("textDocument/didOpen");
            deferred("textDocument/didClose");
        }
        if DOCUMENT_SYNC.incremental {
            supported("textDocument/didChange");
        } else {
            deferred("textDocument/didChange");
        }
        match DOCUMENT_SYNC.save_include_text {
            Some(_) => supported("textDocument/didSave"),
            None => deferred("textDocument/didSave"),
        }
        // willSave/willSaveWaitUntil are not declared by the sync claims.
        deferred("textDocument/willSave");
        deferred("textDocument/willSaveWaitUntil");
    }

    /// The advertised set is exactly the request-table-supported client
    /// requests, ordered so the symmetry test can compare it directly.
    #[test]
    fn advertised_request_methods_are_the_supported_request_table_entries() {
        let mut advertised = advertised_request_methods();
        advertised.sort_unstable();
        let mut expected: Vec<&str> = METHODS
            .iter()
            .filter(|entry| {
                matches!(entry.entry, Entry::RequestTable(_)) && entry.section != Section::Extension
            })
            .map(|entry| entry.method)
            .collect();
        expected.sort_unstable();
        assert_eq!(advertised, expected);
        assert!(
            !advertised.is_empty(),
            "the catalog must describe at least one served request"
        );
    }
}
