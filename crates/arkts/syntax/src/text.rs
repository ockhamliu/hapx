//! Byte positions and the immutable source-text generation a parse reads.
//!
//! Every position this crate reports is `text-size`'s [`TextSize`], and every
//! range is its [`TextRange`]: a byte offset and a half-open byte range into
//! the UTF-8 text a tree was parsed from. The aliases below are the names this
//! crate's public surface (and the language server's compatibility re-exports)
//! spell them with; there is no second coordinate type.
//!
//! [`FileText`] is the generation behind a parse. A token stores a byte range
//! **together with** the generation it was cut from, so a token cannot be read
//! through another generation's text and the tree reconstructs its input
//! losslessly without copying it. The generation is either
//!
//! * an owned, shared `Arc<str>` (the text a caller hands to
//!   [`FileText::new`]/[`FileText::from_shared`]), or
//! * storage the caller owns and lends through [`TextSource`].
//!
//! The second form is what keeps this crate IO-free while still parsing a
//! caller's bytes in place: the language server's read-only file mapping
//! implements [`TextSource`] over its mmap handle, so mapping-backed text is
//! parsed without materialising a heap copy, and this crate names no
//! filesystem, mmap or protocol type. The line index — the UTF-16 conversion —
//! is the caller's, because a byte-offset syntax layer has no use for it.

use std::any::Any;
use std::panic::RefUnwindSafe;
use std::sync::Arc;

/// Byte offset into a document's UTF-8 text (see [`text_size::TextSize`]).
pub type TextPosition = text_size::TextSize;
/// Half-open byte range `[start, end)` into a document's UTF-8 text
/// (see [`text_size::TextRange`]).
pub type TextRange = text_size::TextRange;

/// Storage a [`FileText`] generation reads its bytes from.
///
/// Implemented inside this crate for an owned `Arc<str>` and by a caller that
/// owns a different immutable backing — the language server's read-only file
/// mapping. The contract is the one `&str` requires: [`as_str`](Self::as_str)
/// returns the whole text and the bytes do not change while the value lives.
/// Implementors are shared across threads ([`Send + Sync`]), are safe to hold
/// across a `catch_unwind` boundary ([`RefUnwindSafe`] — the bytes never change
/// through a shared reference, which is also what the parser's panic-safety
/// tests rely on) and answer [`as_any`](Self::as_any) so the owner can recover
/// its own backing type through the generation (for example to read a
/// mapping's identity).
pub trait TextSource: Any + Send + Sync + RefUnwindSafe {
    /// The whole text of this generation.
    fn as_str(&self) -> &str;

    /// This value as `dyn Any`, so the type that supplied the backing can
    /// recover it from a [`FileText`] it handed out.
    fn as_any(&self) -> &dyn Any;
}

/// Where a generation's bytes live.
///
/// The owned arm is the common one and costs one `Arc<str>` allocation; the
/// external arm is the caller's storage (the language server's file mapping).
/// The outer [`FileText`] is a **thin** pointer over this enum on purpose: a
/// token stores a `FileText` beside its range, and a fat `dyn` pointer there
/// would grow every token by one word (pinned by `green`'s layout test).
enum Storage {
    Owned(Arc<str>),
    External(Arc<dyn TextSource>),
}

/// An immutable source-text generation behind a cheaply copied handle.
///
/// Cloning is one refcount bump and never copies the text. Equality is the
/// **text**, not the allocation: two handles over equal bytes are equal, which
/// keeps the derived equality of a parsed tree meaning what it says. Sharing is
/// a different question and has its own answer —
/// [`shares_text_with`](Self::shares_text_with) compares the allocation, which
/// is the only evidence that no copy was made.
#[derive(Clone)]
pub struct FileText {
    inner: Arc<Storage>,
}

impl FileText {
    /// A generation over `text`.
    pub fn new(text: impl Into<Arc<str>>) -> FileText {
        FileText::from_shared(text.into())
    }

    /// [`new`](Self::new) for a text that is already shared, so the caller can
    /// say that no copy is made.
    pub fn from_shared(text: Arc<str>) -> FileText {
        FileText {
            inner: Arc::new(Storage::Owned(text)),
        }
    }

