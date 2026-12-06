//! Shared immutable source text and the line index built over it.
//!
//! One file's source bytes are an **immutable generation**: an edit replaces
//! the generation instead of mutating one, so every holder of a [`FileText`]
//! keeps reading the exact bytes it was handed. [`Document`](super::Document)
//! (an editor overlay), the frozen inputs a load publishes
//! ([`FileInput`](crate::base_db::FileInput)), a cached parse
//! ([`ParsedFile`](crate::analysis::query::ParsedFile)) and a loaded module
//! ([`LoadedModule`](crate::analysis::module_graph::LoadedModule)) all clone
//! **one** [`FileText`] (architecture §9.1).
//!
//! # What is shared
//!
//! * the bytes: one [`arkts_syntax::text::FileText`] generation — an
//!   `Arc<str>` when owned, or the read-only file mapping supplied through
//!   [`arkts_syntax::text::TextSource`] — cloned by refcount. The parser stores
//!   that same generation in every token, so a parse reads the caller's text in
//!   place instead of copying it;
//! * the [`LineIndex`]: built lazily on the first position conversion and then
//!   shared by every clone of the handle, because a pure function of an
//!   immutable text only has to run once per generation.
//!
//! The lazy half matters: a load builds a `Document` for every module it
//! reaches, and most are never asked for a UTF-16 position. A handle never asked
//! for one never builds an index, and the first ask publishes it to every other
//! holder.
//!
//! # What this is not
//!
//! Architecture §9.1's `Overlay(Arc<Rope>)` generation is **not** implemented
//! here: a rope-backed text changes the edit model, and the roadmap puts it
//! behind a profile that proves it necessary. This type is the `Owned`
//! generation plus the `Mapped(Arc<MappedFile>)` generation
//! [`FileText::from_mapped`] publishes under the same handle. Both
//! obey the one rule §9.1 depends on: a text read from elsewhere is never
//! mutated in place; a generation is replaced, never truncated. See
//! [`crate::text::backing`] for when a `Mapped` generation may be taken.
//!
//! # The one compatibility cost, stated
//!
//! [`FileText::shared`] hands out the `Arc<str>` older callers speak. An owned
//! generation answers it by refcount; a **mapped** generation has no such
//! allocation and materialises one, once, on the first ask. Everything on the
//! parse path reads [`text`](FileText::text), which a mapped generation answers
//! straight from its pages, so only a legacy caller pays the copy.
//!
//! [`LoadedModule`]: crate::analysis::module_graph::LoadedModule

use std::any::Any;
use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_generation() -> u64 {
    NEXT_GENERATION
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .expect("text generation identity exhausted")
}

use arkts_syntax::text::{FileText as SyntaxFileText, TextSource};

use super::backing::MappedFile;
use super::line_index::LineIndex;

/// The file mapping as the syntax layer's text storage.
///
/// `arkts-syntax` is IO-free, so it never names `MappedFile`: a
/// mapped generation reaches it as an opaque [`TextSource`], read in place, and
/// this crate recovers its concrete type through
/// [`TextSource::as_any`](arkts_syntax::text::TextSource::as_any).
struct MappedSource(Arc<MappedFile>);

