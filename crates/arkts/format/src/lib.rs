//! Protocol- and IO-free ArkTS/ETS/TS/JS formatter.
//!
//! This crate is the shared source formatter the CLI and the language
//! server consume. It takes UTF-8 source text, an
//! [`arkts_syntax::ParseConfig`] and [`hapx_format::FormatOptions`], and returns
//! either candidate text or a structured [`ArktsFormatError`]. It knows
//! nothing about paths, projects, LSP types, edits or a CLI, and it performs no
//! IO.
//!
//! # One lexer and one parser
//!
//! The lossless CST comes from [`arkts_syntax`]; there is no second lexer,
//! parser or token model here. Layout is an iterative walk over that CST that
//! builds a [`Doc`](hapx_format::Doc) for the shared renderer. No part of the
//! walk recurses on tree depth, so a 4 000-term call chain or a deeply nested
//! literal is bounded by the renderer budget rather than by the call stack.
//!
//! # Fail-closed contract
//!
//! [`format`] returns **no candidate at all** unless the rendered text:
//!
//! * re-parses with the same configuration without a syntax or lexical error
//!   and without a recovered `Error` node;
//! * has exactly the input's significant `(kind, text)` fingerprint (comments
//!   and spelling included, whitespace excepted);
//! * preserves every automatic-semicolon-insertion-sensitive line break
//!   (`return`, `throw`, `break`, `continue`, `yield`, postfix `++`/`--`).
//!
//! Lexical errors, unrecoverable parser errors, `Error` nodes, mixed line
//! endings and exhausted budgets therefore produce a structured error, never a
//! partial or destructive candidate.
//!
//! # Deliberate limits
//!
//! * There is no style-file discovery and no `--config`: the caller supplies
//!   [`FormatOptions`], and [`default_options`] records the style fixed by the
//!   committed DevEco corpus.
//! * Semicolons are preserved exactly. The formatter neither inserts nor
//!   removes one.
//! * Imports are never sorted or deduplicated.
//! * Declaration blocks are never added or removed. A bare `if`/`for` body
//!   stays bare even though DevEco sometimes adds braces; adding braces would
//!   change the significant-token fingerprint and is therefore outside this
//!   backend's safety envelope.
//! * A node without a dedicated layout rule is printed from its direct
//!   children in source order with role-based spacing; it is never reordered or
//!   respelled. A structure the parser already marked as an error is refused
//!   for the whole file rather than reformatted heuristically.
//! * `` owns the empty-edit LSP response; this crate only answers "a
//!   candidate exists" or "no candidate".
//! * Formatting is a bounded, synchronous call with no cancellation channel.
//!   A caller that cancels an LSP request drops the task and its result; the
//!   formatter never writes through a shared buffer, so a dropped candidate
//!   cannot reach an editor.

#![deny(missing_docs)]
#![forbid(unsafe_code)]

mod error;
mod fingerprint;
mod layout;
mod validate;

use arkts_syntax::{ParseConfig, ParseOutput, parse_with_config};
use hapx_format::{Doc, Rendered, Renderer};

pub use hapx_format::{
    FormatBudget, FormatError, FormatErrorKind, FormatOptions, IndentStyle, LineEnding,
};

pub use error::ArktsFormatError;
pub use fingerprint::{Fingerprint, FingerprintToken};

/// The fixed factory default for ArkTS/ETS/TS source.
///
/// The values are the ones the committed DevEco 26.0.0.851 corpus fixes
/// (`crates/format/tests/fixtures/deveco/26.0.0.851`): two spaces per level and
/// a 120-column target. JavaScript callers pass four spaces, as the
/// `javascript/success` corpus case records; line endings and final-newline
/// presence are always taken from the source, because changing those bytes
/// would change the document image.
#[must_use]
pub fn default_options() -> FormatOptions {
    FormatOptions {
        indent_style: IndentStyle::Spaces,
        indent_width: 2,
        line_width: 120,
        line_ending: LineEnding::Lf,
        final_newline: true,
    }
}

/// A parsed source document that can be formatted repeatedly.
///
/// Construction accepts a document only when the shared parser can produce a
/// tree with no error node. One narrow recovery is applied before refusing:
/// when a `>=` token inside a generic type-parameter list prevented the parse
/// (`<T,U>=…`), the grammar-required space is inserted and the result is
/// accepted only if the repaired text parses completely cleanly. The original
/// tree is kept for the fingerprint and ASI checks.
#[derive(Clone, Debug)]
pub struct ArktsDocument {
    source: String,
    config: ParseConfig,
    original: ParseOutput,
    parsed: ParseOutput,
    recovered: bool,
    line_ending: Option<LineEnding>,
}

