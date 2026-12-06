//! The lossless JSON/JSON5/JSONC formatter backend.
//!
//! # Contract
//!
//! * **Lossless.** The candidate is built from the shared CST's tokens, never
//!   from a `serde_json::Value`. Key order, string quote/escape spelling,
//!   number spelling, comments and trailing-comma presence are emitted exactly
//!   as written. Only trivia whitespace and the final newline change.
//! * **Comment-safe.** Every comment appears in the candidate, in source
//!   order. A comment that ends its source line stays on that line after one
//!   space; a leading comment becomes its own line at the item's indentation;
//!   a member's internal comment stays inline around the colon unless a line
//!   comment (or a multi-line block comment) forces the following syntax onto
//!   a fresh line.
//! * **Fail closed.** Original and candidate both pass the dialect's
//!   authoritative semantic parser, the candidate is re-parsed through the
//!   shared CST, and a significant-token fingerprint (trivia whitespace
//!   ignored, comments and every non-trivia spelling kept) must match. Any
//!   failure returns an error and no text.
//! * **Bounded.** Input bytes, output bytes, CST nodes/depth/string bytes and
//!   document nodes/depth are explicit budgets.
//! * **No style file.** There is no `hapx-fmt.json5`, no `--config` and no
//!   discovery. The options are values a caller passes in.
//!
//! # Defaults fixed by the committed DevEco corpus
//!
//! `crates/format/tests/fixtures/deveco/26.0.0.851` fixes two spaces per level,
//! one object member / array element per line, inline empty containers,
//! `key: value`, the comma at the end of its item, and the comment placement
//! above. The corpus tests in `crates/config/tests/deveco_corpus.rs` enforce
//! every JSON/JSON5 golden byte-for-byte; the malformed cases are rejected
//! (DevEco rewrites them, hapx must not).

mod dialect;
mod layout;

use std::fmt;

use hapx_format::{
    FormatBudget, FormatError, FormatOptions, IndentStyle, LineEnding, RenderStatistics, Renderer,
};

use crate::syntax::CstLimits;

pub use dialect::FormatDialect;

use layout::Layout;

/// The budgets one configuration format call runs under.
///
/// The two halves are separate because they bound different work: the CST
/// limits bound the tolerant parse, the document/render limits bound the shared
/// [`hapx_format::Doc`] and its rendering. A caller that lowers one does not
/// silently lower the other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConfigFormatBudget {
    /// Maximum UTF-8 bytes of the input document.
    pub max_input_bytes: usize,
    /// Maximum UTF-8 bytes of the rendered candidate.
    pub max_output_bytes: usize,
    /// Maximum nodes in the shared document arena.
    pub max_doc_nodes: usize,
    /// Maximum nodes on the document's longest root-to-leaf path.
    pub max_doc_depth: usize,
    /// Maximum nodes in the tolerant CST.
    pub max_cst_nodes: usize,
    /// Maximum document nesting the tolerant CST records.
    pub max_cst_depth: usize,
    /// Maximum decoded bytes of one string token in the CST.
    pub max_cst_string_bytes: usize,
    /// Maximum node visits performed by renderer fit probes.
    ///
    /// The configuration layout emits no groups, so it performs no probes; the
    /// field stays here because the renderer budget is a complete value.
    pub max_layout_probe_steps: usize,
}

impl ConfigFormatBudget {
    /// Default input-byte budget: 4 MiB.
    pub const DEFAULT_MAX_INPUT_BYTES: usize = 4 * 1024 * 1024;
    /// Default output-byte budget: 8 MiB.
    pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
    /// Default document-node budget: 1 000 000 nodes.
    pub const DEFAULT_MAX_DOC_NODES: usize = 1_000_000;
    /// Default document-depth budget: 1 024 nodes.
    pub const DEFAULT_MAX_DOC_DEPTH: usize = 1_024;
    /// Default CST-node budget: 200 000 nodes.
    pub const DEFAULT_MAX_CST_NODES: usize = 200_000;
    /// Default CST-depth budget: 128 levels.
    pub const DEFAULT_MAX_CST_DEPTH: usize = 128;
    /// Default CST string budget: 4 MiB of decoded string content.
    pub const DEFAULT_MAX_CST_STRING_BYTES: usize = 4 * 1024 * 1024;
    /// Default probe budget: 2 000 000 node visits.
    pub const DEFAULT_MAX_LAYOUT_PROBE_STEPS: usize = 2_000_000;

    /// The tolerant parser's limits, derived from this budget.
    #[must_use]
    pub fn cst_limits(self) -> CstLimits {
        CstLimits {
            max_nodes: self.max_cst_nodes,
            max_depth: self.max_cst_depth,
            max_string_bytes: self.max_cst_string_bytes,
        }
    }

