//! Protocol-agnostic configuration-language values.
//!
//! The grammar vocabulary ([`ConfigDialect`], [`ConfigRole`], [`Degraded`],
//! [`ConfigLimits`], diagnostics) now has one owner in `hapx-config`; this
//! module re-exports it so the language server's existing paths stay stable.
//!
//! Nothing in this module (or anywhere under `config_lang`) depends on
//! `lsp_types`: LSP projection happens in `features::config`, which converts
//! these values into `CompletionItem`/`Hover`/`Diagnostic`. Every range here is
//! a **UTF-8 byte range** over the document text; the projection layer is the
//! only place a [`LineIndex`](crate::text::LineIndex) is consulted.

use crate::text::TextRange;

pub use hapx_config::model::{
    ConfigDiagnostic, ConfigDialect, ConfigLimits, ConfigRole, Degraded, DiagnosticSeverity,
};

/// The kind of a completion candidate, for `CompletionItemKind` projection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    Property,
    Value,
    EnumMember,
    Snippet,
    Required,
}

/// One protocol-agnostic completion candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigCompletion {
    pub label: String,
    pub kind: CompletionKind,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    /// Exactly the text to insert; never includes the surrounding syntax.
    pub insert_text: String,
    /// Whether `insert_text` is an LSP snippet (`$1`, `${1:...}`).
    pub insert_text_is_snippet: bool,
    /// The byte range the insertion replaces.
    pub replace: TextRange,
    /// A stable sort key; the projection layer must not reorder.
    pub sort_text: String,
}

/// How complete a completion answer is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompletionCompleteness {
    Complete,
    Truncated,
    /// No schema and no resource index: the empty answer means "unknown", not
    /// "nothing exists".
    Unavailable,
}

/// A completion answer plus its completeness verdict.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionOutcome {
    pub items: Vec<ConfigCompletion>,
    pub completeness: CompletionCompleteness,
    pub degraded: Vec<Degraded>,
}

impl CompletionOutcome {
    pub fn unavailable(reason: Degraded) -> CompletionOutcome {
        CompletionOutcome {
            items: Vec::new(),
            completeness: CompletionCompleteness::Unavailable,
            degraded: vec![reason],
        }
    }

    pub fn empty() -> CompletionOutcome {
        CompletionOutcome {
            items: Vec::new(),
            completeness: CompletionCompleteness::Complete,
            degraded: Vec::new(),
        }
    }

    /// `CompletionList.isIncomplete`: anything but a complete answer.
    pub fn is_incomplete(&self) -> bool {
        !matches!(self.completeness, CompletionCompleteness::Complete)
    }
}

/// A hover answer: the node's full markdown plus the range it describes.
///
/// The markdown is not bounded by a display budget — the schema node's own
/// title, type, description, every enumerated value, default and deprecation
/// are all carried — so there is no hover-specific truncation to degrade. A
/// schema or registry that could not be read is reported on
/// [`ConfigAnalysis::degraded`], not here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoverOutcome {
    pub markdown: String,
    pub range: TextRange,
}

/// The result of analyzing one caret position against a document and a schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigAnalysis {
    pub completions: CompletionOutcome,
    pub hover: Option<HoverOutcome>,
    pub diagnostics: Vec<ConfigDiagnostic>,
    pub degraded: Vec<Degraded>,
}

impl ConfigAnalysis {
    /// An answer that claims nothing.
    pub fn empty() -> ConfigAnalysis {
        ConfigAnalysis {
            completions: CompletionOutcome::empty(),
            hover: None,
            diagnostics: Vec::new(),
            degraded: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_incompleteness_follows_the_verdict() {
        assert!(!CompletionOutcome::empty().is_incomplete());
        assert!(
            CompletionOutcome {
                items: Vec::new(),
                completeness: CompletionCompleteness::Truncated,
                degraded: Vec::new(),
            }
            .is_incomplete()
        );
        assert!(
            CompletionOutcome::unavailable(Degraded::NoSchema {
                role: ConfigRole::AppManifest,
                reason: "not verified".to_string(),
            })
            .is_incomplete()
        );
    }
}
