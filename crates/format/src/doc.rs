//! The immutable document algebra.
//!
//! A [`Doc`] is a tree of layout instructions stored in a flat, reference
//! counted arena. The arena representation is deliberate:
//!
//! * construction is cheap to share (`Doc: Clone` only bumps an `Arc`), and
//!   extending a uniquely owned document appends to the arena instead of
//!   copying it, so a formatter can build a large document in linear time;
//! * the tree can be arbitrarily deep without any recursive destructor: the
//!   arena is one `Vec`, so dropping a 100 000-level document cannot overflow
//!   the stack;
//! * the renderer can walk the tree with an explicit work stack and enforce a
//!   nesting-depth budget before doing any layout work.
//!
//! The algebra is language-neutral. It knows how to group content, indent it,
//! break it, keep a region verbatim and choose between two alternatives, but
//! it has no notion of a statement, a token, a path or a style file.

use std::fmt;
use std::sync::Arc;

/// Index of one node in a [`Doc`]'s arena.
///
/// Indices are only meaningful inside the document that owns them: merging two
/// documents copies nodes and rebases their indices.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct NodeId(pub(crate) usize);

impl NodeId {
    /// The node's index in its arena.
    pub(crate) fn index(self) -> usize {
        self.0
    }

    /// Rebases this index by `offset` nodes.
    fn offset(self, offset: usize) -> Self {
        Self(self.0.saturating_add(offset))
    }
}

/// One node of the document algebra.
///
/// The variants are exactly the layout vocabulary a formatter backend needs;
/// they are kept crate-private so the public surface stays a small set of
/// constructors and combinators on [`Doc`].
#[derive(Clone, Debug)]
pub(crate) enum Node {
    /// Literal text on the current line. Never broken, never split.
    Text(Arc<str>),
    /// Raw text emitted byte-for-byte, line breaks included.
    Verbatim(Arc<str>),
    /// An ordered sequence of children.
    Concat(Vec<NodeId>),
    /// A line-breaking group: rendered flat when it fits, broken otherwise.
    Group(NodeId),
    /// Adds one indentation level to every line break inside the child.
    Indent(NodeId),
    /// A space when the enclosing group is flat, a line break when it breaks.
    SoftLine,
    /// Always a line break; forces every enclosing group to break.
    HardLine,
    /// The `broken` alternative when the enclosing group breaks, `flat`
    /// otherwise.
    IfBreak { broken: NodeId, flat: NodeId },
}

impl Node {
    /// Rebases every node reference by `offset`.
    ///
    /// Copying an arena into another one shifts all of its indices; only the
    /// root was rebased by the caller, so every internal reference has to move
    /// with it. Missing this turns a merged document into a graph with
    /// references into the wrong nodes.
    fn rebase(&mut self, offset: usize) {
        match self {
            Self::Concat(children) => {
                for child in children {
                    *child = child.offset(offset);
                }
            }
            Self::Group(child) | Self::Indent(child) => *child = child.offset(offset),
            Self::IfBreak { broken, flat } => {
                *broken = broken.offset(offset);
                *flat = flat.offset(offset);
            }
            Self::Text(_) | Self::Verbatim(_) | Self::SoftLine | Self::HardLine => {}
        }
    }
}

/// An immutable document in the layout algebra.
///
/// # Construction
///
/// Leaves are [`Doc::text`], [`Doc::verbatim`], [`Doc::soft_line`] and
/// [`Doc::hard_line`]. They are combined with [`Doc::concat`], [`Doc::group`],
/// [`Doc::indent`] and [`Doc::if_break`]. The combinators are consuming
/// methods or associated functions because a document is a value, not a
/// cursor:
///
/// ```
/// use hapx_format::Doc;
///
/// let body = Doc::concat([
///     Doc::text("alpha"),
///     Doc::soft_line(),
///     Doc::text("beta"),
/// ])
/// .group()
/// .indent();
///
/// let document = Doc::concat([
///     Doc::text("{"),
///     body,
///     Doc::hard_line(),
///     Doc::text("}"),
/// ]);
/// ```
///
/// # Sharing and ownership
///
/// `Doc` is cheap to clone: cloning bumps the arena's reference count. A
/// document that is uniquely owned is extended in place, so the common
/// `doc = Doc::concat([doc, Doc::text("more")])` loop stays linear. Copying a
/// shared arena is copy-on-write, so a document another value can see is never
/// mutated.
///
/// # Source image
///
/// [`Doc::with_source`] attaches the original text the document was derived
/// from. The renderer uses it only to report
/// [`Rendered::changed`](crate::Rendered::changed) and to measure the input
/// budget; it never parses it and never needs it for layout.
#[derive(Clone)]
pub struct Doc {
    /// Flat arena of every node this document owns.
    pub(crate) arena: Arc<Vec<Node>>,
    /// Index of the document's root node.
    pub(crate) root: NodeId,
    /// Optional original text for `changed` and the input budget.
    source: Option<Arc<str>>,
}

