//! Fault-tolerant ArkTS/TypeScript syntax layer.
//!
//! Produces a recoverable lossless CST, the compatibility AST, the typed AST
//! views and syntax errors for text this crate is handed. This crate does not
//! access projects, SDKs, files or the analysis state (design §10.1): it is
//! IO-free and protocol-free so the language server and the formatter share
//! exactly one lexer and parser.
//!
//! # Coordinates
//!
//! Every position and range in this crate is `text-size`'s
//! [`TextSize`](text::TextPosition)/[`TextRange`](text::TextRange): a byte
//! offset and a half-open byte range into the UTF-8 text the tree was parsed
//! from. The crate never converts to or from an editor coordinate; that is the
//! caller's adapter edge.
//!
//! # Text generations
//!
//! A parse's tokens do not copy the source: a token stores a range bound to the
//! immutable [`FileText`] generation it was cut from, so every token reads its
//! text where it already lives and the tree reconstructs the input exactly.
//! [`FileText`] is a cheap handle over an owned `Arc<str>` OR over storage a
//! caller supplies through [`TextSource`](text::TextSource) — the language
//! server's read-only file mapping is the one such implementation — so this
//! crate stays free of file IO while still parsing a caller's generation in
//! place.
//!
//! # Dependency direction
//!
//! The crate depends on `text-size` and `unicode-ident` only. It must never
//! depend on `arkts-lsp`, `hapx`, `hapx-project`, `hapx-format`, `lsp-types`
//! or the mmap crate; the language server and the formatter depend on it, not
//! the other way round. `tests/dependency_direction.rs` guards that direction.

pub mod ast;
pub mod config;
pub mod declaration_head;
pub mod error;
pub mod event;
pub mod green;
pub mod keyword;
pub mod kind;
pub mod lexer;
pub mod member_head;
pub mod parser;
pub mod selection;
pub mod text;
pub mod tree;
pub mod typed_ast;

pub use ast::{
    Binding, BindingKind, Decorator, DynamicImport, DynamicImportSpecifier, FunctionSignature,
    Item, ItemKind, Module, Parameter, ParameterVisibility,
};
pub use config::{LanguageMode, LanguageModeError, ParseConfig, SyntaxFeature, SyntaxFeatureSet};
pub use declaration_head::{ends_declaration, starts_declaration};
pub use error::SyntaxError;
pub use green::{Children, ChildrenIter, GreenChild, GreenElement, GreenNode, GreenToken};
pub use keyword::{can_start_binding, reserved_word};
pub use kind::SyntaxKind;
pub use lexer::{Lexed, Token, TokenKind, lex, lex_with_mode};
pub use member_head::starts_member_head;
pub use parser::{
    ParseOutput, RecursiveDescentParser, parse_file, parse_file_with_config, parse_module,
    parse_module_with_config,
};
pub use selection::{SELECTION_CHAIN_MAX, selection_chain};
pub use text::{FileText, TextPosition, TextRange};

/// Parse `source` with the default backend and return AST plus errors.
///
/// Convenience wrapper: `RecursiveDescentParser.parse(source)`.
pub fn parse(source: &str) -> ParseOutput {
    let mut parser = RecursiveDescentParser;
    parser.parse(source)
}

/// Parse `source` with explicit language and grammar capability inputs.
pub fn parse_with_config(source: &str, config: ParseConfig) -> ParseOutput {
    let mut parser = RecursiveDescentParser;
    parser.parse_with_config(source, config)
}
