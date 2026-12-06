//! The lossless HarmonyOS XML formatter backend.
//!
//! # What this module owns
//!
//! [`XmlDocument`] is a lossless event/token model, not a DOM: every
//! declaration, doctype, processing instruction, comment, CDATA section, start
//! tag, end tag, attribute, entity reference and text run keeps its exact
//! source spelling and byte offset. Formatting builds a [`Doc`]
//! from those slices and only inserts line breaks and indentation between
//! tokens of a parent that is *provably* element-only. There is no DOM
//! serializer, no entity expansion, no attribute sorting and no namespace
//! repair.
//!
//! [`format()`] is the safe entry point. It parses the input, renders a
//! candidate, re-parses that candidate and compares the structural
//! [`XmlFingerprint`]. A mismatch — or any malformed input, external entity,
//! invalid UTF-8, line-ending ambiguity or exceeded [`FormatBudget`] — returns
//! an [`XmlFormatError`] and **no candidate text at all**. The parser and
//! renderer never open a file, never resolve an external entity and never use
//! the network.

mod fingerprint;
mod render;
mod syntax;

use std::fmt;
use std::sync::Arc;

use crate::{
    Doc, FormatBudget, FormatError, FormatOptions, IndentStyle, LineEnding, Rendered, Renderer,
};

pub use fingerprint::XmlFingerprint;
pub use syntax::{XmlParseError, XmlParseErrorKind, XmlToken, XmlTokenKind};

/// The fixed factory default for HarmonyOS XML resources and configuration.
///
/// Four spaces per level and a 120-column target, fixed by the committed DevEco
/// 26.0.0.851 corpus. The line ending and final newline are not really style
/// choices: [`XmlDocument::render`] takes both from the source. The line ending
/// here applies only to inputs that contain no line ending, and `final_newline`
/// is a neutral placeholder that rendering always overrides.
#[must_use]
pub fn default_options() -> FormatOptions {
    FormatOptions {
        indent_style: IndentStyle::Spaces,
        indent_width: 4,
        line_width: 120,
        line_ending: LineEnding::Lf,
        final_newline: true,
    }
}

/// A parsed, lossless XML document.
///
/// Parsing validates well-formedness and the supported subset but never
/// normalizes the source. The type is immutable and owns its source image.
#[derive(Clone, Debug)]
pub struct XmlDocument {
    source: Arc<str>,
    parsed: syntax::ParsedDocument,
}

impl XmlDocument {
    /// Parses `source` into the lossless token model.
    ///
    /// # Errors
    ///
    /// Returns [`XmlParseError`] for malformed markup, unmatched tags, an
    /// undeclared entity, an external/declared entity, a non-UTF-8 XML
    /// declaration, mixed line endings or invalid XML characters. A failed
    /// parse never yields a partial document.
    pub fn parse(source: &str) -> Result<Self, XmlParseError> {
        let parsed = syntax::parse(source)?;
        Ok(Self {
            source: Arc::from(source),
            parsed,
        })
    }

    /// The exact source image this document was parsed from.
    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Whether the source starts with a UTF-8 BOM.
    #[must_use]
    pub fn has_bom(&self) -> bool {
        self.parsed.bom
    }

    /// The single line-ending convention observed in the source, if it has one.
    ///
    /// Mixed CRLF and LF and a lone carriage return are rejected at parse time,
    /// so this is never ambiguous.
    #[must_use]
    pub fn line_ending(&self) -> Option<LineEnding> {
        self.parsed.line_ending
    }