impl Doc {
    /// An empty document.
    ///
    /// It renders as the empty string regardless of
    /// [`FormatOptions::final_newline`](crate::FormatOptions::final_newline):
    /// an empty document has no line to terminate.
    #[must_use]
    pub fn empty() -> Self {
        Self {
            arena: Arc::new(vec![Node::Concat(Vec::new())]),
            root: NodeId(0),
            source: None,
        }
    }

    /// A literal text leaf.
    ///
    /// The text is emitted exactly as given and is never broken: it is the
    /// caller's job to put a [`Doc::soft_line`] between two pieces that may be
    /// separated. A text leaf must not contain `\n` or `\r`; the renderer
    /// rejects such a document with
    /// [`FormatErrorKind::TextContainsLineBreak`](crate::FormatErrorKind::TextContainsLineBreak)
    /// instead of guessing a layout. Multi-line content belongs in
    /// [`Doc::verbatim`].
    #[must_use]
    pub fn text(text: impl Into<Arc<str>>) -> Self {
        Self::leaf(Node::Text(text.into()))
    }

    /// A raw, verbatim region.
    ///
    /// Verbatim text is emitted byte-for-byte: it is not indented, not
    /// re-indented after its own line breaks, and its line breaks are not
    /// translated to [`LineEnding`](crate::LineEnding). A verbatim region that
    /// contains a line break forces every enclosing group to break, because it
    /// cannot be rendered on one line. Its lines are exempt from the line-width
    /// budget and are reported as a
    /// [`DegradationKind::Verbatim`](crate::DegradationKind::Verbatim)
    /// degradation when they overflow it.
    #[must_use]
    pub fn verbatim(text: impl Into<Arc<str>>) -> Self {
        Self::leaf(Node::Verbatim(text.into()))
    }

    /// A soft line: one space when the enclosing group is flat, a line break
    /// (plus the current indentation) when the group is broken.
    #[must_use]
    pub fn soft_line() -> Self {
        Self::leaf(Node::SoftLine)
    }

    /// A hard line: always a line break plus the current indentation.
    ///
    /// A hard line forces every enclosing group to break, so a group that
    /// contains one is never rendered flat.
    #[must_use]
    pub fn hard_line() -> Self {
        Self::leaf(Node::HardLine)
    }

    /// Concatenates documents in iteration order.
    ///
    /// The order of the iterator is the order of the output; the crate never
    /// reorders children and never uses an unordered container.
    ///
    /// When the first part is itself a concatenation, the result takes over
    /// its arena and appends the remaining parts to it, so an incremental
    /// `document = Doc::concat([document, part])` build stays linear instead of
    /// copying the whole accumulated document on every call. A part whose arena
    /// is still shared with another `Doc` is copied on write first, so no
    /// observable document is ever mutated by concatenation.
    #[must_use]
    pub fn concat(parts: impl IntoIterator<Item = Doc>) -> Self {
        let mut parts = parts.into_iter();
        let Some(first) = parts.next() else {
            return Self::empty();
        };
        let mut document = if matches!(first.arena.get(first.root.0), Some(Node::Concat(_))) {
            first
        } else {
            let mut document = Self::empty();
            document.push_child(first);
            document
        };
        for part in parts {
            document.push_child(part);
        }
        // Concatenating never propagates a child's source image; attach it to
        // the finished document with `Doc::with_source`.
        document.source = None;
        document
    }

    /// Selects between two alternatives based on the enclosing group's mode.
    ///
    /// `broken` is rendered when the enclosing group breaks, `flat` when it is
    /// flat. The alternative arguments are deliberately ordered like the
    /// question ("what is broken content, what is flat content?") and are
    /// documented here so a caller cannot invert them by accident.
    ///
    /// An `if_break` node takes its flat width and its forced-break flag from
    /// the `flat` alternative: the `broken` alternative is only reachable when
    /// something else already breaks the group.
    #[must_use]
    pub fn if_break(broken: Doc, flat: Doc) -> Self {
        let mut arena = Vec::with_capacity(broken.arena.len() + flat.arena.len() + 1);
        let broken_root = append(&mut arena, &broken);
        let flat_root = append(&mut arena, &flat);
        let root = NodeId(arena.len());
        arena.push(Node::IfBreak {
            broken: broken_root,
            flat: flat_root,
        });
        Self {
            arena: Arc::new(arena),
            root,
            source: None,
        }
    }

