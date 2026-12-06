//! Versioned document state used by the analysis host and the server.

use crate::base_db::within_input_limit;
use crate::text::{FileText, LanguageKind, LineIndex};
use std::path::Path;
use std::sync::Arc;

use super::edit::{EditError, EditOutcome, apply_change_to};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentError {
    pub message: String,
}

impl std::fmt::Display for DocumentError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DocumentError {}

/// A single open text document. Immutable once built for analysis; edits go
/// through [`Document::apply_changes`], which replaces the text generation and
/// its line index.
///
/// The document does **not** own a `String`: it holds a [`FileText`], the same
/// immutable handle the frozen inputs, a cached parse and a loaded module share
/// (see [`crate::text::file_text`]). Two documents over one text — the overlay
/// and the closed file at the same path, or a module a load built and a parse
/// the cache kept — read one allocation and one line index.
///
/// Building a document from an already-shared text is free:
/// [`from_file_text`](Self::from_file_text) clones a handle, and
/// [`file_text`](Self::file_text) hands it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    uri: String,
    version: i32,
    text: FileText,
    language: LanguageKind,
    /// The language the document declared for its path, when the caller stated
    /// one, as opposed to [`language`](Self::language), which is the language
    /// the document is parsed with and always resolves. See
    /// [`declared_language`](Self::declared_language).
    declared: Option<LanguageKind>,
}

impl Document {
    /// Build a document whose language is derived from the URI extension
    /// (defaults to ArkTS when the extension is unknown).
    pub fn new(uri: impl Into<String>, version: i32, text: impl Into<FileText>) -> Document {
        let uri = uri.into();
        let language = crate::text::uri_to_path(&uri)
            .and_then(|p| LanguageKind::from_path(&p))
            .unwrap_or(LanguageKind::ArkTs);
        Self::build(uri, version, text.into(), language, None)
    }

    /// Build an open document using the standard LSP language identifier.
    /// A recognized identifier overrides the extension; unknown identifiers
    /// fall back to the URI and finally to ArkTS for compatibility.
    ///
    /// A **recognized** identifier is recorded as the document's
    /// [`declared_language`](Self::declared_language): that is the client's
    /// declaration about the path, and the state owner makes it sticky when the
    /// document is opened. An unrecognized one declares nothing, so the
    /// extension derivation stays the whole answer.
    pub fn from_lsp(
        uri: impl Into<String>,
        language_id: &str,
        version: i32,
        text: impl Into<FileText>,
    ) -> Document {
        let uri = uri.into();
        let path_language =
            crate::text::uri_to_path(&uri).and_then(|path| LanguageKind::from_path(&path));
        let declaration = path_language.is_some_and(|language| language.is_declaration());
        let declared = LanguageKind::from_language_id(language_id, declaration);
        let language = declared.or(path_language).unwrap_or(LanguageKind::ArkTs);
        Self::build(uri, version, text.into(), language, declared)
    }

    /// Transfer an existing overlay to the protocol adapter's equivalent URI
    /// without changing its text, language declaration or client version.
    pub(crate) fn with_uri(mut self, uri: String) -> Self {
        self.uri = uri;
        self
    }

    /// Build a document from a known path and URI.
    pub fn from_path(
        uri: impl Into<String>,
        path: &Path,
        version: i32,
        text: impl Into<FileText>,
    ) -> Document {
        let language = LanguageKind::from_path(path).unwrap_or(LanguageKind::ArkTs);
        Self::build(uri.into(), version, text.into(), language, None)
    }

    /// Build a document with an explicitly chosen language: the caller states
    /// the language, so it is also what the document
    /// [declares](Self::declared_language).
    pub fn with_language(
        uri: String,
        version: i32,
        text: impl Into<FileText>,
        language: LanguageKind,
    ) -> Document {
        Self::build(uri, version, text.into(), language, Some(language))
    }

    /// Build a document over an existing text generation, sharing its bytes
    /// **and** its line index with every other holder.
    ///
    /// This is the constructor the load path uses: the module it builds reads
    /// the very parse the cache retains and the very bytes the input
    /// published, so a whole-project load makes no copy of any file's text.
    pub fn from_file_text(uri: impl Into<String>, version: i32, text: FileText) -> Document {
        let uri = uri.into();
        let language = crate::text::uri_to_path(&uri)
            .and_then(|p| LanguageKind::from_path(&p))
            .unwrap_or(LanguageKind::ArkTs);
        Self::build(uri, version, text, language, None)
    }

