//! The language server's compatibility facade over the shared syntax crate.
//!
//! The lexer, parser, lossless CST, typed AST and member-head tables live in
//! `arkts-syntax`. This module **re-exports** them under their
//! historical `crate::syntax::…` paths so every analysis, feature and protocol
//! module keeps one import site and there is no second parser. It adds exactly
//! two things of its own:
//!
//! * [`incremental`] — the single-item reparse/splice seam, which lives here
//!   because it is driven by the server's edit pipeline (`text::edit`'s
//!   [`ByteEdit`](crate::text::ByteEdit)) and accounts its parses in the
//!   server's runtime metrics; and
//! * the parse entry points, which attach the server's parse lifecycle guard
//!   ([`ParseOutput::attach`]) so `LifecycleClass::ParseOutput` keeps counting
//!   every whole-file parse and every incremental reparse exactly as it did
//!   when the parser lived in this crate.
//!
//! The parse functions here are therefore the tracked counterparts of
//! `arkts_syntax`'s: they take the server's [`FileText`](crate::text::FileText)
//! and share its generation with the tree's tokens, so a mapped generation is
//! still parsed in place and nothing materialises a heap copy.
//!
//! Dependency direction is one way: `arkts-lsp` depends on `arkts-syntax`,
//! never the reverse. `tests/architecture/layer_guard.rs` and
//! `crates/arkts/syntax/tests/dependency_direction.rs` pin it.

pub mod incremental;

pub use arkts_syntax::{
    Binding, BindingKind, Children, ChildrenIter, Decorator, DynamicImport, DynamicImportSpecifier,
    FunctionSignature, GreenChild, GreenElement, GreenNode, GreenToken, Item, ItemKind,
    LanguageMode, Lexed, Module, Parameter, ParameterVisibility, ParseConfig, ParseOutput,
    SyntaxError, SyntaxFeature, SyntaxFeatureSet, SyntaxKind, Token, TokenKind, ast,
    can_start_binding, config, declaration_head, ends_declaration, error, event, green, keyword,
    kind, lex, lexer, member_head, parser, reserved_word, selection, starts_declaration,
    starts_member_head, text, tree, typed_ast,
};
pub use incremental::{
    FallbackReason, IncrementalCounters, ReparseDecision, ReparseOutcome, ReparseStats,
    reparse_after_edit,
};

use crate::metrics::lifecycle::LifecycleClass;
use crate::text::FileText;

/// Attach the server's parse lifecycle account to one parse.
///
/// One account per construction — a whole-file parse and an incremental
/// reparse both produce a new [`ParseOutput`] and therefore a new account — and
/// `ParseOutput`'s `Clone` shares it, so `live` counts parses with at least one
/// owner.
fn accounted(output: ParseOutput) -> ParseOutput {
    output.attach(LifecycleClass::ParseOutput.track())
}

/// Parse `source` with the default backend and return AST plus errors.
///
/// Convenience wrapper: `RecursiveDescentParser.parse(source)`.
pub fn parse(source: &str) -> ParseOutput {
    accounted(arkts_syntax::parse(source))
}

/// Parse `source` with explicit language and grammar capability inputs.
pub fn parse_with_config(source: &str, config: ParseConfig) -> ParseOutput {
    accounted(arkts_syntax::parse_with_config(source, config))
}

/// Parse an immutable text generation with the default backend.
pub fn parse_file(text: &FileText) -> ParseOutput {
    accounted(arkts_syntax::parse_file(text.syntax_generation()))
}

/// Parse an immutable text generation with explicit language and grammar
/// capability inputs, sharing that generation with the tree's tokens.
pub fn parse_file_with_config(text: &FileText, config: ParseConfig) -> ParseOutput {
    accounted(arkts_syntax::parse_file_with_config(
        text.syntax_generation(),
        config,
    ))
}

/// Parse `source` with the default backend.
pub fn parse_module(source: &str) -> ParseOutput {
    accounted(arkts_syntax::parse_module(source))
}

/// Parse `source` with explicit language and grammar capability inputs.
pub fn parse_module_with_config(source: &str, config: ParseConfig) -> ParseOutput {
    accounted(arkts_syntax::parse_module_with_config(source, config))
}

/// The parser.
///
/// The implementation is `arkts_syntax::RecursiveDescentParser`; this wrapper
/// exists only to attach the server's parse lifecycle account to the parse each
/// method returns, so the tracked free functions above and a direct
/// `RecursiveDescentParser` call count the same.
#[derive(Debug, Clone, Copy, Default)]
pub struct RecursiveDescentParser;

impl RecursiveDescentParser {
    /// Parse `source` with explicit language and grammar capability inputs.
    pub fn parse_with_config(&mut self, source: &str, config: ParseConfig) -> ParseOutput {
        accounted(arkts_syntax::parse_with_config(source, config))
    }

    /// Parse an immutable text generation, with explicit language and grammar
    /// capability inputs.
    pub fn parse_file_with_config(&mut self, text: &FileText, config: ParseConfig) -> ParseOutput {
        accounted(arkts_syntax::parse_file_with_config(
            text.syntax_generation(),
            config,
        ))
    }

    /// Parse `source` with the default configuration.
    pub fn parse(&mut self, source: &str) -> ParseOutput {
        accounted(arkts_syntax::parse(source))
    }

    /// Parse an immutable text generation with the default configuration.
    pub fn parse_file(&mut self, text: &FileText) -> ParseOutput {
        accounted(arkts_syntax::parse_file(text.syntax_generation()))
    }
}