    /// The shared renderer's limits, derived from this budget.
    #[must_use]
    pub fn render_budget(self) -> FormatBudget {
        FormatBudget {
            max_input_bytes: self.max_input_bytes,
            max_output_bytes: self.max_output_bytes,
            max_doc_nodes: self.max_doc_nodes,
            max_nesting_depth: self.max_doc_depth,
            max_layout_probe_steps: self.max_layout_probe_steps,
        }
    }
}

impl Default for ConfigFormatBudget {
    fn default() -> Self {
        Self {
            max_input_bytes: Self::DEFAULT_MAX_INPUT_BYTES,
            max_output_bytes: Self::DEFAULT_MAX_OUTPUT_BYTES,
            max_doc_nodes: Self::DEFAULT_MAX_DOC_NODES,
            max_doc_depth: Self::DEFAULT_MAX_DOC_DEPTH,
            max_cst_nodes: Self::DEFAULT_MAX_CST_NODES,
            max_cst_depth: Self::DEFAULT_MAX_CST_DEPTH,
            max_cst_string_bytes: Self::DEFAULT_MAX_CST_STRING_BYTES,
            max_layout_probe_steps: Self::DEFAULT_MAX_LAYOUT_PROBE_STEPS,
        }
    }
}

/// The complete style input of the configuration backend.
///
/// [`ConfigFormatOptions::default`] is the corpus-fixed configuration default:
/// two spaces per level and one member/element per line. The line width does
/// **not** change the emitted layout — objects and non-empty arrays always
/// break — it only decides which over-long unbreakable lines are reported as
/// degradations, so the neutral 80 columns stays in place rather than inventing
/// an unmeasured factory value.
///
/// The line ending and the final-newline presence are taken from the input
/// document (CRLF stays CRLF, LF stays LF, a document without a final line
/// break gains none). `format.line_ending` is the fallback for a document with
/// no line break at all; `format.final_newline` is likewise only the fallback
/// and never adds a newline the input did not have.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ConfigFormatOptions {
    /// Layout width, line ending fallback and indentation.
    pub format: FormatOptions,
    /// The parse/render budgets.
    pub budget: ConfigFormatBudget,
}

impl ConfigFormatOptions {
    /// The DevEco-corpus default the shared backend exposes to its CLI/LSP
    /// consumers.
    pub const fn deveco() -> ConfigFormatOptions {
        ConfigFormatOptions {
            format: FormatOptions {
                indent_style: IndentStyle::Spaces,
                indent_width: 2,
                line_width: 80,
                line_ending: LineEnding::Lf,
                final_newline: true,
            },
            budget: ConfigFormatBudget {
                max_input_bytes: ConfigFormatBudget::DEFAULT_MAX_INPUT_BYTES,
                max_output_bytes: ConfigFormatBudget::DEFAULT_MAX_OUTPUT_BYTES,
                max_doc_nodes: ConfigFormatBudget::DEFAULT_MAX_DOC_NODES,
                max_doc_depth: ConfigFormatBudget::DEFAULT_MAX_DOC_DEPTH,
                max_cst_nodes: ConfigFormatBudget::DEFAULT_MAX_CST_NODES,
                max_cst_depth: ConfigFormatBudget::DEFAULT_MAX_CST_DEPTH,
                max_cst_string_bytes: ConfigFormatBudget::DEFAULT_MAX_CST_STRING_BYTES,
                max_layout_probe_steps: ConfigFormatBudget::DEFAULT_MAX_LAYOUT_PROBE_STEPS,
            },
        }
    }
}

impl Default for ConfigFormatOptions {
    fn default() -> Self {
        Self::deveco()
    }
}

/// The result of a successful format.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigFormatOutput {
    /// The candidate text; nothing else may be written.
    pub text: String,
    /// Whether `text` differs from the input.
    pub changed: bool,
    /// What the shared renderer measured.
    pub statistics: RenderStatistics,
}

/// Why no candidate was produced.
///
/// Every variant means the same thing for a caller: write nothing. The document
/// is unchanged, and a CLI must report the error instead of a diff.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigFormatError {
    /// The input is larger than [`ConfigFormatBudget::max_input_bytes`].
    InputTooLarge {
        /// The configured limit.
        limit: usize,
        /// The input's actual size.
        observed: usize,
    },
    /// The tolerant CST reported a structural error.
    Syntax {
        /// The diagnostic code (`json5-unclosed-object`, ...).
        code: &'static str,
        /// The stable message.
        message: String,
    },
    /// The tolerant CST reached one of its budgets.
    Degraded {
        /// What was capped.
        what: &'static str,
        /// The limit that was reached.
        limit: usize,
    },
    /// The document is not a single supported value shape.
    Structure {
        /// A stable explanation.
        reason: String,
    },
    /// The dialect's authoritative semantic parser rejected `text`.
    Invalid {
        /// The dialect name.
        dialect: &'static str,
        /// The parser's message.
        reason: String,
    },
    /// The shared renderer failed (output bytes, nodes, depth, ...).
    Render(FormatError),
    /// The candidate did not re-parse as the same valid document.
    CandidateInvalid {
        /// The parser's message.
        reason: String,
    },
    /// The candidate's non-trivia spelling differs from the input's.
    CandidateChanged {
        /// The first difference, for a readable report.
        reason: String,
    },
}

