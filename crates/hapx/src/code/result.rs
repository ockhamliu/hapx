// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The versioned `hapx-code-query/1` document.
//!
//! One document is the complete answer to one query. Its stable fields are the
//! ones an agent needs to decide whether the answer is usable: the actual
//! backend and execution mode, the content digest the answer was computed
//! against, the query-specific payload, and the completeness/warning statement.
//! A failure never fabricates a payload; it carries a `status` and a `warning`
//! instead.
//!
//! # Status contract
//!
//! | `status` | `complete` | Meaning |
//! | --- | --- | --- |
//! | `ok` | true | the query completed and the answer is usable |
//! | `empty` | true | the query completed and found nothing |
//! | `incomplete` | false | an answer was produced but the backend could not prove completeness |
//! | `ambiguous` | false | a `--symbol` target matched more than one declaration; the query was not run and `result` is the candidate list |
//! | `cancelled` | false | the run was stopped cooperatively |
//! | `timeout` | false | the backend did not answer within the bound |
//! | `unsupported` | false | the backend does not implement the query |
//! | `failed` | false | the backend failed before producing an answer |
//!
//! Discovery and argument errors happen before a document exists: they exit
//! `2` with a message on stderr and write nothing to stdout.

use serde::Serialize;

use super::{
    completion::CompletionReport,
    coords::{ScalarRange, WireEncoding, WireRange},
    edit_plan::EditPlan,
    target::{QueryKind, ScalarPosition},
};

/// The document schema identifier.
pub(crate) const SCHEMA: &str = "hapx-code-query/1";

/// The backend that answered the query.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Backend {
    /// A temporary DevEco `standardIndex.js` LSP session.
    Deveco,
    /// The in-process native analysis over a frozen snapshot.
    Native,
}

/// The execution mode.
///
/// `standalone` answers from an in-process load or a temporary backend session;
/// `sharedHost` answers from a short-lived session on the user-global
/// `hapx serve lsp-host`. The field is part of the versioned document so a
/// caller can always tell which one answered.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Mode {
    Standalone,
    SharedHost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Status {
    Ok,
    Empty,
    Incomplete,
    /// A name target matched more than one declaration; the query was not run
    /// and the candidates are the answer.
    Ambiguous,
    Cancelled,
    Timeout,
    Unsupported,
    Failed,
}

impl Status {
    pub(crate) fn complete(self) -> bool {
        matches!(self, Self::Ok | Self::Empty)
    }

    /// The process exit code this status maps to.
    pub(crate) fn exit_code(self) -> i32 {
        match self {
            Self::Ok | Self::Empty => 0,
            // An answer exists but its completeness is not proven, or the name
            // target did not resolve to one declaration.
            Self::Incomplete | Self::Ambiguous | Self::Cancelled => 1,
            // No usable answer was produced.
            Self::Timeout | Self::Unsupported | Self::Failed => 3,
        }
    }
}

/// Where the queried text came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ContentSource {
    Disk,
    Stdin,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Warning {
    pub code: String,
    pub message: String,
}

impl Warning {
    pub(crate) fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ContentReport {
    pub source: ContentSource,
    pub sha256: String,
    pub bytes: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TargetReport {
    /// The queried file; absent for a name query.
    pub file: Option<String>,
    pub at: Option<ScalarPosition>,
    /// The requested declaration name; absent for a file/position query.
    pub name: Option<String>,
    /// The declaration a `--symbol` target resolved to, when it resolved. Its
    /// `file`/`range` are the same facts `file`/`at` carry, and its
    /// `contentVersion` is the identity a position query can compare against.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved: Option<Box<MatchReport>>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ProjectReport {
    pub root: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HoverContents {
    pub kind: String,
    pub value: String,
}

/// One resolved source location.
///
/// `range` is the CLI/JSON coordinate contract (1-based scalar). It is absent
/// only when the file's text could not be read, in which case `protocolRange`
/// and `columnEncoding` are the honest fallback and a warning says so.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocationReport {
    pub uri: String,
    pub file: Option<String>,
    pub range: Option<ScalarRange>,
    pub protocol_range: WireRange,
    pub column_encoding: String,
}

/// One outline entry, recursively.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SymbolReport {
    pub name: String,
    pub detail: Option<String>,
    pub kind: String,
    pub range: Option<ScalarRange>,
    pub selection_range: Option<ScalarRange>,
    pub protocol_range: WireRange,
    pub protocol_selection_range: WireRange,
    pub children: Vec<SymbolReport>,
}

/// The requested name and the filters it was interpreted with.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NameQueryReport {
    pub name: String,
    pub match_mode: String,
    pub kinds: Vec<String>,
    pub file: Option<String>,
    pub module: Option<String>,
    pub owner: Option<String>,
    pub scopes: Vec<String>,
    pub include_locals: bool,
}