impl TextSource for MappedSource {
    fn as_str(&self) -> &str {
        self.0.as_str()
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Which kind of generation a [`FileText`] is, for a report or an assertion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextBacking {
    /// The bytes are an owned `Arc<str>` in this process's heap.
    Owned,
    /// The bytes are a read-only file mapping shared with the page cache.
    Mapped,
}

/// An immutable file's source text with its line index, behind a cheaply
/// copied handle.
///
/// Cloning is at most two refcount bumps and never copies the text. Equality is
/// the **text**, not the allocation, so [`Document`](super::Document)'s derived
/// `PartialEq` keeps meaning what it did when the document owned a `String`; an
/// owned and a mapped generation over the same bytes are equal.
#[derive(Clone)]
pub struct FileText {
    inner: Arc<FileTextInner>,
}

#[derive(Debug)]
struct FileTextInner {
    identity: u64,
    /// The syntax layer's immutable generation. The parser binds every token's
    /// range to this value, so it is the one text generation a file's input,
    /// parse and loaded module share.
    generation: SyntaxFileText,
    /// Built on first use and shared by every clone; see the module docs.
    line_index: OnceLock<Arc<LineIndex>>,
    digest: OnceLock<[u8; 32]>,
    /// The owned materialisation of a mapped generation, built on the first
    /// [`shared`](FileText::shared) ask (see the module docs).
    owned: OnceLock<Arc<str>>,
    /// The mapping behind a mapped generation, when this is one. It is the
    /// same handle the generation reads through.
    mapped: Option<Arc<MappedFile>>,
}

#[derive(Debug, Clone)]
pub(crate) struct WeakFileText(std::sync::Weak<FileTextInner>);

impl WeakFileText {
    pub(crate) fn upgrade(&self) -> Option<FileText> {
        self.0.upgrade().map(|inner| FileText { inner })
    }
}

impl FileText {
    pub(crate) fn generation_identity(&self) -> u64 {
        self.inner.identity
    }
    pub(crate) fn content_digest(&self) -> [u8; 32] {
        use sha2::{Digest, Sha256};
        *self
            .inner
            .digest
            .get_or_init(|| Sha256::digest(self.text().as_bytes()).into())
    }
    pub(crate) fn downgrade(&self) -> WeakFileText {
        WeakFileText(Arc::downgrade(&self.inner))
    }
    pub(crate) fn owner_count(&self) -> usize {
        Arc::strong_count(&self.inner)
    }

    /// A generation over `text`.
    pub fn new(text: impl Into<Arc<str>>) -> FileText {
        FileText::from_shared(text.into())
    }

    /// [`new`](Self::new) for a text that is already shared, so the caller can
    /// say that no copy is made.
    pub fn from_shared(text: Arc<str>) -> FileText {
        FileText {
            inner: Arc::new(FileTextInner {
                identity: next_generation(),
                generation: SyntaxFileText::from_shared(text),
                line_index: OnceLock::new(),
                digest: OnceLock::new(),
                owned: OnceLock::new(),
                mapped: None,
            }),
        }
    }

    /// A generation over a read-only **file mapping**.
    ///
    /// The mapping is the generation: it was validated as UTF-8 and its length
    /// captured when taken ([`MappedFile::open`]), so this handle reads exactly
    /// those bytes for as long as it lives. Taking it is the caller's decision,
    /// made by [`crate::text::backing::BackingPolicy`].
    pub fn from_mapped(mapped: Arc<MappedFile>) -> FileText {
        let generation = SyntaxFileText::from_source(Arc::new(MappedSource(Arc::clone(&mapped))));
        FileText {
            inner: Arc::new(FileTextInner {
                identity: next_generation(),
                generation,
                line_index: OnceLock::new(),
                digest: OnceLock::new(),
                owned: OnceLock::new(),
                mapped: Some(mapped),
            }),
        }
    }

    /// A generation over `text` whose index was already built while the text was
    /// produced, so
    /// [`Document::apply_changes`](super::Document::apply_changes) does not pay a
    /// second full scan.
    pub fn with_line_index(text: Arc<str>, line_index: LineIndex) -> FileText {
        let inner = FileTextInner {
            identity: next_generation(),
            generation: SyntaxFileText::from_shared(text),
            line_index: OnceLock::new(),
            digest: OnceLock::new(),
            owned: OnceLock::new(),
            mapped: None,
        };
        let _ = inner.line_index.set(Arc::new(line_index));
        FileText {
            inner: Arc::new(inner),
        }
    }

    /// The empty generation.
    pub fn empty() -> FileText {
        FileText::new(Arc::from(""))
    }

    /// The source bytes.
    pub fn text(&self) -> &str {
        self.inner.generation.text()
    }

    /// The syntax layer's generation for these bytes: handing the parser this
    /// value (rather than a new `str`) is what makes the tree read the input's
    /// own allocation or mapping. Crate-internal because no LSP answer exposes a
    /// syntax type.
    pub(crate) fn syntax_generation(&self) -> &SyntaxFileText {
        &self.inner.generation
    }

    /// Whether this generation reads the very allocation `generation` names;
    /// the parse cache's accounting asks this of every token. The
    /// comparison is pointer identity inside the syntax handle, and a mapped
    /// generation is never materialised to answer it.
    pub(crate) fn shares_text_with_generation(&self, generation: &SyntaxFileText) -> bool {
        self.inner.generation.shares_text_with(generation)
    }

    /// The shared allocation behind [`text`](Self::text), cloned by refcount —
    /// the zero-copy hand-off for callers that still speak `Arc<str>`
    /// ([`AnalysisSnapshot::text`](crate::analysis::AnalysisSnapshot::text)).
    /// A **mapped**
    /// generation has none and materialises one here, once, and keeps it (see
    /// the module docs).
    pub fn shared(&self) -> Arc<str> {
        match &self.inner.mapped {
            None => self
                .inner
                .generation
                .owned_shared()
                .expect("an owned generation is an Arc<str>"),
            Some(mapped) => Arc::clone(self.inner.owned.get_or_init(|| Arc::from(mapped.as_str()))),
        }
    }

    /// Where this generation's bytes live.
    pub fn backing(&self) -> TextBacking {
        match self.inner.mapped {
            None => TextBacking::Owned,
            Some(_) => TextBacking::Mapped,
        }
    }

    /// The mapping behind this generation, when it is a mapped one.
    pub fn mapped(&self) -> Option<&Arc<MappedFile>> {
        self.inner.mapped.as_ref()
    }

    /// Whether this generation reads from a file mapping.
    pub fn is_mapped(&self) -> bool {
        self.mapped().is_some()
    }

    /// The number of source bytes.
    pub fn len(&self) -> usize {
        self.text().len()
    }

    /// The number of source bytes as `u64`, without materialising anything.
    pub fn byte_len(&self) -> u64 {
        match &self.inner.mapped {
            None => self.inner.generation.byte_len(),
            Some(mapped) => mapped.len(),
        }
    }

    /// How many heap bytes this generation already owns: its bytes when it is
    /// owned, or the materialised copy [`shared`](Self::shared) made so far
    /// (zero while nobody has asked for one).
    pub fn owned_bytes(&self) -> u64 {
        match &self.inner.mapped {
            None => self.inner.generation.byte_len(),
            Some(_) => self.inner.owned.get().map_or(0, |owned| owned.len() as u64),
        }
    }

    /// How many file-backed bytes this generation holds: the mapping's length,
    /// or zero for an owned generation.
    pub fn mapped_bytes(&self) -> u64 {
        match &self.inner.mapped {
            None => 0,
            Some(mapped) => mapped.len(),
        }
    }

    /// Whether the generation is the empty text.
    pub fn is_empty(&self) -> bool {
        self.byte_len() == 0
    }

    /// The line index over this generation, built once and shared.
    pub fn line_index(&self) -> &LineIndex {
        self.inner
            .line_index
            .get_or_init(|| Arc::new(LineIndex::new(self.text())))
            .as_ref()
    }

    /// Whether both handles read the *same* text allocation — the sharing proof
    /// the memory pins use, since equal text is not evidence that a copy was
    /// avoided. Two handles over one mapping share it; an owned and a mapped
    /// handle over the same bytes do not.
    pub fn shares_text_with(&self, other: &FileText) -> bool {
        self.inner
            .generation
            .shares_text_with(&other.inner.generation)
    }

    /// Whether both handles read the same line index, which is only true after
    /// one of them has built it.
    pub fn shares_line_index_with(&self, other: &FileText) -> bool {
        match (self.inner.line_index.get(), other.inner.line_index.get()) {
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }
}

impl Default for FileText {
    fn default() -> FileText {
        FileText::empty()
    }
}

impl std::fmt::Debug for FileText {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("FileText")
            .field("bytes", &self.len())
            .field("line_index_built", &self.inner.line_index.get().is_some())
            .finish()
    }
}

impl PartialEq for FileText {
    fn eq(&self, other: &FileText) -> bool {
        self.text() == other.text()
    }
}

impl Eq for FileText {}

impl std::ops::Deref for FileText {
    type Target = str;

    fn deref(&self) -> &str {
        self.text()
    }
}

impl AsRef<str> for FileText {
    fn as_ref(&self) -> &str {
        self.text()
    }
}

impl From<Arc<str>> for FileText {
    fn from(text: Arc<str>) -> FileText {
        FileText::from_shared(text)
    }
}

impl From<&str> for FileText {
    fn from(text: &str) -> FileText {
        FileText::new(Arc::from(text))
    }
}

impl From<String> for FileText {
    fn from(text: String) -> FileText {
        FileText::new(Arc::from(text))
    }
}

impl From<&String> for FileText {
    fn from(text: &String) -> FileText {
        FileText::new(Arc::from(text.as_str()))
    }
}

impl From<Cow<'_, str>> for FileText {
    fn from(text: Cow<'_, str>) -> FileText {
        FileText::new(Arc::from(text.as_ref()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use text_size::TextSize;

    #[test]
    fn clones_share_the_text_allocation_and_the_index() {
        let text = FileText::from("line one\nline two\n");
        let clone = text.clone();

        assert!(text.shares_text_with(&clone), "a clone copies no bytes");

        // Lazy: nobody has asked for a position yet.
        assert!(!text.shares_line_index_with(&clone));

        let position = text.line_index().position(text.text(), TextSize::new(9));
        assert_eq!(position.line, 1, "the index answers over the text");
        assert!(
            text.shares_line_index_with(&clone),
            "the first build is published to every holder"
        );
        assert_eq!(clone.line_index(), text.line_index());
    }

    #[test]
    fn independent_generations_are_equal_by_text_and_share_nothing() {
        let left = FileText::from("struct A {}");
        let right = FileText::from("struct A {}");
        let other = FileText::from("struct B {}");

        assert_eq!(left, right, "equality is the text, not the allocation");
        assert_ne!(left, other);
        assert!(!left.shares_text_with(&right));
        assert!(left.text().starts_with("struct"));
        assert_eq!(&*left, "struct A {}");
    }

    #[test]
    fn a_prebuilt_index_is_kept() {
        let text = Arc::<str>::from("a\nb\nc");
        let index = LineIndex::new(&text);
        let file = FileText::with_line_index(Arc::clone(&text), index);

        assert!(Arc::ptr_eq(&file.shared(), &text), "no bytes were copied");
        assert_eq!(file.line_index().line_count(), 3);
    }

    #[test]
    fn the_empty_generation_is_empty() {
        let empty = FileText::empty();
        assert!(empty.is_empty());
        assert_eq!(empty.len(), 0);
        assert_eq!(empty, FileText::default());
    }

    #[test]
    fn the_parser_reads_the_generation_the_handle_holds() {
        let text = FileText::from("struct A { field: number; }");
        let parsed = arkts_syntax::parse_file(text.syntax_generation());
        assert!(
            text.shares_text_with_generation(text.syntax_generation()),
            "a handle shares the generation it hands the parser"
        );
        assert_eq!(
            parsed.green.text(),
            "struct A { field: number; }",
            "the tree reconstructs the generation's text"
        );
        for token in parsed.green.tokens() {
            assert!(
                text.shares_text_with_generation(token.text_generation()),
                "every token reads the caller's generation, not a copy"
            );
        }
    }
}
