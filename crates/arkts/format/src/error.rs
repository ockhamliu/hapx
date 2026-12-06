//! Structured formatter failures.
//!
//! The formatter never returns partial text: every variant means the caller
//! receives no writable candidate at all. Diagnostics carry a byte offset into
//! the input the caller handed in, so a CLI or language server can locate the
//! refusal without the formatter knowing anything about files, URIs or LSP
//! ranges.

use std::fmt;

use hapx_format::FormatError;

/// Why the formatter refused to produce a candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ArktsFormatError {
    /// The source mixes line-ending conventions, or contains a lone carriage
    /// return, so a single deterministic line ending cannot be preserved.
    LineEndings {
        /// Human-readable explanation.
        detail: &'static str,
    },
    /// A lexical error from the shared lexer (for example an unterminated
    /// string, template or block comment).
    Lexical {
        /// Byte offset into the input.
        offset: usize,
        /// Stable lexer message.
        message: String,
    },
    /// A parser error that the formatter cannot recover without guessing.
    Syntax {
        /// Byte offset into the input.
        offset: usize,
        /// Stable parser message.
        message: String,
    },
    /// The recovered lossless tree contains an `Error` or `ErrorExpression`
    /// node, so the region's structure cannot be judged safely.
    ErrorNode {
        /// Byte offset into the input where the error node starts.
        offset: usize,
    },
    /// A candidate was rendered but did not pass re-lex/re-parse or the
    /// significant-token/ASI safety checks.
    Candidate {
        /// Which check failed.
        check: &'static str,
        /// Locatable detail.
        detail: String,
    },
    /// The shared document renderer exceeded a budget or rejected the
    /// document's structure.
    Render(FormatError),
}

impl ArktsFormatError {
    pub(crate) fn lexical(offset: usize, message: impl Into<String>) -> Self {
        Self::Lexical {
            offset,
            message: message.into(),
        }
    }

    pub(crate) fn syntax(offset: usize, message: impl Into<String>) -> Self {
        Self::Syntax {
            offset,
            message: message.into(),
        }
    }

    pub(crate) fn candidate(check: &'static str, detail: impl Into<String>) -> Self {
        Self::Candidate {
            check,
            detail: detail.into(),
        }
    }
}

impl fmt::Display for ArktsFormatError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineEndings { detail } => write!(formatter, "{detail}"),
            Self::Lexical { offset, message } => {
                write!(formatter, "lexical error at byte {offset}: {message}")
            }
            Self::Syntax { offset, message } => {
                write!(formatter, "syntax error at byte {offset}: {message}")
            }
            Self::ErrorNode { offset } => write!(
                formatter,
                "the parser recovered an error node at byte {offset}; the region is not safe to reformat"
            ),
            Self::Candidate { check, detail } => {
                write!(formatter, "candidate rejected by {check}: {detail}")
            }
            Self::Render(error) => write!(formatter, "render rejected the document: {error}"),
        }
    }
}

impl std::error::Error for ArktsFormatError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Render(error) => Some(error),
            _ => None,
        }
    }
}

impl From<FormatError> for ArktsFormatError {
    fn from(error: FormatError) -> Self {
        Self::Render(error)
    }
}