    /// Groups the document for line breaking.
    ///
    /// The renderer first tries to render the whole group on the current line
    /// in *flat* mode. It succeeds when the group's flat projection plus the
    /// rest of the current line fits in [`FormatOptions::line_width`](crate::FormatOptions::line_width);
    /// otherwise the group breaks, and every [`Doc::soft_line`] directly inside
    /// it becomes a line break. Nested groups make their own decision.
    ///
    /// A group containing a hard line or a multi-line verbatim region always
    /// breaks, without a layout probe.
    #[must_use]
    pub fn group(self) -> Self {
        self.wrap(Node::Group)
    }

    /// Adds one indentation level to every line break inside the document.
    ///
    /// Indentation levels nest: two nested [`Doc::indent`] calls add two
    /// levels. The level is materialised only when a line actually breaks, so
    /// a flat group emits no indentation at all and a line that consists only
    /// of a break never carries trailing indentation.
    #[must_use]
    pub fn indent(self) -> Self {
        self.wrap(Node::Indent)
    }

    /// Attaches the original source text to the finished document.
    ///
    /// The renderer uses it to measure the input-byte budget and to report
    /// whether rendering changed the text
    /// ([`Rendered::changed`](crate::Rendered::changed)). A document without a
    /// source image reports `changed = false`; the renderer never guesses what
    /// the input was.
    ///
    /// The source is not validated or parsed, and it does not need to be valid
    /// for the layout tree. Attaching it after the tree is built is the
    /// intended use: combinators do not propagate a child's source image.
    #[must_use]
    pub fn with_source(self, source: impl Into<Arc<str>>) -> Self {
        Self {
            source: Some(source.into()),
            ..self
        }
    }

    /// The number of nodes allocated in this document's arena.
    ///
    /// This is the value the renderer checks against
    /// [`FormatBudget::max_doc_nodes`](crate::FormatBudget::max_doc_nodes).
    #[must_use]
    pub fn node_count(&self) -> usize {
        self.arena.len()
    }

    /// The source image attached by [`Doc::with_source`], if any.
    #[must_use]
    pub fn source(&self) -> Option<&str> {
        self.source.as_deref()
    }

    /// The arena the renderer walks.
    pub(crate) fn arena(&self) -> &[Node] {
        &self.arena
    }

    /// The root node of the arena.
    pub(crate) fn root(&self) -> NodeId {
        self.root
    }

    /// Creates a document from one leaf node.
    fn leaf(node: Node) -> Self {
        Self {
            arena: Arc::new(vec![node]),
            root: NodeId(0),
            source: None,
        }
    }

    /// Appends `child`'s nodes and adds its root to this document's root
    /// concatenation.
    ///
    /// The arena is extended through [`Arc::make_mut`], so a uniquely owned
    /// accumulator grows in place. If the accumulator is shared it is cloned
    /// first; the child's arena is never mutated.
    fn push_child(&mut self, child: Doc) {
        let offset = self.arena.len();
        let child_root = child.root.offset(offset);
        let arena = Arc::make_mut(&mut self.arena);
        arena.extend(child.arena.iter().cloned().map(|mut node| {
            node.rebase(offset);
            node
        }));
        if matches!(arena.get(self.root.0), Some(Node::Concat(_))) {
            if let Some(Node::Concat(children)) = arena.get_mut(self.root.0) {
                children.push(child_root);
            }
        } else {
            // Defensive, not reachable from the public API: `push_child` is
            // only called on an accumulator created by `Doc::empty`. Wrapping
            // instead of panicking keeps the constructor total.
            let root = NodeId(arena.len());
            let previous_root = self.root;
            arena.push(Node::Concat(vec![previous_root, child_root]));
            self.root = root;
        }
    }

    fn wrap(mut self, wrap: impl FnOnce(NodeId) -> Node) -> Self {
        let previous_root = self.root;
        let root = NodeId(self.arena.len());
        Arc::make_mut(&mut self.arena).push(wrap(previous_root));
        self.root = root;
        self
    }
}