impl fmt::Display for ConfigFormatError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigFormatError::InputTooLarge { limit, observed } => write!(
                formatter,
                "configuration input is {observed} bytes, over the {limit}-byte budget"
            ),
            ConfigFormatError::Syntax { code, message } => {
                write!(formatter, "configuration syntax error {code}: {message}")
            }
            ConfigFormatError::Degraded { what, limit } => {
                write!(
                    formatter,
                    "configuration parse stopped at the {what} budget of {limit}"
                )
            }
            ConfigFormatError::Structure { reason } => {
                write!(
                    formatter,
                    "configuration structure cannot be formatted: {reason}"
                )
            }
            ConfigFormatError::Invalid { dialect, reason } => {
                write!(formatter, "{dialect} document is not valid: {reason}")
            }
            ConfigFormatError::Render(error) => write!(formatter, "layout failed: {error}"),
            ConfigFormatError::CandidateInvalid { reason } => {
                write!(formatter, "formatted candidate does not re-parse: {reason}")
            }
            ConfigFormatError::CandidateChanged { reason } => {
                write!(
                    formatter,
                    "formatted candidate changed significant text: {reason}"
                )
            }
        }
    }
}

impl std::error::Error for ConfigFormatError {}

/// Format one configuration document, or return why no candidate exists.
///
/// The function is pure: it reads no file, environment, clock or style config
/// and writes nothing. `dialect` decides the semantic contract; see
/// [`FormatDialect`].
///
/// The output preserves the input's line ending and final-newline presence;
/// `options.format.line_ending` is only the fallback for a document that has no
/// line break at all.
///
/// An empty document is the corpus's empty boundary: it formats to the empty
/// document (preserving a UTF-8 BOM when present) and is not sent to a semantic
/// parser, because no JSON dialect accepts zero bytes as a value.
pub fn format_config(
    text: &str,
    dialect: FormatDialect,
    options: &ConfigFormatOptions,
) -> Result<ConfigFormatOutput, ConfigFormatError> {
    let budget = options.budget;
    if text.len() > budget.max_input_bytes {
        return Err(ConfigFormatError::InputTooLarge {
            limit: budget.max_input_bytes,
            observed: text.len(),
        });
    }

    let (bom, content) = split_bom(text);
    let limits = budget.cst_limits();
    if content.is_empty() {
        let candidate = bom.to_owned();
        return Ok(ConfigFormatOutput {
            changed: candidate != text,
            text: candidate,
            statistics: RenderStatistics::default(),
        });
    }

    let document =
        crate::ConfigDocument::parse_with_limits(content, crate::ConfigDialect::Json5, &limits);
    if let Some(degraded) = document.degraded().first() {
        return Err(match degraded {
            crate::Degraded::Budget { what, limit } => ConfigFormatError::Degraded {
                what,
                limit: *limit,
            },
            other => ConfigFormatError::Syntax {
                code: "degraded",
                message: other.message(),
            },
        });
    }
    if let Some(error) = document.syntax_diagnostics().first() {
        return Err(ConfigFormatError::Syntax {
            code: error.code,
            message: error.message.clone(),
        });
    }

    // JSON5's authoritative parse is the one the shared `ConfigDocument`
    // already ran; strict JSON and JSONC need their own rule.
    let original_value = match dialect {
        FormatDialect::Json5 => {
            document
                .semantic()
                .cloned()
                .ok_or_else(|| ConfigFormatError::Invalid {
                    dialect: dialect.name(),
                    reason: document
                        .semantic_error()
                        .unwrap_or("the json5 parser rejected the document")
                        .to_owned(),
                })?
        }
        _ => dialect
            .semantic(content, &limits)
            .map_err(|reason| ConfigFormatError::Invalid {
                dialect: dialect.name(),
                reason,
            })?,
    };

    let line_ending = detect_line_ending(content).unwrap_or(options.format.line_ending);
    // The corpus fixes the final newline as *presence-preserving*: a document
    // that ended with a line break keeps exactly one; one that did not (the
    // `boundary_no_final_newline` case) gains none.
    let final_newline = {
        let trimmed = content.trim_end_matches([' ', '\t']);
        trimmed.ends_with('\n') || trimmed.ends_with('\r')
    };
    let format = FormatOptions {
        line_ending,
        final_newline,
        ..options.format
    };
    let layout = Layout::new(content, document.cst(), budget);
    let layout = layout.document()?;
    let candidate_document = if bom.is_empty() {
        layout
    } else {
        hapx_format::Doc::concat([hapx_format::Doc::text(bom), layout])
    }
    .with_source(text);
    let rendered = Renderer::new(budget.render_budget())
        .render(&candidate_document, &format)
        .map_err(ConfigFormatError::Render)?;

    let (candidate_bom, candidate_content) = split_bom(&rendered.text);
    if candidate_bom != bom {
        return Err(ConfigFormatError::CandidateChanged {
            reason: "the byte-order mark was not preserved".to_owned(),
        });
    }
    let candidate = crate::Cst::parse_with_limits(candidate_content, &limits);
    if let Some(degraded) = candidate.degraded().first() {
        return Err(ConfigFormatError::CandidateInvalid {
            reason: degraded.message(),
        });
    }
    if let Some(error) = candidate.errors().first() {
        return Err(ConfigFormatError::CandidateInvalid {
            reason: format!(
                "{} at byte {}",
                error.message,
                usize::from(error.range.start())
            ),
        });
    }
    let candidate_value = dialect
        .semantic(candidate_content, &limits)
        .map_err(|reason| ConfigFormatError::CandidateInvalid { reason })?;

    fingerprint(content, document.cst(), &candidate, candidate_content)?;

    if candidate_value != original_value {
        return Err(ConfigFormatError::CandidateChanged {
            reason: "the semantic value changed".to_owned(),
        });
    }

    Ok(ConfigFormatOutput {
        text: rendered.text,
        changed: rendered.changed,
        statistics: rendered.statistics,
    })
}