    /// Whether the source is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.parsed.empty
    }

    /// The lossless token sequence, in source order.
    #[must_use]
    pub fn tokens(&self) -> &[XmlToken] {
        &self.parsed.tokens
    }

    /// Number of elements in the document.
    #[must_use]
    pub fn element_count(&self) -> usize {
        self.parsed.elements.len()
    }

    /// Maximum element nesting depth (`0` for an empty document).
    #[must_use]
    pub fn max_depth(&self) -> usize {
        self.parsed.max_depth
    }

    /// The significant-token fingerprint used to accept a candidate.
    #[must_use]
    pub fn fingerprint(&self) -> XmlFingerprint {
        fingerprint::fingerprint(&self.parsed, &self.source)
    }

    /// Renders this document with `options` and `budget`.
    ///
    /// The input's line ending overrides
    /// [`FormatOptions::line_ending`](crate::FormatOptions::line_ending) when
    /// the source contains one, and the source's final-newline presence
    /// overrides
    /// [`FormatOptions::final_newline`](crate::FormatOptions::final_newline):
    /// adding or removing that byte would change the document image. The
    /// indentation style, indentation width and line width are the caller's.
    ///
    /// # Errors
    ///
    /// Returns a [`FormatError`] when a budget is exceeded or the generated
    /// document violates the renderer's structural contract. No partial text
    /// is produced.
    pub fn render(
        &self,
        options: &FormatOptions,
        budget: FormatBudget,
    ) -> Result<Rendered, FormatError> {
        let mut effective = *options;
        if let Some(line_ending) = self.parsed.line_ending {
            effective.line_ending = line_ending;
        }
        // The corpus fixes final-newline presence, not a forced newline:
        // `xml/boundary_no_final_newline` must stay without one. Adding or
        // removing the byte would change the document image, so the source
        // wins over the caller's option.
        effective.final_newline = self.source.ends_with('\n');
        let document = if self.parsed.empty {
            Doc::empty()
        } else {
            render::build(&self.parsed, &self.source, &effective)
        };
        let document = document.with_source(self.source.clone());
        Renderer::new(budget).render(&document, &effective)
    }
}

/// Formats a UTF-8 XML byte image and verifies the candidate before returning
/// it.
///
/// This is the backend entry point: it parses, renders, re-parses the
/// candidate and requires an equal [`XmlFingerprint`]. It performs no IO and
/// consults no environment. Passing the committed DevEco inputs to it yields
/// the `expected` bytes of the XML corpus.
///
/// # Errors
///
/// Returns [`XmlFormatError`] for invalid UTF-8, malformed/unsupported XML, a
/// render budget, a candidate that cannot be re-parsed or a candidate whose
/// structural fingerprint differs. A failed call yields no candidate.
pub fn format(
    source: &[u8],
    options: &FormatOptions,
    budget: FormatBudget,
) -> Result<Rendered, XmlFormatError> {
    let text = std::str::from_utf8(source).map_err(|error| XmlFormatError::InvalidUtf8 {
        offset: error.valid_up_to(),
    })?;
    let document = XmlDocument::parse(text).map_err(XmlFormatError::Parse)?;
    let rendered = document
        .render(options, budget)
        .map_err(XmlFormatError::Render)?;
    if rendered.text.is_empty() {
        return Ok(rendered);
    }
    let candidate = XmlDocument::parse(&rendered.text).map_err(XmlFormatError::CandidateParse)?;
    if document.fingerprint() != candidate.fingerprint() {
        return Err(XmlFormatError::FingerprintMismatch);
    }
    Ok(rendered)
}

/// A structured failure of the XML backend.
///
/// Every variant means no candidate was produced.
#[derive(Debug)]
pub enum XmlFormatError {
    /// The input is not valid UTF-8.
    InvalidUtf8 {
        /// Byte offset of the first invalid byte.
        offset: usize,
    },
    /// The input is not well-formed XML in the supported subset.
    Parse(XmlParseError),
    /// A render budget was exceeded.
    Render(FormatError),
    /// The produced candidate could not be re-parsed.
    CandidateParse(XmlParseError),
    /// The candidate's structural fingerprint differs from the input's.
    ///
    /// This is a backend bug or a safety refusal; the formatter returns no
    /// candidate rather than risk a lossy rewrite.
    FingerprintMismatch,
}

impl fmt::Display for XmlFormatError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUtf8 { offset } => {
                write!(formatter, "XML input is not valid UTF-8 at byte {offset}")
            }
            Self::Parse(error) => write!(formatter, "XML parse: {error}"),
            Self::Render(error) => write!(formatter, "XML render: {error}"),
            Self::CandidateParse(error) => {
                write!(
                    formatter,
                    "formatted XML candidate cannot be re-parsed: {error}"
                )
            }
            Self::FingerprintMismatch => {
                formatter.write_str("formatted XML changed the structural fingerprint")
            }
        }
    }
}

impl std::error::Error for XmlFormatError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Parse(error) | Self::CandidateParse(error) => Some(error),
            Self::Render(error) => Some(error),
            Self::InvalidUtf8 { .. } | Self::FingerprintMismatch => None,
        }
    }
}