impl fmt::Debug for Doc {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Doc")
            .field("nodes", &self.arena.len())
            .field(
                "source_bytes",
                &self.source.as_ref().map(|source| source.len()),
            )
            .finish_non_exhaustive()
    }
}

/// Copies `part`'s arena into `arena` and returns its rebased root.
fn append(arena: &mut Vec<Node>, part: &Doc) -> NodeId {
    let offset = arena.len();
    arena.extend(part.arena.iter().cloned().map(|mut node| {
        node.rebase(offset);
        node
    }));
    part.root.offset(offset)
}

#[cfg(test)]
mod tests {
    use super::{Doc, Node};
    use crate::budget::FormatBudget;
    use crate::{FormatErrorKind, FormatOptions, Renderer};
    use std::sync::Arc;

    #[test]
    fn concatenation_is_ordered_and_keeps_every_leaf() {
        let document = Doc::concat([
            Doc::text("a"),
            Doc::soft_line(),
            Doc::text("b"),
            Doc::hard_line(),
            Doc::text("c"),
        ]);

        assert_eq!(document.node_count(), 6);
        let text = Renderer::default()
            .render(&document, &FormatOptions::default())
            .expect("render")
            .text;
        assert_eq!(text, "a\nb\nc\n");
    }

    #[test]
    fn combining_documents_copies_nodes_but_never_mutates_the_children() {
        let child = Doc::concat([Doc::text("a"), Doc::text("b")]);
        let before = child.node_count();

        let parent = Doc::concat([child.clone(), Doc::text("c")]);

        assert_eq!(child.node_count(), before, "child arena is unchanged");
        assert_eq!(
            parent.node_count(),
            before + 1,
            "only the new leaf is added"
        );
    }

    #[test]
    fn renderer_borrows_the_arena_but_never_retains_it() {
        let document = Doc::concat((0..16).map(|index| Doc::text(format!("t{index}"))));
        assert_eq!(Arc::strong_count(&document.arena), 1);

        let options = FormatOptions::default();
        let rendered = Renderer::default()
            .render(&document, &options)
            .expect("render");
        assert!(!rendered.text.is_empty(), "the render produced text");
        assert_eq!(
            Arc::strong_count(&document.arena),
            1,
            "a successful render must not keep the doc alive"
        );

        let budget = FormatBudget {
            max_doc_nodes: 1,
            ..FormatBudget::default()
        };
        let error = Renderer::new(budget)
            .render(&document, &options)
            .expect_err("node budget must fail");
        assert!(matches!(
            error.kind(),
            FormatErrorKind::DocNodes { limit: 1, .. }
        ));
        assert_eq!(
            Arc::strong_count(&document.arena),
            1,
            "a failed render must not leak the doc arena"
        );

        assert_eq!(Arc::strong_count(&document.arena), 1);
    }

    #[test]
    fn dropping_a_document_releases_the_whole_arena() {
        let document = Doc::concat((0..64).map(|index| Doc::text(format!("t{index}"))));
        let weak = Arc::downgrade(&document.arena);
        assert!(weak.upgrade().is_some());
        drop(document);
        assert!(
            weak.upgrade().is_none(),
            "the arena must be released when the last Doc is dropped"
        );
    }

    #[test]
    fn deeply_nested_documents_drop_without_recursion() {
        // A recursive tree representation would overflow the stack while
        // dropping this value; the flat arena cannot.
        let mut document = Doc::text("x");
        for _ in 0..100_000 {
            document = document.indent();
        }
        let depth = document.node_count();
        assert_eq!(depth, 100_001);
        assert_eq!(Arc::strong_count(&document.arena), 1);
        drop(document);
    }

    #[test]
    fn a_uniquely_owned_accumulator_is_extended_in_place() {
        let mut document = Doc::empty();
        let mut previous = Arc::as_ptr(&document.arena);
        for index in 0..1_000 {
            document = Doc::concat([document, Doc::text(index.to_string())]);
            let current = Arc::as_ptr(&document.arena);
            assert_eq!(
                current, previous,
                "unique extension must not reallocate the arena"
            );
            previous = current;
        }
        // One Concat root plus one leaf per iteration: no per-call wrapper.
        assert_eq!(document.node_count(), 1 + 1_000);
    }

    #[test]
    fn an_empty_arena_is_a_single_concat_node() {
        let document = Doc::empty();
        assert_eq!(document.node_count(), 1);
        assert!(matches!(document.arena(), [Node::Concat(children)] if children.is_empty()));
    }
}