/// One declaration the search found.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MatchReport {
    pub name: String,
    pub qualified_name: String,
    pub kind: String,
    pub module: Option<String>,
    pub file: String,
    pub source: String,
    pub range: ScalarRange,
    pub selection_range: ScalarRange,
    pub content_version: String,
    pub owner: Option<String>,
    pub local: bool,
}

/// The indexed corpus and the reasons it may not be the whole answer.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IndexReport {
    pub scopes: Vec<String>,
    pub files: usize,
    pub symbols: usize,
    pub complete: bool,
    pub truncated: bool,
    pub stopped: Option<String>,
    pub reasons: Vec<Warning>,
    pub inputs: IndexInputsReport,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct IndexInputsReport {
    pub targets: usize,
    pub loaded: usize,
    pub truncated: bool,
    pub failures: usize,
    pub complete: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum QueryAnswer {
    Hover {
        contents: HoverContents,
        range: Option<ScalarRange>,
        protocol_range: Option<WireRange>,
    },
    Locations {
        locations: Vec<LocationReport>,
    },
    Symbols {
        symbols: Vec<SymbolReport>,
    },
    Matches {
        query: Box<NameQueryReport>,
        matches: Vec<MatchReport>,
        index: Box<IndexReport>,
    },
    /// A name target that did not resolve to one declaration. The candidates
    /// are the complete (or, for `incomplete`, the known) match set, and the
    /// index account says why the target could not be chosen. A consumer adds
    /// `--file`, `--module`, `--kind`, `--owner` or an owner-qualified name
    /// from these entries.
    Candidates {
        query: Box<NameQueryReport>,
        candidates: Vec<MatchReport>,
        index: Box<IndexReport>,
    },
    /// One backend completion list, with a plan for every candidate whose edits
    /// could be proven.
    Completion {
        items: Vec<CompletionReport>,
        is_incomplete: bool,
    },
    /// The rename plan. This release never applies it.
    Rename {
        new_name: String,
        plan: EditPlan,
    },
}

/// The complete versioned document.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QueryResult {
    pub schema: &'static str,
    pub query: QueryKind,
    pub mode: Mode,
    pub backend: Backend,
    pub target: TargetReport,
    pub project: ProjectReport,
    pub content: ContentReport,
    pub position_encoding: WireEncoding,
    pub status: Status,
    pub complete: bool,
    pub warnings: Vec<Warning>,
    pub result: Option<QueryAnswer>,
}

/// The facts every document shares, independent of what the backend answered.
#[derive(Clone, Debug)]
pub(crate) struct ResultMeta {
    pub query: QueryKind,
    pub mode: Mode,
    pub backend: Backend,
    pub target: TargetReport,
    pub project: ProjectReport,
    pub content: ContentReport,
    pub position_encoding: WireEncoding,
}

impl QueryResult {
    /// Finish a document: `complete` always mirrors the status, so no caller
    /// can publish `status: "failed"` with `complete: true`.
    pub(crate) fn new(
        meta: ResultMeta,
        status: Status,
        warnings: Vec<Warning>,
        result: Option<QueryAnswer>,
    ) -> Self {
        Self {
            schema: SCHEMA,
            query: meta.query,
            mode: meta.mode,
            backend: meta.backend,
            target: meta.target,
            project: meta.project,
            content: meta.content,
            position_encoding: meta.position_encoding,
            status,
            complete: status.complete(),
            warnings,
            result,
        }
    }
}