fn split_bom(text: &str) -> (&str, &str) {
    match text.strip_prefix('\u{feff}') {
        Some(content) => ("\u{feff}", content),
        None => ("", text),
    }
}

/// The line ending the document already uses, by majority.
///
/// `None` means the document contains no line break at all, so the caller's
/// [`FormatOptions::line_ending`] fallback applies. A tie between CRLF and LF
/// breaks resolves to LF deterministically.
fn detect_line_ending(text: &str) -> Option<LineEnding> {
    let bytes = text.as_bytes();
    let mut crlf = 0usize;
    let mut lf = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            if index > 0 && bytes[index - 1] == b'\r' {
                crlf += 1;
            } else {
                lf += 1;
            }
        }
    }
    match crlf.cmp(&lf) {
        std::cmp::Ordering::Greater => Some(LineEnding::Crlf),
        std::cmp::Ordering::Less => Some(LineEnding::Lf),
        std::cmp::Ordering::Equal if crlf > 0 => Some(LineEnding::Lf),
        std::cmp::Ordering::Equal => None,
    }
}

/// One non-trivia token, with comment line terminators normalised away.
#[derive(Debug, PartialEq, Eq)]
struct SignificantToken {
    kind: crate::syntax::JsonTokenKind,
    text: String,
}

/// Compare the original and candidate token streams.
///
/// Trivia whitespace is ignored. Comments and every non-trivia spelling are
/// kept; a line comment's trailing `\r` (part of a CRLF terminator the lexer
/// leaves inside the comment token) is normalised because it is line-ending
/// trivia, not comment text.
fn fingerprint(
    original: &str,
    original_cst: &crate::Cst,
    candidate: &crate::Cst,
    candidate_text: &str,
) -> Result<(), ConfigFormatError> {
    let before = significant_tokens(original, original_cst);
    let after = significant_tokens(candidate_text, candidate);
    if before == after {
        return Ok(());
    }
    let position = before
        .iter()
        .zip(after.iter())
        .position(|(left, right)| left != right)
        .unwrap_or(before.len().min(after.len()));
    let describe = |tokens: &[SignificantToken]| {
        tokens
            .get(position)
            .map_or_else(|| "<end>".to_owned(), |token| format!("{:?}", token.text))
    };
    Err(ConfigFormatError::CandidateChanged {
        reason: format!(
            "first difference at token {position}: input {}, candidate {}",
            describe(&before),
            describe(&after)
        ),
    })
}

fn significant_tokens(text: &str, cst: &crate::Cst) -> Vec<SignificantToken> {
    cst.tokens()
        .iter()
        .filter(|token| {
            !token.kind.is_trivia() || token.kind == crate::syntax::JsonTokenKind::Comment
        })
        .map(|token| {
            let mut spelling = &text[token.range];
            if token.kind == crate::syntax::JsonTokenKind::Comment && spelling.starts_with("//") {
                spelling = spelling.strip_suffix('\r').unwrap_or(spelling);
            }
            SignificantToken {
                kind: token.kind,
                text: spelling.to_owned(),
            }
        })
        .collect()
}
