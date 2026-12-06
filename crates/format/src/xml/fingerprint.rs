//! The structural fingerprint of a parsed XML document.
//!
//! A candidate is only accepted when its fingerprint equals the input's. The
//! fingerprint records every spelling the backend promises to preserve:
//!
//! * the UTF-8 BOM;
//! * every token kind and its exact raw bytes — declaration, doctype,
//!   processing instruction, comment, CDATA, start tag (name, attribute order,
//!   quotes and self-closing spelling), end tag and entity reference;
//! * every significant text run, byte-for-byte.
//!
//! Whitespace-only text between tokens of a provably element-only parent is
//! the one thing formatting is allowed to rewrite, so it is the one thing the
//! fingerprint omits. Whitespace inside a mixed or `xml:space="preserve"`
//! element is significant and stays in the fingerprint.

use super::syntax::{ParsedDocument, XmlToken, XmlTokenKind};

/// A deterministic, byte-exact structural fingerprint.
///
/// Two documents with equal fingerprints have the same significant token
/// sequence and spelling. The value is opaque; compare it with `==` or inspect
/// [`XmlFingerprint::as_bytes`] in diagnostics.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct XmlFingerprint(Vec<u8>);

impl XmlFingerprint {
    /// The canonical bytes.
    ///
    /// The encoding is length-prefixed and contains no hash-based container, so
    /// it is stable across processes and platforms.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Number of bytes in the canonical encoding.
    #[must_use]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Whether the document produced no tokens at all.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

pub(crate) fn fingerprint(document: &ParsedDocument, source: &str) -> XmlFingerprint {
    let mut bytes = Vec::new();
    bytes.push(u8::from(document.bom));
    for token in &document.tokens {
        if token.ignorable() {
            continue;
        }
        bytes.push(token.fingerprint_tag());
        bytes.extend_from_slice(&(token.depth() as u64).to_le_bytes());
        let raw = canonical_text(document, token, &source[token.start()..token.end()]);
        bytes.extend_from_slice(&(raw.len() as u64).to_le_bytes());
        bytes.extend_from_slice(raw.as_bytes());
    }
    XmlFingerprint(bytes)
}

/// Canonical text for a text-only element.
///
/// The one layout rewrite the corpus asks for (`xml/boundary_deep`) moves a
/// text-only element's content onto its own indented line when the flat
/// spelling exceeds the line width. That adds layout whitespace around the
/// text, so a text-only element whose raw text already contains a line break is
/// compared after trimming its leading/trailing XML whitespace. Mixed content,
/// entity-bearing content, CDATA and `xml:space="preserve"` are never
/// canonicalized: their bytes stay significant.
fn canonical_text<'a>(document: &ParsedDocument, token: &XmlToken, raw: &'a str) -> &'a str {
    if token.kind() != XmlTokenKind::Text {
        return raw;
    }
    let Some(parent) = token.parent() else {
        return raw;
    };
    let element = &document.elements[parent];
    if !element.text_only || element.preserve || !raw.contains(['\n', '\r']) {
        return raw;
    }
    let trimmed = raw.trim_matches(|character: char| matches!(character, ' ' | '\t' | '\r' | '\n'));
    if trimmed.is_empty() { raw } else { trimmed }
}