    /// A generation over storage the caller owns.
    ///
    /// `source` is the bytes; the caller keeps ownership of whatever backs
    /// them (the language server passes its read-only mapping) and can recover
    /// its own type through [`TextSource::as_any`] on the value it shared.
    pub fn from_source(source: Arc<dyn TextSource>) -> FileText {
        FileText {
            inner: Arc::new(Storage::External(source)),
        }
    }

    /// The source bytes.
    pub fn text(&self) -> &str {
        match self.inner.as_ref() {
            Storage::Owned(text) => text,
            Storage::External(source) => source.as_str(),
        }
    }

    /// The shared allocation behind [`text`](Self::text), when the generation
    /// owns one.
    ///
    /// An owned generation answers its own `Arc<str>`; a generation over
    /// external storage answers `None`, because the bytes may not be an
    /// `Arc<str>` at all. A caller that still needs that currency materialises
    /// it itself and owns the copy — this crate never silently copies text.
    pub fn owned_shared(&self) -> Option<Arc<str>> {
        match self.inner.as_ref() {
            Storage::Owned(text) => Some(Arc::clone(text)),
            Storage::External(_) => None,
        }
    }

    /// The number of source bytes.
    pub fn len(&self) -> usize {
        self.text().len()
    }

    /// The number of source bytes as `u64`.
    pub fn byte_len(&self) -> u64 {
        self.text().len() as u64
    }

    /// Whether the generation is the empty text.
    pub fn is_empty(&self) -> bool {
        self.text().is_empty()
    }

    /// The empty generation.
    pub fn empty() -> FileText {
        FileText::from_shared(Arc::from(""))
    }

    /// Whether both handles read the **same** text allocation.
    ///
    /// Equal text is not evidence that a copy was avoided; pointer identity is.
    /// Two handles over one storage (including a caller's mapping) share it,
    /// and an owned and an external handle over the same bytes do **not**.
    pub fn shares_text_with(&self, other: &FileText) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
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

impl From<std::borrow::Cow<'_, str>> for FileText {
    fn from(text: std::borrow::Cow<'_, str>) -> FileText {
        match text {
            std::borrow::Cow::Borrowed(text) => FileText::new(Arc::from(text)),
            std::borrow::Cow::Owned(text) => FileText::new(Arc::from(text)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_range_is_text_size() {
        let range: TextRange = TextRange::new(1u32.into(), 4u32.into());
        assert_eq!(u32::from(range.start()), 1);
        assert_eq!(u32::from(range.end()), 4);
        assert_eq!(u32::from(range.len()), 3);
    }

    #[test]
    fn equality_is_the_text_and_sharing_is_the_allocation() {
        let left = FileText::from("let value = 1;");
        let clone = left.clone();
        let right = FileText::from("let value = 1;");
        assert_eq!(left, clone);
        assert_eq!(left, right, "equal bytes are equal generations");
        assert!(left.shares_text_with(&clone), "a clone copies no bytes");
        assert!(
            !left.shares_text_with(&right),
            "two allocations over equal bytes do not share storage"
        );
    }

    #[test]
    fn an_external_source_is_read_in_place_and_never_copied() {
        struct Lend(Arc<str>);
        impl TextSource for Lend {
            fn as_str(&self) -> &str {
                &self.0
            }
            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        let bytes: Arc<str> = Arc::from("struct A {}");
        let source = Arc::new(Lend(Arc::clone(&bytes)));
        let first = FileText::from_source(source);
        let clone = first.clone();
        assert_eq!(first.text(), "struct A {}");
        assert!(
            first.shares_text_with(&clone),
            "a clone of one source-backed handle is the same generation"
        );
        let second = FileText::from_source(Arc::new(Lend(Arc::clone(&bytes))));
        assert!(
            !first.shares_text_with(&second),
            "a separately built handle is a separate generation, as for owned text"
        );
        assert_eq!(
            first.owned_shared(),
            None,
            "an external generation owns no Arc<str> of its own"
        );
        assert_eq!(first.byte_len(), 11);
        assert_eq!(bytes.as_ref(), first.text());
    }

    #[test]
    fn owned_text_answers_its_own_allocation() {
        let bytes: Arc<str> = Arc::from("let a = 1;");
        let text = FileText::from_shared(Arc::clone(&bytes));
        assert!(Arc::ptr_eq(&text.owned_shared().expect("owned"), &bytes));
        assert!(text.len() == 10 && !text.is_empty());
        assert!(FileText::empty().is_empty());
        assert_eq!(FileText::default(), FileText::empty());
    }
}