    fn build(
        uri: String,
        version: i32,
        text: FileText,
        language: LanguageKind,
        declared: Option<LanguageKind>,
    ) -> Document {
        Document {
            uri,
            version,
            text,
            language,
            declared,
        }
    }

    pub fn uri(&self) -> &str {
        &self.uri
    }

    pub fn version(&self) -> i32 {
        self.version
    }

    pub fn text(&self) -> &str {
        self.text.text()
    }

    /// The shared text generation this document reads.
    ///
    /// Cloning the handle copies nothing: the bytes and the line index are the
    /// same objects every other holder sees, so a caller that hands this to a
    /// parse or a module keeps one generation alive rather than starting a
    /// second copy of the file. See [`crate::text::file_text`].
    pub fn file_text(&self) -> &FileText {
        &self.text
    }

    pub fn len(&self) -> usize {
        self.text.len()
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn language(&self) -> LanguageKind {
        self.language
    }

    /// The language this document **declares for its path**, when it declares
    /// one: a `didOpen` the client spelled with a recognized `languageId`, or a
    /// document an explicit [`with_language`](Self::with_language) statement
    /// built. `None` for a document derived from a URI or a path
    /// ([`new`](Self::new), [`from_path`](Self::from_path)) and for one whose
    /// `languageId` this platform does not recognize — such a document is not
    /// an observation about the language, so the path's extension derivation
    /// stays the whole answer.
    ///
    /// The state owner records it as the path's sticky declaration when the
    /// document is opened
    /// ([`AnalysisHost::open`](crate::analysis::host::AnalysisHost::open)),
    /// which is what makes the closed file at the same path parse the way the
    /// open one did (`R1-LOADER-LANGUAGE-MODE`).
    pub fn declared_language(&self) -> Option<LanguageKind> {
        self.declared
    }

    pub fn line_index(&self) -> &LineIndex {
        self.text.line_index()
    }

    /// Replace the text generation **without** touching the version.
    ///
    /// The single-change entry point ([`crate::text::apply_change`]) uses it
    /// after its edit succeeded: a text generation is immutable, so applying a
    /// change means publishing a new one, never mutating the old — a reader
    /// that holds the previous handle keeps reading the bytes it was given.
    /// Version bumping stays with [`apply_changes`](Self::apply_changes), the
    /// batch entry point.
    pub(crate) fn replace_text(&mut self, text: FileText) {
        self.text = text;
    }

    /// Apply LSP content changes, bumping the version to `new_version`.
    /// `new_version` must be strictly greater than the current version.
    /// Changes apply sequentially (full-replace when `range` is `None`).
    ///
    /// A batch is **all-or-nothing**: `contentChanges` is one statement by the
    /// client about one document, and half of it is a document neither side has.
    /// The changes therefore apply to a copy, which replaces the document only
    /// once every change applied; a rejected batch leaves the text, the line
    /// index and the version untouched.
    ///
    /// The batch is refused whole ([`EditError::TooLarge`]) when any text it
    /// touches is past
    /// [`MAX_INPUT_FILE_BYTES`](crate::base_db::MAX_INPUT_FILE_BYTES), the
    /// per-file limit every input is read under and the bound this crate's
    /// `u32` offsets are exact under. Every text a change touches is measured —
    /// the inserted text, the text it is mapped into, and the text it leaves —
    /// so the text a batch **passes through** is bounded too, not only its
    /// result: a batch of individually small changes can cross the limit and
    /// come back under it. The result is measured once more because it is the
    /// batch's answer whatever the changes did.
    ///
    /// A range position the text does not contain is refused too
    /// ([`EditError::InvalidUtf16Position`]): the batch is one statement about
    /// one document, so a position naming no byte means the client's text is not
    /// this one. The exception LSP 3.17 defines — a `character` past the end of
    /// a line the text has — is applied at the line's end and the clamp is
    /// returned in the [`EditOutcome`] for the caller to report.
    ///
    /// The cost is one copy of the text per batch.
    pub fn apply_changes(
        &mut self,
        new_version: i32,
        changes: &[lsp_types::TextDocumentContentChangeEvent],
    ) -> Result<EditOutcome, EditError> {
        if new_version <= self.version {
            return Err(EditError::VersionTooOld {
                current: self.version,
                new: new_version,
            });
        }
        // The candidate state: `self` is only written once the whole batch
        // applied, which is what makes the failure path non-destructive.
        let mut text = self.text.text().to_string();
        let mut line_index = LineIndex::new(&text);
        let mut outcome = EditOutcome::default();
        for change in changes {
            let applied = apply_change_to(&mut text, &mut line_index, change)?;
            outcome.clamped.extend(applied.clamped);
            // Each change's resolved byte range travels with its clamp: both are
            // facts about that change the resulting text alone cannot give back.
            // The ranges are relative to the text each change saw, which is why a
            // consumer that wants *one* edit requires a single-change batch.
            outcome.edits.extend(applied.edits);
        }
        if !within_input_limit(text.len() as u64) {
            return Err(EditError::TooLarge {
                bytes: text.len() as u64,
            });
        }
        self.text = FileText::with_line_index(Arc::from(text.as_str()), line_index);
        // Version is bumped once, not per change; `apply_change` must not bump.
        self.version = new_version;
        Ok(outcome)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lsp_language_id_overrides_extension_and_unknown_ids_fall_back() {
        let typescript = Document::from_lsp("file:///a.ets", "typescript", 1, "");
        assert_eq!(typescript.language(), LanguageKind::TypeScript);

        let declaration = Document::from_lsp("file:///a.d.ts", "typescript", 1, "");
        assert_eq!(declaration.language(), LanguageKind::DeclarationTypeScript);

        let javascript = Document::from_lsp("file:///a.js", "plaintext", 1, "");
        assert_eq!(javascript.language(), LanguageKind::JavaScript);
    }

    #[test]
    fn javascript_extension_is_used_without_an_lsp_language_id() {
        let document = Document::new("file:///workspace/app/index.js", 1, "const value = 1;");

        assert_eq!(document.language(), LanguageKind::JavaScript);
    }

    #[test]
    fn did_open_language_id_takes_precedence_over_the_uri_extension() {
        let javascript = Document::from_lsp("file:///workspace/app/index.ets", "javascript", 1, "");
        assert_eq!(javascript.language(), LanguageKind::JavaScript);

        let arkts = Document::from_lsp("file:///workspace/app/index.js", "arkts", 1, "");
        assert_eq!(arkts.language(), LanguageKind::ArkTs);

        let typescript = Document::from_lsp("file:///workspace/app/index.js", "typescript", 1, "");
        assert_eq!(typescript.language(), LanguageKind::TypeScript);
    }

    /// The declaration is what the client *said*, which is not always the
    /// language the document is parsed with: an unrecognized `languageId`
    /// declares nothing (the extension stays the answer), and a document built
    /// from a URI or a path declares nothing either. `with_language` states one.
    #[test]
    fn the_declared_language_is_what_the_caller_stated() {
        let declared = Document::from_lsp("file:///a.ets", "javascript", 1, "");
        assert_eq!(declared.declared_language(), Some(LanguageKind::JavaScript));
        assert_eq!(declared.language(), LanguageKind::JavaScript);

        let unrecognized = Document::from_lsp("file:///a.ts", "plaintext", 1, "");
        assert_eq!(
            unrecognized.declared_language(),
            None,
            "an unrecognized languageId is not a declaration"
        );
        assert_eq!(unrecognized.language(), LanguageKind::TypeScript);

        let declaration_file = Document::from_lsp("file:///a.d.ts", "typescript", 1, "");
        assert_eq!(
            declaration_file.declared_language(),
            Some(LanguageKind::DeclarationTypeScript)
        );

        assert_eq!(
            Document::new("file:///a.ets", 1, "").declared_language(),
            None
        );
        assert_eq!(
            Document::from_path("file:///a.ets", Path::new("/a.ets"), 1, "").declared_language(),
            None
        );
        assert_eq!(
            Document::with_language(
                "file:///a.ets".to_string(),
                1,
                String::new(),
                LanguageKind::JavaScript
            )
            .declared_language(),
            Some(LanguageKind::JavaScript)
        );
    }
}