impl ArktsDocument {
    /// Parses `source` with `config`.
    ///
    /// # Errors
    ///
    /// Returns [`ArktsFormatError`] for mixed line endings, a lexical or
    /// unrecoverable syntax error, or a recovered error node.
    pub fn parse(source: &str, config: ParseConfig) -> Result<Self, ArktsFormatError> {
        let line_ending = detect_line_ending(source)?;
        let original = parse_with_config(source, config);
        if original.errors.is_empty() && validate::first_error_node(&original.green).is_none() {
            return Ok(Self {
                source: source.to_owned(),
                config,
                parsed: original.clone(),
                original,
                recovered: false,
                line_ending,
            });
        }

        let offsets = validate::generic_close_offsets(&original.green);
        if !offsets.is_empty()
            && let Some(repaired) = validate::repair_generic_closers(source, &offsets)
        {
            let parsed = parse_with_config(&repaired, config);
            if parsed.errors.is_empty() && validate::first_error_node(&parsed.green).is_none() {
                return Ok(Self {
                    source: source.to_owned(),
                    config,
                    original,
                    parsed,
                    recovered: true,
                    line_ending,
                });
            }
        }

        if let Some(error) = original.errors.first() {
            let offset = usize::from(error.range.start());
            if validate::is_lexical_error(error) {
                Err(ArktsFormatError::lexical(offset, error.message.clone()))
            } else {
                Err(ArktsFormatError::syntax(offset, error.message.clone()))
            }
        } else if let Some(offset) = validate::first_error_node(&original.green) {
            Err(ArktsFormatError::ErrorNode { offset })
        } else {
            // The parser produced neither a diagnostic nor an error node, so
            // the tree is safe by construction; this arm only keeps the
            // function total if a future parser changes that invariant.
            Ok(Self {
                source: source.to_owned(),
                config,
                parsed: original.clone(),
                original,
                recovered: false,
                line_ending,
            })
        }
    }

    /// The exact source image this document was parsed from.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// The grammar inputs used for every parse during formatting.
    #[must_use]
    pub fn config(&self) -> ParseConfig {
        self.config
    }

    /// The raw parser diagnostics from the input.
    ///
    /// Empty for a document built from clean input. A
    /// [`recovered`](Self::recovered) document still reports the original
    /// diagnostic that the generic-closer repair resolved.
    #[must_use]
    pub fn errors(&self) -> &[arkts_syntax::SyntaxError] {
        &self.original.errors
    }

    /// Whether the generic-closer recovery was needed.
    #[must_use]
    pub fn recovered(&self) -> bool {
        self.recovered
    }

    /// The input's significant-token fingerprint.
    #[must_use]
    pub fn fingerprint(&self) -> Fingerprint {
        Fingerprint::from_tree(&self.original.green)
    }

    /// The line-ending convention observed in the source, if it has one.
    #[must_use]
    pub fn line_ending(&self) -> Option<LineEnding> {
        self.line_ending
    }

    /// Renders and validates a candidate with `options` and `budget`.
    ///
    /// The source's line ending and final-newline presence override the
    /// corresponding [`FormatOptions`] fields: those are bytes of the document
    /// image, not style. Indentation style/width and line width remain the
    /// caller's.
    ///
    /// # Errors
    ///
    /// Returns [`ArktsFormatError`] when a budget is exceeded, the renderer
    /// rejects the document, or the candidate fails re-parse, fingerprint or
    /// ASI validation. No partial text is returned.
    pub fn format(
        &self,
        options: &FormatOptions,
        budget: FormatBudget,
    ) -> Result<Rendered, ArktsFormatError> {
        let mut effective = *options;
        if let Some(line_ending) = self.line_ending {
            effective.line_ending = line_ending;
        }
        effective.final_newline = self.source.ends_with('\n');

        if self.source.len() > budget.max_input_bytes {
            let empty = Doc::empty().with_source(self.source.clone());
            return Renderer::new(budget)
                .render(&empty, &effective)
                .map_err(ArktsFormatError::Render);
        }

        let mut document = layout::build(
            &self.parsed.green,
            self.config.language_mode == arkts_syntax::LanguageMode::EtsStatic,
        );
        if self.source.starts_with('\u{feff}') {
            document = Doc::concat([Doc::text("\u{feff}"), document]);
        }
        let document = document.with_source(self.source.clone());
        let rendered = Renderer::new(budget).render(&document, &effective)?;
        validate::validate_candidate(&self.original.green, &rendered.text, self.config)?;
        Ok(rendered)
    }
}

/// Formats source text and returns a safety-validated candidate.
///
/// This is the backend entry point. It performs no IO, reads no environment
/// and consults no clock; the only inputs are the text, the grammar
/// configuration, the style options and the budget.
///
/// # Errors
///
/// Returns [`ArktsFormatError`] for an unsupported/malformed source, a
/// rendered candidate that fails validation, or an exhausted budget. A failed
/// call yields no candidate.
pub fn format(
    source: &str,
    config: ParseConfig,
    options: &FormatOptions,
    budget: FormatBudget,
) -> Result<Rendered, ArktsFormatError> {
    ArktsDocument::parse(source, config)?.format(options, budget)
}

fn detect_line_ending(source: &str) -> Result<Option<LineEnding>, ArktsFormatError> {
    let bytes = source.as_bytes();
    let mut saw_lf = false;
    let mut saw_crlf = false;
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'\r' => {
                if bytes.get(index + 1) == Some(&b'\n') {
                    saw_crlf = true;
                    index += 2;
                } else {
                    return Err(ArktsFormatError::LineEndings {
                        detail: "the source contains a lone carriage return; refusing to choose a line ending",
                    });
                }
            }
            b'\n' => {
                saw_lf = true;
                index += 1;
            }
            _ => index += 1,
        }
    }
    if saw_lf && saw_crlf {
        return Err(ArktsFormatError::LineEndings {
            detail: "the source mixes LF and CRLF line endings",
        });
    }
    Ok(if saw_crlf {
        Some(LineEnding::Crlf)
    } else if saw_lf {
        Some(LineEnding::Lf)
    } else {
        None
    })
}
