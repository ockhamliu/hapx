//! Pure queries over [`AnalysisSnapshot`]s (design §10.1): features never
//! read files, environment variables, or send LSP messages. (The navigation
//! features cross into non-open dependency files through the analysis
//! module graph, which owns that file access; features themselves stay
//! snapshot-driven.)
//!
//! [`routing`] is the one owner of document ownership and capability policy:
//! which pipeline a URI's path names, what each capability answers per route
//! (the closed-buffer rule included), and how a routed answer is assembled with
//! its result-id identity. A capability declares a [`routing::DocumentPolicy`]
//! instead of restating the four-way split in `server::dispatch`.

pub mod call_hierarchy;
pub(crate) mod caret;
pub mod code_action;
pub mod completion;
pub mod config;
pub mod definition;
pub mod diagnostic_codes;
pub(crate) mod diagnostic_quickfix;
pub mod diagnostics;
pub mod document_link;
pub mod document_symbol;
pub mod file_rename;
pub mod folding;
pub mod format;
pub mod highlight;
pub mod hover;
// The protocol projection of the shared inlay-hint facts.
pub(crate) mod inlay_hints;
pub mod lsp_projection;
pub(crate) mod member_context;
pub(crate) mod navigation;
// The protocol projection of the shared declaration/typeDefinition/
// implementation target query.
pub mod navigation_targets;
pub mod references;
pub mod rename;
pub(crate) mod request;
mod resolver;
pub mod resource;
pub mod routing;
pub mod selection;
pub mod semantic_tokens;
pub mod signature_help;
// `textDocument/prepareTypeHierarchy` and the two hierarchy edge requests
// the protocol projection of `analysis::type_hierarchy`.
pub mod type_hierarchy;
// `workspace/symbol` and `workspaceSymbol/resolve`: the protocol
// projection of the compact `analysis::SymbolCatalog`.
pub mod workspace_symbol;

/// The request context is reachable by name because [`rename::index_first_path`]
/// takes one as its argument, and the request layer builds one over the
/// published inputs; the module itself stays crate-internal, so the only
/// exposed item is the type and its constructor.
pub use request::RequestContext;

pub use diagnostics::{
    WorkspaceCompleteness, WorkspaceOutcome, document_diagnostics, result_id_for,
    to_lsp_diagnostic, workspace_report_once,
};
pub use document_symbol::document_symbols;
pub use folding::folding_ranges;
