// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The query vocabulary shared by every `hapx code` backend.
//!
//! A query is a [`QueryKind`] plus a [`QueryTarget`]. The target names the
//! source file and, for the three position queries, one [`ScalarPosition`] in
//! the command-line coordinate system: 1-based lines and 1-based columns that
//! count Unicode scalar values. The wire coordinate systems (UTF-8/16/32 code
//! units) live in [`super::coords`]; nothing here knows a protocol encoding.

use std::path::PathBuf;

use serde::Serialize;

use arkts_lsp::analysis::{SymbolIndexLimits, SymbolKind, SymbolScopeSet};

/// The queries this release exposes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum QueryKind {
    Hover,
    Definition,
    References,
    Symbols,
    /// A project-wide declaration search by name (`hapx code symbol`).
    Symbol,
    /// Read-only completion candidates and their edit plans.
    Completion,
    /// A read-only rename plan for a position or one unique name.
    Rename,
}

impl QueryKind {
    /// The stable name used by the CLI, JSON and diagnostics.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Hover => "hover",
            Self::Definition => "definition",
            Self::References => "references",
            Self::Symbols => "symbols",
            Self::Symbol => "symbol",
            Self::Completion => "completion",
            Self::Rename => "rename",
        }
    }

    /// The LSP method the DevEco backend asks for this query.
    pub(crate) fn method(self) -> &'static str {
        match self {
            Self::Hover => "textDocument/hover",
            Self::Definition => "textDocument/definition",
            Self::References => "textDocument/references",
            Self::Symbols => "textDocument/documentSymbol",
            Self::Completion => "textDocument/completion",
            Self::Rename => "textDocument/rename",
            // The native declaration index serves the name search. The DevEco
            // backend is never asked: its workspace/symbol is a server-defined
            // substring query and cannot prove the exact declaration, scope or
            // kind filters this contract requires.
            Self::Symbol => "workspace/symbol",
        }
    }

    /// Whether the query needs a position inside the target file.
    pub(crate) fn needs_position(self) -> bool {
        matches!(
            self,
            Self::Hover | Self::Definition | Self::References | Self::Completion | Self::Rename
        )
    }
}

impl std::fmt::Display for QueryKind {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// A 1-based line and a 1-based column counted in Unicode scalar values.
///
/// The command line parses exactly this shape; the validation against the
/// target text happens in [`super::plan`], because only the plan owns the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ScalarPosition {
    pub line: u32,
    pub column: u32,
}

impl ScalarPosition {
    /// Parse the `LINE:COL` spelling.
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let (line, column) = raw
            .split_once(':')
            .ok_or_else(|| format!("--at expects LINE:COL, got {raw:?}"))?;
        let parse = |value: &str, name: &str| {
            value
                .parse::<u32>()
                .ok()
                .filter(|value| *value > 0)
                .ok_or_else(|| {
                    format!("--at {name} must be a positive 1-based integer, got {value:?}")
                })
        };
        Ok(Self {
            line: parse(line, "line")?,
            column: parse(column, "column")?,
        })
    }
}

/// What one query is about: a whole file, one position in it, or a name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum QueryTarget {
    File { file: PathBuf },
    Position { file: PathBuf, at: ScalarPosition },
    Name(NameQuery),
}

/// One declaration-name query, before discovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NameQuery {
    /// The requested spelling, possibly owner-qualified (`User.name`).
    pub name: String,
    /// Case-insensitive substring search instead of exact matching.
    pub fuzzy: bool,
    /// Empty means every kind.
    pub kinds: Vec<SymbolKind>,
    /// Restrict to one file; also exposes that file's local declarations.
    pub file: Option<PathBuf>,
    /// Restrict to one project module.
    pub module: Option<String>,
    /// Restrict to declarations owned by this exact owner-qualified
    /// declaration (`User`, `User.method`); `None` keeps every owner.
    pub owner: Option<String>,
    /// The declaration scopes to search; the CLI default is project source.
    pub scopes: SymbolScopeSet,
    /// The index's work bounds. The defaults are the documented 8,192 files
    /// and 262,144 declarations; `--max-files`/`--max-symbols` override them.
    pub limits: SymbolIndexLimits,
}

impl QueryTarget {
    pub(crate) fn file(&self) -> Option<&std::path::Path> {
        match self {
            Self::File { file } | Self::Position { file, .. } => Some(file),
            Self::Name(_) => None,
        }
    }

    pub(crate) fn at(&self) -> Option<ScalarPosition> {
        match self {
            Self::File { .. } | Self::Name(_) => None,
            Self::Position { at, .. } => Some(*at),
        }
    }

    pub(crate) fn name(&self) -> Option<&NameQuery> {
        match self {
            Self::Name(query) => Some(query),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_requires_two_positive_integers() {
        assert_eq!(
            ScalarPosition::parse("3:14").unwrap(),
            ScalarPosition {
                line: 3,
                column: 14
            }
        );
        for raw in ["3", "0:1", "1:0", "a:1", "1:b", "-1:2", "1:2:3"] {
            assert!(ScalarPosition::parse(raw).is_err(), "{raw:?}");
        }
    }
}
