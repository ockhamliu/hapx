//! Small immutable green-tree representation used by the parser migration.
//!
//! Nodes own no parent pointers or semantic data. A tree is a set of
//! **contiguous arenas**: one flat array of node records, one of token records
//! and one of child references. A node's children are one contiguous slice of
//! that last array, and a child is an 8-byte [`GreenChild`] — an arena id, a
//! slot index and a node/token bit — instead of a 32-byte value that carried
//! the child's whole header.
//!
//! # Layout
//!
//! ```text
//! GreenTree                       Arena 0                    Arena 1
//!   arenas: [Arc<GreenArena>] ──▶ nodes:  [GreenNodeData]     nodes:  [...]
//!                                 tokens: [GreenToken]        tokens: [...]
//!                                 edges:  [GreenChild]        edges:  [...]
//! ```
//!
//! A [`GreenNode`] handle is `Arc<GreenTree>` + `(arena, index)`: 16 bytes, and
//! cloning it is one refcount bump. Traversal is a **view over the arena
//! context**: [`GreenNode::children`] returns a [`Children`] collection whose
//! items are [`GreenElement`] views ([`GreenNode`] or `&GreenToken`), so the
//! stored reference stays 8 bytes and only the transient view is wide.
//!
//! # Arenas and structural reuse
//!
//! An ordinary parse builds exactly one arena. An incremental splice builds a
//! **second** tree that shares the previous tree's arena `Arc`s and adds one
//! small arena of its own (the reparsed item, the new root, and the root's
//! re-pointed child list). Reuse therefore costs one `Arc` clone per shared
//! arena — no subtree is copied, no child array is re-allocated — and
//! [`GreenNode::is_same_node`] still answers "the same node" by comparing the
//! shared arena allocation plus the slot index.
//!
//! Arenas are immutable once a tree is finished, which is what makes the
//! sharing safe: a node record is never rewritten, and a tree can only name
//! slots of an arena it holds an `Arc` to.
//!
//! # Token text and its text generation
//!
//! A token stores **no text of its own**. It stores its [`SyntaxKind`] and a
//! [`TokenRange`]: a byte range together with the immutable [`FileText`]
//! generation that range was cut from. The generation is the same object a
//! document, an input or a cached parse hands on by refcount, so the text is
//! read where it already lives instead of being copied once per token.
//!
//! The range and its generation are one value on purpose. A token cannot be
//! re-associated with another generation after construction, and
//! [`GreenToken::text`] can only slice the generation the range came with, so
//! an old generation's range can never be read through new text. A token
//! created by `parse(&str)` owns the one generation that parse made; a token
//! created by [`parse_file`](crate::parse_file) shares the caller's
//! generation, allocation and line index.
//!
//! # Deep trees
//!
//! The parser's recursion budget bounds how deeply *it* descends, but not how
//! deep a green tree can get: the Pratt expression loop builds left-nested
//! chains iteratively, so `a.b.c…`, `f()()()…`, `x[0][0]…` and `1+1+…` nest
//! one node per token without consuming one unit of budget (measured: a
//! 5000-term chain parses with zero diagnostics). Every operation that walks
//! such a tree therefore runs on an explicit heap stack instead of the call
//! stack — [`GreenNode::text`], [`GreenNode::tokens`],
//! [`GreenNode::contains_node`] and the arena deep copy in
//! [`GreenTreeBuilder`] — because the implicit recursive forms would overflow
//! a 2 MiB worker stack at roughly 4100 chained members and abort the server
//! *after* a successful parse. The event `sink` that builds these trees is
//! iterative for the same reason.
//!
//! Teardown no longer needs that care: dropping a tree drops three flat `Vec`s
//! per arena, so a 5000-node chain tears down in constant stack depth by
//! construction (the old layout dropped one child array per level and needed
//! an iterative `Drop`; there is no per-node allocation left to recurse
//! through).
//!
//! `Debug` and `PartialEq` are hand-written for the same reason: `Debug` prints
//! one node's header and never recurses, and `PartialEq` compares two subtrees
//! on a heap stack so an assertion over a deep tree cannot overflow.

use std::sync::Arc;

use text_size::{TextRange, TextSize};

use super::kind::SyntaxKind;
use crate::text::FileText;

/// A byte range together with the immutable text generation it belongs to.
///
/// This is the whole of a token's payload besides its kind. Keeping the
/// generation inside the range (`self.text`) is what makes cross-generation
/// reads unrepresentable rather than merely discouraged: there is no
/// constructor that accepts a range without the generation it was cut from,
/// and no accessor that takes another generation later.
#[derive(Debug, Clone)]
struct TokenRange {
    text: FileText,
    range: TextRange,
}

impl TokenRange {
    fn new(text: FileText, range: TextRange) -> TokenRange {
        TokenRange { text, range }
    }

    fn text(&self) -> &str {
        let start = usize::from(self.range.start());
        let end = usize::from(self.range.end());
        // The parser only emits ranges the lexer cut from this generation, so
        // the `get` is `Some` for every production token. `unwrap_or_default`
        // keeps the one tolerant path the old `sink` had for a caller-supplied
        // event stream that names a range outside its text.
        self.text.text().get(start..end).unwrap_or_default()
    }
}

/// One token: its kind and the range it covers in its own text generation.
///
/// Token records live in the arena, so `&GreenToken` handed out by
/// [`GreenNode::tokens`] borrows the tree the token belongs to.
#[derive(Debug, Clone)]
pub struct GreenToken {
    kind: SyntaxKind,
    range: TokenRange,
}

impl GreenToken {
    /// A token over `text`, which this constructor copies into a generation of
    /// its own.
    ///
    /// Kept for callers that build a token without a parse (tests and the
    /// event-stream unit tests). Production tokens come from
    /// [`GreenToken::from_range`] and share the parse's generation.
    pub fn new(kind: SyntaxKind, text: impl Into<Arc<str>>) -> GreenToken {
        let text = FileText::from_shared(text.into());
        let range = TextRange::new(TextSize::new(0), text_size(text.len()));
        GreenToken {
            kind,
            range: TokenRange::new(text, range),
        }
    }

    /// A token at `range` in `text`.
    ///
    /// The range is clamped to the empty range when it does not name a slice of
    /// `text`, matching the tolerant sink this replaces: an out-of-bounds event
    /// contributes no text rather than a token that says it covers bytes its
    /// generation does not have.
    pub(crate) fn from_range(kind: SyntaxKind, range: TextRange, text: &FileText) -> GreenToken {
        let start = usize::from(range.start());
        let end = usize::from(range.end());
        let range = if text.text().get(start..end).is_some() {
            range
        } else {
            TextRange::empty(TextSize::new(0))
        };
        GreenToken {
            kind,
            range: TokenRange::new(text.clone(), range),
        }
    }

    pub const fn kind(&self) -> SyntaxKind {
        self.kind
    }

    /// The token's text, borrowed from the generation it was cut from.
    ///
    /// The returned slice lives as long as the token (and therefore as long as
    /// the tree that owns it), which is the `&'tree str` contract every typed
    /// view in this crate relies on.
    pub fn text(&self) -> &str {
        self.range.text()
    }

    /// The immutable generation this token's range is bound to.
    ///
    /// The parse cache's accounting walk reads it to charge every text
    /// generation a tree retains, not only the entry's own full text (issue
    /// a reused subtree's tokens keep the generation they were cut from
    /// alive, and `splice` mints a generation for the item it reparsed. This is
    /// an accessor over the one stored range, not a second field: the token
    /// still carries only `kind + range`.
    pub fn text_generation(&self) -> &FileText {
        &self.range.text
    }

    pub fn text_len(&self) -> TextSize {
        text_size(self.text().len())
    }

    /// Whether this token reads the very generation `text` names.
    ///
    /// The sharing proof: equal text is not evidence that no copy was made;
    /// pointer identity is. Used by the parse tests that pin generation
    /// sharing, and by no production path.
    #[cfg(test)]
    pub(crate) fn shares_text_with(&self, text: &FileText) -> bool {
        self.range.text.shares_text_with(text)
    }
}

impl PartialEq for GreenToken {
    /// Tokens are equal when their kind and **text** are equal, the contract
    /// the old `Arc<str>` field gave. Two generations that spell the same token
    /// the same way are interchangeable to every consumer.
    fn eq(&self, other: &GreenToken) -> bool {
        self.kind == other.kind && self.text() == other.text()
    }
}

impl Eq for GreenToken {}

/// One stored child reference: 8 bytes.
///
/// This is the whole of an edge. It names an arena, a slot in that arena's
/// node or token array, and which of the two the slot is. The child's header
/// lives once in that array instead of once per parent edge (E1b embedded it
/// in the edge: 32 bytes), and a token's payload lives once in the token array
/// instead of inside every reference to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GreenChild {
    /// Slot index in the arena's node or token array.
    index: u32,
    /// Which arena of the tree holds the slot.
    arena: u16,
    /// `true` for a token slot, `false` for a node slot.
    token: bool,
}

impl GreenChild {
    const fn node(arena: u16, index: u32) -> GreenChild {
        GreenChild {
            index,
            arena,
            token: false,
        }
    }

    const fn token(arena: u16, index: u32) -> GreenChild {
        GreenChild {
            index,
            arena,
            token: true,
        }
    }

    /// Whether this reference names a node (rather than a token).
    pub const fn is_node(self) -> bool {
        !self.token
    }

    /// Whether this reference names a token.
    pub const fn is_token(self) -> bool {
        self.token
    }

    /// The slot index within its arena's node or token array.
    pub const fn index(self) -> u32 {
        self.index
    }

    /// The arena this reference names, as an index into the tree's arena list.
    pub const fn arena(self) -> u16 {
        self.arena
    }
}

/// One node's arena record: kind, text length and its slice of child edges.
///
/// The children of a node are `edges[first_edge..first_edge + edge_count]` of
/// **the same arena**, which is what makes a node's children contiguous without
/// a per-node allocation.
#[derive(Debug, Clone, Copy)]
struct GreenNodeData {
    kind: SyntaxKind,
    text_len: TextSize,
    first_edge: u32,
    edge_count: u32,
}

/// One contiguous arena: node records, token records and the child edges
/// between them.
#[derive(Debug, Default)]
struct GreenArena {
    nodes: Vec<GreenNodeData>,
    tokens: Vec<GreenToken>,
    edges: Vec<GreenChild>,
}

/// The shared placeholder a tree holds in a slot it no longer uses.
///
/// A tree's arena ids are positions in one list, and every edge in an arena
/// names an id. Dropping an arena from the middle of the list would renumber
/// every later arena and break the edges stored in the immutable arenas an
/// older tree may still share, so an unreachable slot keeps its id and is
/// **released**: its `Arc` is replaced by this one shared empty arena, which
/// costs one pointer in the list and no per-slot storage.
///
/// `GreenTreeBuilder::finish` releases every slot the new root cannot reach
/// **only on the parse/splice lineage** (see [`GreenTree::releasable`]): a tree
/// assembled through the public [`GreenNode::with_children`] can hold a shared
/// root whose edge list names other arenas, and releasing around it would leave
/// those edges dangling. Such a tree is marked unreleasable and keeps every
/// slot it has; a splice built on one inherits the mark. Within that lineage
/// `based_on` rebuilds the lowest released slot rather than appending, so a
/// tree's slots are bounded by the arenas it can reach rather than by how many
/// edits produced it.
fn released_arena() -> &'static Arc<GreenArena> {
    static RELEASED: std::sync::OnceLock<Arc<GreenArena>> = std::sync::OnceLock::new();
    RELEASED.get_or_init(|| Arc::new(GreenArena::default()))
}

fn is_released(arena: &Arc<GreenArena>) -> bool {
    Arc::ptr_eq(arena, released_arena())
}

fn released_slot() -> Arc<GreenArena> {
    Arc::clone(released_arena())
}

/// The arena ids a root can reach, on the construction invariant that only a
/// root's edge list names another arena.
///
/// Every arena a splice builds holds one deep-copied item subtree and the root;
/// an item's own edges stay inside it (the copy is total), and a whole-file
/// arena's edges stay inside it (one parse wrote them). So the only cross-arena
/// edges in a tree are the root's, and `{root.arena} + {each root edge's arena}`
/// is the reachable set. Debug builds check that against a full walk.
fn reachable_arenas_of(arena: &GreenArena, root: GreenChild) -> ReachableArenas {
    let data = &arena.nodes[root.index as usize];
    let mut reachable = ReachableArenas::new();
    reachable.insert(root.arena);
    let start = data.first_edge as usize;
    for child in &arena.edges[start..start + data.edge_count as usize] {
        reachable.insert(child.arena);
    }
    reachable
}

/// The arena ids one root can reach, as an inline set.
///
/// A whole-file parse reaches one arena and a splice reaches a handful, so the
/// set lives in a fixed array: `finish` runs on every parse and every hit, and
/// a `Vec` there would be one heap allocation per tree — exactly the kind of
/// per-tree cost this layout exists to remove. Only a tree with more than
/// [`INLINE_ARENAS`] reachable arenas spills to the heap.
struct ReachableArenas {
    inline: [u16; INLINE_ARENAS],
    len: usize,
    spill: Vec<u16>,
}

const INLINE_ARENAS: usize = 16;

impl ReachableArenas {
    fn new() -> ReachableArenas {
        ReachableArenas {
            inline: [0; INLINE_ARENAS],
            len: 0,
            spill: Vec::new(),
        }
    }

    fn insert(&mut self, arena: u16) {
        if self.contains(arena) {
            return;
        }
        if self.len < INLINE_ARENAS {
            self.inline[self.len] = arena;
        } else {
            self.spill.push(arena);
        }
        self.len += 1;
    }

    fn contains(&self, arena: u16) -> bool {
        let inline_len = self.len.min(INLINE_ARENAS);
        self.inline[..inline_len].contains(&arena) || self.spill.contains(&arena)
    }

    /// The set as a vector, for the debug-only reachability check.
    #[cfg(debug_assertions)]
    fn to_vec(&self) -> Vec<u16> {
        self.inline[..self.len.min(INLINE_ARENAS)]
            .iter()
            .chain(&self.spill)
            .copied()
            .collect()
    }
}

/// Debug-only: check the cheap reachable set against a full walk of the tree.
///
/// Runs **before** any slot is released, so a tree that violates the "only a
/// root's edges cross an arena" invariant aborts while it is still intact.
#[cfg(debug_assertions)]
fn assert_reachable_set(arenas: &[Arc<GreenArena>], root: GreenChild, reachable: &ReachableArenas) {
    let mut walked: Vec<u16> = Vec::new();
    let mut stack: Vec<(u16, u32)> = vec![(root.arena, root.index)];
    while let Some((arena, index)) = stack.pop() {
        if !walked.contains(&arena) {
            walked.push(arena);
        }
        let arena = &arenas[usize::from(arena)];
        let data = &arena.nodes[index as usize];
        let start = data.first_edge as usize;
        for child in &arena.edges[start..start + data.edge_count as usize] {
            if !walked.contains(&child.arena) {
                walked.push(child.arena);
            }
            if !child.token {
                stack.push((child.arena, child.index));
            }
        }
    }
    let mut expected = reachable.to_vec();
    expected.sort_unstable();
    expected.dedup();
    walked.sort_unstable();
    walked.dedup();
    assert_eq!(
        walked, expected,
        "the root-edge reachable set must equal the walked one"
    );
}

/// Debug-only: every slot outside `reachable` must be a released placeholder.
#[cfg(debug_assertions)]
fn assert_all_released(arenas: &[Arc<GreenArena>], reachable: &ReachableArenas) {
    for (slot, arena) in arenas.iter().enumerate() {
        let id = u16::try_from(slot).expect("a slot index is a u16");
        assert!(
            reachable.contains(id) || is_released(arena),
            "slot {id} is unreachable but still holds storage"
        );
    }
}

/// The arenas one tree is made of, in arena-id order.
///
/// Immutable once built: an arena is shared by every tree that holds an `Arc`
/// to it, and no code path rewrites one. A tree that appends (an incremental
/// splice) builds a *new* arena and shares the rest.
#[derive(Debug)]
struct GreenTree {
    arenas: Vec<Arc<GreenArena>>,
    /// Whether this tree was built along the parse/splice lineage only.
    ///
    /// The release step (`GreenTreeBuilder::finish`) assumes one invariant:
    /// every arena's edges stay inside that arena, except the root's own edge
    /// list. A whole-file parse and a splice both keep it — an imported item
    /// subtree is copied whole, and a splice only ever builds on a tree that
    /// already had it — but the **public** [`GreenNode::with_children`] does
    /// not: it can be handed the root of a multi-arena tree, whose edges name
    /// other arenas.
    ///
    /// This bit makes that difference machine-checked instead of documented.
    /// A tree that has ever been assembled through `with_children` is `false`,
    /// and `finish` never releases slots in a tree built from it. The bit is
    /// inherited: it survives a splice, so a caller cannot launder a
    /// `with_children` tree into a releasable one by parsing around it.
    releasable: bool,
}

/// A handle on one node of an immutable green tree.
///
/// The handle is `Arc<GreenTree>` plus `(arena, slot)`: 16 bytes, and cloning
/// it is one refcount bump. It is **not** an owner of the node's storage — the
/// tree owns every arena — so a handle stays valid exactly as long as some tree
/// that shares the node's arena is alive, which the `Arc` in the handle
/// guarantees.
#[derive(Clone)]
pub struct GreenNode {
    tree: Arc<GreenTree>,
    arena: u16,
    index: u32,
}

impl GreenNode {
    fn arena_ref(&self) -> &GreenArena {
        &self.tree.arenas[usize::from(self.arena)]
    }

    fn data(&self) -> &GreenNodeData {
        &self.arena_ref().nodes[self.index as usize]
    }

    pub fn kind(&self) -> SyntaxKind {
        self.data().kind
    }

    /// This node's children, as a view over the arena that stores them.
    ///
    /// **This is the shape change of.** The method used to
    /// return `&[GreenElement]`, a borrowed slice of self-describing elements;
    /// a stored child is now an 8-byte arena reference, which cannot name the
    /// arena it lives in, so the slice alone is no longer enough to resolve a
    /// child. [`Children`] is that slice paired with its arena context, and it
    /// offers what the slice offered: `len`, `is_empty`, `iter` (double-ended
    /// and exact-size), `first`, `last`, `get`, `at`, `slice`, and iteration by
    /// value or by reference. `node.children()[i]` became
    /// `node.children().at(i)`, because `Index` cannot return a view it would
    /// have to construct.
    pub fn children(&self) -> Children<'_> {
        let arena = self.arena_ref();
        let data = &arena.nodes[self.index as usize];
        let start = data.first_edge as usize;
        let end = start + data.edge_count as usize;
        Children {
            tree: Arc::clone(&self.tree),
            view: &self.tree,
            edges: &arena.edges[start..end],
        }
    }

    pub fn text_len(&self) -> TextSize {
        self.data().text_len
    }

    /// Whether both handles name the same node, by arena identity and slot.
    ///
    /// An arena is the node's storage: two handles cloned from one subtree
    /// point into the same arena slot, so an incremental splice that reuses a
    /// sibling still observes the very same node. The comparison is on the
    /// arena **allocation**, not on its position in either tree's arena list,
    /// which is what lets a spliced tree (whose list is the old list plus one)
    /// compare its reused nodes against the previous tree's handles.
    pub fn is_same_node(&self, other: &GreenNode) -> bool {
        self.index == other.index
            && Arc::ptr_eq(
                &self.tree.arenas[usize::from(self.arena)],
                &other.tree.arenas[usize::from(other.arena)],
            )
    }

    /// The unique identity the parse-cache census deduplicates by: the arena
    /// allocation together with the slot index.
    ///
    /// The pair is opaque: it is only ever compared for equality, never
    /// dereferenced or persisted, and it is stable for as long as the tree the
    /// node belongs to lives.
    pub fn identity(&self) -> (usize, u32) {
        (
            Arc::as_ptr(&self.tree.arenas[usize::from(self.arena)]) as *const () as usize,
            self.index,
        )
    }

    /// The number of node handles sharing this tree's arena list.
    ///
    /// This replaced the old child-array refcount: nodes no longer own an
    /// allocation, so the only refcount a node has is the tree it reads.
    /// Exposed for the structural-sharing proofs, which use it to show that a
    /// view does not create a second copy of the storage.
    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.tree)
    }

    /// Reconstruct the exact source represented by this subtree.
    pub fn text(&self) -> String {
        let mut text = String::with_capacity(usize::from(self.text_len()));
        let mut stack: Vec<GreenChild> = Vec::new();
        push_children(&mut stack, self.child_refs());
        while let Some(child) = stack.pop() {
            if child.token {
                text.push_str(self.token_at(child).text());
            } else {
                push_children(&mut stack, self.child_refs_of(child));
            }
        }
        text
    }

    pub fn contains_node(&self, kind: SyntaxKind) -> bool {
        if self.kind() == kind {
            return true;
        }
        let mut stack: Vec<GreenChild> = Vec::new();
        push_children(&mut stack, self.child_refs());
        while let Some(child) = stack.pop() {
            if child.token {
                continue;
            }
            if self.node_at(child).kind() == kind {
                return true;
            }
            push_children(&mut stack, self.child_refs_of(child));
        }
        false
    }

    pub fn tokens(&self) -> Vec<&GreenToken> {
        self.tokens_iter().collect()
    }

    /// Walk tokens in source order without allocating a whole-file token list.
    pub fn tokens_iter(&self) -> impl Iterator<Item = &GreenToken> {
        let mut stack: Vec<GreenChild> = Vec::new();
        push_children(&mut stack, self.child_refs());
        std::iter::from_fn(move || {
            while let Some(child) = stack.pop() {
                if child.token {
                    return Some(self.token_at(child));
                }
                push_children(&mut stack, self.child_refs_of(child));
            }
            None
        })
    }

    /// This node's child references, as the arena stores them.
    pub fn child_refs(&self) -> &[GreenChild] {
        let arena = self.arena_ref();
        let data = &arena.nodes[self.index as usize];
        let start = data.first_edge as usize;
        let end = start + data.edge_count as usize;
        &arena.edges[start..end]
    }

    /// A node's child references, given the node's own slot.
    ///
    /// The typed views walk a tree by slot id: they read a child's kind and
    /// text length through [`GreenNode::kind_at`]/[`GreenNode::text_len_at`]
    /// and only mint a handle ([`GreenNode::node_at`]) when they keep the
    /// child. None of the three steps touches another arena, so a walk stays a
    /// run of slices into the arena the tree already holds.
    pub(crate) fn child_refs_of(&self, child: GreenChild) -> &[GreenChild] {
        let arena = &self.tree.arenas[usize::from(child.arena)];
        let data = &arena.nodes[child.index as usize];
        let start = data.first_edge as usize;
        let end = start + data.edge_count as usize;
        &arena.edges[start..end]
    }

    /// This node as the slot id a stored child reference uses.
    ///
    /// The typed views and [`GreenNode::node_at`] speak this currency: a view
    /// keeps the tree handle it already has plus this 8-byte id, never a copy
    /// of the node's record. It is the probe the round-trip tests read (a view
    /// must resolve its own slot back to the same node), which is why it is
    /// compiled for tests only: production code never needs to spell the id
    /// it already holds.
    #[cfg(test)]
    pub(crate) fn slot(&self) -> GreenChild {
        GreenChild::node(self.arena, self.index)
    }

    /// The handle on the node `child` names: the one step that costs a
    /// refcount bump.
    pub(crate) fn node_at(&self, child: GreenChild) -> GreenNode {
        #[cfg(test)]
        mint_probe::record();
        GreenNode {
            tree: Arc::clone(&self.tree),
            arena: child.arena,
            index: child.index,
        }
    }

    /// Borrow the token `child` names, without copying the record or minting a
    /// handle.
    pub(crate) fn token_at(&self, child: GreenChild) -> &GreenToken {
        &self.tree.arenas[usize::from(child.arena)].tokens[child.index as usize]
    }

    /// The kind of the child `child` names, read from the arena record.
    ///
    /// Answers for node and token slots alike, which is what lets a walk
    /// filter by kind — skipping trivia and rejected children — before it
    /// mints a single handle.
    pub(crate) fn kind_at(&self, child: GreenChild) -> SyntaxKind {
        if child.token {
            self.token_at(child).kind()
        } else {
            self.tree.arenas[usize::from(child.arena)].nodes[child.index as usize].kind
        }
    }

    /// The text length of the child `child` names, read from the arena record.
    pub(crate) fn text_len_at(&self, child: GreenChild) -> TextSize {
        if child.token {
            self.token_at(child).text_len()
        } else {
            self.tree.arenas[usize::from(child.arena)].nodes[child.index as usize].text_len
        }
    }

    /// The arena id this node's slot lives in.
    pub fn arena_index(&self) -> u16 {
        self.arena
    }

    /// How many arena **slots** the tree's list holds, released ones included.
    ///
    /// This is the quantity the 16-bit arena-id space bounds, so it is what a
    /// caller can watch for id-space pressure. It is not the number of arenas
    /// that still hold storage: a released slot keeps its id as a shared empty
    /// placeholder (see the module's `released_arena`), and
    /// [`GreenNode::retained_bytes`] does not charge its storage.
    ///
    /// A tree on the parse/splice lineage holds one slot per reachable arena
    /// plus at most one released slot at a time, so an edit chain does not grow
    /// it. A tree assembled through [`GreenNode::with_children`] is never
    /// released and accumulates one slot per rebuild.
    pub fn arena_count(&self) -> usize {
        self.tree.arenas.len()
    }

    /// The bytes this tree retains, counted as allocation payloads.
    ///
    /// This is the parse-cache accounting's "what would dropping the entry
    /// release" number, and it replaces the pre-arena formula that charged one
    /// child allocation per node. It is **exact for the layout this module
    /// owns**: every term is one allocation's payload size, the same quantity a
    /// counting allocator accumulates, so no size-class rounding and no
    /// undocumented header is hidden in it.
    ///
    /// * the `Arc<GreenTree>` block: its two counters plus the `GreenTree`
    ///   record — a `Vec` of arena handles **and** the lineage bit
    ///   ([`GreenTree::releasable`]), which is why the record is 32 bytes rather
    ///   than the 24 a bare `Vec` would take;
    /// * the arena-list buffer;
    /// * per arena, the `Arc<GreenArena>` block (counters plus the
    ///   `GreenArena` record) and its three arrays at **capacity**, because
    ///   that is what the allocation reserves. `sink_file` reserves exactly
    ///   `nodes + tokens` edges while a file has `nodes - 1 + tokens` of them,
    ///   so one 8-byte slot per parse is charged as reserved.
    ///
    /// Released slots (see the module's `released_arena`) share one empty
    /// arena: the block itself is charged **once**, on the first released slot,
    /// and every further released slot costs only its pointer in the arena
    /// list.
    ///
    /// It is the *tree's* cost: an arena an older parse also holds is charged
    /// here too, so the sum over several entries double-counts shared arenas
    /// (the parse cache's per-entry charge does the same; `distinct_nodes` is
    /// the deduplicated population).
    pub fn retained_bytes(&self) -> usize {
        let mut bytes = 2 * std::mem::size_of::<usize>() + std::mem::size_of::<GreenTree>();
        bytes += self.tree.arenas.capacity() * std::mem::size_of::<Arc<GreenArena>>();
        let mut released_counted = false;
        for arena in &self.tree.arenas {
            if is_released(arena) {
                // Every released slot shares one empty arena: charge the block
                // once, not once per slot.
                if !released_counted {
                    bytes += 2 * std::mem::size_of::<usize>() + std::mem::size_of::<GreenArena>();
                    released_counted = true;
                }
                continue;
            }
            bytes += 2 * std::mem::size_of::<usize>() + std::mem::size_of::<GreenArena>();
            bytes += arena.nodes.capacity() * std::mem::size_of::<GreenNodeData>();
            bytes += arena.tokens.capacity() * std::mem::size_of::<GreenToken>();
            bytes += arena.edges.capacity() * std::mem::size_of::<GreenChild>();
        }
        bytes
    }

    /// A tree made of `children` under one new `kind` root.
    ///
    /// The children may come from one tree or several: a child from a tree
    /// whose arena list is *not* a prefix of the new one is deep-copied into
    /// the new arena, so the references it stores stay valid. Children from one
    /// tree keep their identity (the new root names their existing slots), which
    /// is what makes a shared subtree observable as the same node.
    ///
    /// This is a construction helper, not the incremental path, and it never
    /// **releases** slots: a child may be the root of a multi-arena tree, whose
    /// edge list names other arenas, so the tree it builds can hold cross-arena
    /// edges that a release would dangle. It appends instead (or rebuilds a
    /// released slot the base already had), so every arena it keeps stays
    /// reachable by construction; a sequence of rebuilds therefore does
    /// accumulate one slot each. The arena-id space is 16-bit: a caller that
    /// appends past it panics in the builder rather than producing an
    /// unnameable arena.
    pub fn with_children(kind: SyntaxKind, children: Vec<GreenNode>) -> GreenNode {
        let mut builder = GreenTreeBuilder::based_on(children.first()).unreleasable();
        let refs = children.iter().map(|child| builder.import(child)).collect();
        let root = builder.node(kind, refs);
        builder.finish(root)
    }
}

/// Push a node's children as work items, reverse order so a heap-stack walk
/// visits them in document order.
fn push_children(stack: &mut Vec<GreenChild>, children: &[GreenChild]) {
    stack.extend(children.iter().rev().copied());
}

impl std::fmt::Debug for GreenNode {
    /// One node's header. Deliberately not recursive: a green tree can nest
    /// thousands of levels deep (see the module docs), so formatting a whole
    /// subtree belongs to [`GreenNode::text`], not to `Debug`.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("GreenNode")
            .field("kind", &self.kind())
            .field("text_len", &self.text_len())
            .finish_non_exhaustive()
    }
}

impl PartialEq for GreenNode {
    /// Structural equality: two handles are equal when their subtrees are.
    ///
    /// Compared on a heap stack, unlike the old derived implementation, so an
    /// assertion over a deep tree cannot overflow the call stack. Node identity
    /// is not part of equality — two separate parses of the same bytes are
    /// equal — which is what [`GreenNode::is_same_node`] answers instead.
    fn eq(&self, other: &GreenNode) -> bool {
        let mut stack: Vec<(GreenChild, GreenChild)> = Vec::new();
        if !same_children(self, other, &mut stack) {
            return false;
        }
        while let Some((left, right)) = stack.pop() {
            if left.token != right.token {
                return false;
            }
            if left.token {
                if self.token_at(left) != other.token_at(right) {
                    return false;
                }
                continue;
            }
            let left_node = self.node_at(left);
            let right_node = other.node_at(right);
            if left_node.kind() != right_node.kind()
                || left_node.text_len() != right_node.text_len()
                || !same_children(&left_node, &right_node, &mut stack)
            {
                return false;
            }
        }
        true
    }
}

/// Push the child pairs of two equal-kind, equal-length nodes, or answer
/// `false` when their children differ in number.
fn same_children(
    left: &GreenNode,
    right: &GreenNode,
    stack: &mut Vec<(GreenChild, GreenChild)>,
) -> bool {
    let left = left.child_refs();
    let right = right.child_refs();
    if left.len() != right.len() {
        return false;
    }
    stack.extend(
        left.iter()
            .rev()
            .zip(right.iter().rev())
            .map(|(a, b)| (*a, *b)),
    );
    true
}

impl Eq for GreenNode {}

/// A node's children, as a view over the arena that holds them.
///
/// This is the "arena context" the compact child reference needs: the stored
/// edges are 8 bytes each, and resolving one into a [`GreenElement`] view needs
/// the tree. `Children` is that pairing, and it is what
/// [`GreenNode::children`] returns — the public shape changed from a borrowed
/// slice of self-describing elements to this collection, because a slice of
/// 8-byte ids cannot name its own arena.
#[derive(Clone)]
pub struct Children<'a> {
    /// The tree, kept alive for the children's lifetime.
    tree: Arc<GreenTree>,
    /// The same tree, borrowed with the lifetime the views are handed out with:
    /// the `Arc` proves the arena outlives `'a`, and this reference is what lets
    /// a token view be `&'a GreenToken` instead of a borrow of `self`.
    view: &'a GreenTree,
    edges: &'a [GreenChild],
}

impl<'a> Children<'a> {
    pub fn len(&self) -> usize {
        self.edges.len()
    }

    pub fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }

    pub fn iter(&self) -> ChildrenIter<'a> {
        ChildrenIter {
            tree: Arc::clone(&self.tree),
            view: self.view,
            edges: self.edges,
        }
    }

    pub fn get(&self, index: usize) -> Option<GreenElement<'a>> {
        self.edges.get(index).map(|child| self.element(*child))
    }

    /// The child at `index`, panicking like slice indexing.
    pub fn at(&self, index: usize) -> GreenElement<'a> {
        self.element(self.edges[index])
    }

    pub fn first(&self) -> Option<GreenElement<'a>> {
        self.get(0)
    }

    pub fn last(&self) -> Option<GreenElement<'a>> {
        self.edges.last().map(|child| self.element(*child))
    }

    /// A sub-range of these children, for the declaration views that read a
    /// header group out of a flat sibling list.
    pub fn slice(&self, from: usize, to: usize) -> Children<'a> {
        Children {
            tree: Arc::clone(&self.tree),
            view: self.view,
            edges: &self.edges[from..to],
        }
    }

    fn element(&self, child: GreenChild) -> GreenElement<'a> {
        if child.token {
            GreenElement::Token(
                &self.view.arenas[usize::from(child.arena)].tokens[child.index as usize],
            )
        } else {
            #[cfg(test)]
            mint_probe::record();
            GreenElement::Node(GreenNode {
                tree: Arc::clone(&self.tree),
                arena: child.arena,
                index: child.index,
            })
        }
    }
}

impl std::fmt::Debug for Children<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_list().entries(self.iter()).finish()
    }
}

impl<'a> IntoIterator for Children<'a> {
    type Item = GreenElement<'a>;
    type IntoIter = ChildrenIter<'a>;

    fn into_iter(self) -> ChildrenIter<'a> {
        ChildrenIter {
            tree: self.tree,
            view: self.view,
            edges: self.edges,
        }
    }
}

impl<'a> IntoIterator for &Children<'a> {
    type Item = GreenElement<'a>;
    type IntoIter = ChildrenIter<'a>;

    fn into_iter(self) -> ChildrenIter<'a> {
        self.iter()
    }
}

impl ExactSizeIterator for ChildrenIter<'_> {}

impl std::fmt::Debug for ChildrenIter<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_list().entries(self.clone()).finish()
    }
}

/// The iterator over a [`Children`] collection.
pub struct ChildrenIter<'a> {
    tree: Arc<GreenTree>,
    view: &'a GreenTree,
    edges: &'a [GreenChild],
}

impl<'a> ChildrenIter<'a> {
    fn element(&self, child: GreenChild) -> GreenElement<'a> {
        if child.token {
            GreenElement::Token(
                &self.view.arenas[usize::from(child.arena)].tokens[child.index as usize],
            )
        } else {
            #[cfg(test)]
            mint_probe::record();
            GreenElement::Node(GreenNode {
                tree: Arc::clone(&self.tree),
                arena: child.arena,
                index: child.index,
            })
        }
    }
}

impl<'a> Iterator for ChildrenIter<'a> {
    type Item = GreenElement<'a>;

    fn next(&mut self) -> Option<GreenElement<'a>> {
        let (first, rest) = self.edges.split_first()?;
        self.edges = rest;
        Some(self.element(*first))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.edges.len(), Some(self.edges.len()))
    }
}

impl<'a> DoubleEndedIterator for ChildrenIter<'a> {
    fn next_back(&mut self) -> Option<GreenElement<'a>> {
        let (last, rest) = self.edges.split_last()?;
        self.edges = rest;
        Some(self.element(*last))
    }
}

impl<'a> Clone for ChildrenIter<'a> {
    fn clone(&self) -> ChildrenIter<'a> {
        ChildrenIter {
            tree: Arc::clone(&self.tree),
            view: self.view,
            edges: self.edges,
        }
    }
}

/// A node or a token, as a traversal view.
///
/// The variant shapes are what the pre-arena `GreenElement` had; only their
/// storage moved. `Node` owns a [`GreenNode`] handle (16 bytes, one refcount
/// bump) and `Token` borrows the token record from the arena, so a walk never
/// copies a token.
#[derive(Clone)]
pub enum GreenElement<'a> {
    Node(GreenNode),
    Token(&'a GreenToken),
}

impl<'a> GreenElement<'a> {
    pub fn text_len(&self) -> TextSize {
        match self {
            GreenElement::Node(node) => node.text_len(),
            GreenElement::Token(token) => token.text_len(),
        }
    }

    pub const fn is_node(&self) -> bool {
        matches!(self, GreenElement::Node(_))
    }

    pub const fn is_token(&self) -> bool {
        matches!(self, GreenElement::Token(_))
    }

    pub const fn as_node(&self) -> Option<&GreenNode> {
        match self {
            GreenElement::Node(node) => Some(node),
            GreenElement::Token(_) => None,
        }
    }

    pub const fn as_token(&self) -> Option<&GreenToken> {
        match self {
            GreenElement::Node(_) => None,
            GreenElement::Token(token) => Some(token),
        }
    }
}

impl std::fmt::Debug for GreenElement<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GreenElement::Node(node) => node.fmt(formatter),
            GreenElement::Token(token) => token.fmt(formatter),
        }
    }
}

/// Builds one arena and the tree around it.
///
/// The builder is the only writer: the event sink drives one from node starts
/// and finishes, and the incremental splice drives one from a previous tree
/// plus the reparsed item's subtree. Nothing built here is visible until
/// [`finish`](GreenTreeBuilder::finish) hands out a [`GreenNode`], which is
/// what keeps an arena immutable after publication.
pub struct GreenTreeBuilder {
    arenas: Vec<Arc<GreenArena>>,
    arena: GreenArena,
    /// Arena id the arena under construction will get in `arenas`.
    arena_id: u16,
    /// Whether this tree is on the parse/splice lineage (see `GreenTree::releasable`).
    ///
    /// `true` for a whole-file parse and for a splice built on a `true` tree;
    /// `false` once a tree is assembled through [`GreenNode::with_children`],
    /// and inherited by everything built on top of it. Release requires it.
    releasable: bool,
    /// Whether `finish` may **release** slots the new root cannot reach.
    ///
    /// Set only by the incremental splice, whose construction guarantees the
    /// invariant the release relies on: every arena's edges stay inside that
    /// arena except the root's own edge list (an item subtree is deep-copied
    /// whole, and a whole-file arena's edges stay inside it). [`GreenNode::with_children`]
    /// cannot guarantee it — a caller may hand it the root of a multi-arena tree,
    /// whose edge list names other arenas — so that path never releases: it
    /// appends, and every arena it keeps stays reachable by construction.
    release: bool,
    /// Whether `finish` **replaces** `arenas[arena_id]` instead of appending.
    ///
    /// A splice rebuilds a slot its predecessor already had: either the arena
    /// that held the previous root and the item being rewritten (its storage is
    /// no longer named), or the lowest **released** slot. `finish` then releases
    /// every slot the new root cannot reach, so appending is not a growth path
    /// either.
    replace: bool,
}

impl GreenTreeBuilder {
    pub(crate) fn new() -> GreenTreeBuilder {
        GreenTreeBuilder::with_capacity(0, 0, 0)
    }

    pub(crate) fn with_capacity(nodes: usize, tokens: usize, edges: usize) -> GreenTreeBuilder {
        GreenTreeBuilder {
            arenas: Vec::new(),
            arena: GreenArena {
                nodes: Vec::with_capacity(nodes),
                tokens: Vec::with_capacity(tokens),
                edges: Vec::with_capacity(edges),
            },
            arena_id: 0,
            replace: false,
            releasable: true,
            release: false,
        }
    }

    /// A builder whose new arena is appended after `base`'s arenas.
    ///
    /// The base's arena list is copied (one `Arc` clone per arena), so every
    /// reference into it keeps its meaning: arena ids are positions in that
    /// list, and the prefix is unchanged.
    pub fn based_on(base: Option<&GreenNode>) -> GreenTreeBuilder {
        match base {
            Some(node) => {
                let arenas = node.tree.arenas.clone();
                match arenas.iter().position(is_released) {
                    // Rebuilding a released slot instead of appending is what
                    // keeps the slot count bounded by the reachable set, however
                    // many edits produced the tree.
                    Some(slot) => GreenTreeBuilder {
                        arenas,
                        arena: GreenArena::default(),
                        arena_id: u16::try_from(slot).expect("a slot index is a u16"),
                        replace: true,
                        releasable: node.tree.releasable,
                        release: false,
                    },
                    None => GreenTreeBuilder {
                        arena_id: u16::try_from(arenas.len()).unwrap_or_else(|_| {
                            panic!(
                                "a tree holds at most 65536 arena slots; this constructor is \
                                 for fresh trees, test fixtures and splices whose list has no \
                                 released slot"
                            )
                        }),
                        arenas,
                        arena: GreenArena::default(),
                        replace: false,
                        releasable: node.tree.releasable,
                        release: false,
                    },
                }
            }
            None => GreenTreeBuilder::new(),
        }
    }

    /// A builder that rebuilds `arena_id` in place, keeping every other arena.
    ///
    /// Used by the incremental splice when it can prove the arena holds nothing
    /// the new tree keeps: the previous root and the item being replaced. When
    /// that is not provable the splice appends instead, and `finish` releases
    /// whatever the new root cannot reach.
    pub fn replacing(base: &GreenNode, arena_id: u16) -> GreenTreeBuilder {
        debug_assert!(arena_id != 0, "arena 0 is the whole-file parse's arena");
        GreenTreeBuilder {
            arenas: base.tree.arenas.clone(),
            arena: GreenArena::default(),
            arena_id,
            replace: true,
            releasable: base.tree.releasable,
            release: true,
        }
    }

    /// Mark the tree under construction as assembled by a public constructor.
    ///
    /// Its arena graph may hold cross-arena edges (a shared root's edge list),
    /// so nothing built on it may release slots.
    fn unreleasable(mut self) -> GreenTreeBuilder {
        self.releasable = false;
        self
    }

    /// Release the slots the built root cannot reach (see the `release` field).
    ///
    /// Only a tree the caller built with a guaranteed-clean arena graph may ask
    /// for this: the splice does, `with_children` does not.
    pub fn releasing(mut self) -> GreenTreeBuilder {
        self.release = true;
        self
    }

    pub fn token(&mut self, kind: SyntaxKind, range: TextRange, text: &FileText) -> GreenChild {
        let token = GreenToken::from_range(kind, range, text);
        self.push_token(token)
    }

    fn push_token(&mut self, token: GreenToken) -> GreenChild {
        let index = u32::try_from(self.arena.tokens.len()).expect("an arena holds < 2^32 tokens");
        self.arena.tokens.push(token);
        GreenChild::token(self.arena_id, index)
    }

    pub fn node(&mut self, kind: SyntaxKind, children: Vec<GreenChild>) -> GreenChild {
        let mut text_len = TextSize::default();
        for child in &children {
            text_len += self.text_len_of(*child);
        }
        let first_edge =
            u32::try_from(self.arena.edges.len()).expect("an arena holds < 2^32 edges");
        let edge_count = u32::try_from(children.len()).expect("a node holds < 2^32 children");
        self.arena.edges.extend(children);
        let index = u32::try_from(self.arena.nodes.len()).expect("an arena holds < 2^32 nodes");
        self.arena.nodes.push(GreenNodeData {
            kind,
            text_len,
            first_edge,
            edge_count,
        });
        GreenChild::node(self.arena_id, index)
    }

    fn text_len_of(&self, child: GreenChild) -> TextSize {
        if child.arena == self.arena_id {
            if child.token {
                self.arena.tokens[child.index as usize].text_len()
            } else {
                self.arena.nodes[child.index as usize].text_len
            }
        } else {
            let arena = &self.arenas[usize::from(child.arena)];
            if child.token {
                arena.tokens[child.index as usize].text_len()
            } else {
                arena.nodes[child.index as usize].text_len
            }
        }
    }

    /// A reference to `node` that is valid in the tree this builder finishes.
    ///
    /// A node from a tree whose arena list is a prefix of this builder's list
    /// keeps its slot and arena id, so it stays the *same* node (that is the
    /// structural-sharing path). Any other node is deep-copied into the arena
    /// under construction, because a reference into a tree this builder does
    /// not carry would name the wrong arena.
    pub fn import(&mut self, node: &GreenNode) -> GreenChild {
        // The arena this builder rebuilds is about to be overwritten, so a node
        // that lived in it cannot be named by the new tree even though the
        // arena list still carries the old `Arc` until `finish`.
        if self.replace && node.arena == self.arena_id {
            return self.copy_subtree(node);
        }
        if self.shares_arena_list(&node.tree) {
            return GreenChild {
                index: node.index,
                arena: node.arena,
                token: false,
            };
        }
        self.copy_subtree(node)
    }

    fn shares_arena_list(&self, tree: &GreenTree) -> bool {
        tree.arenas.len() <= self.arenas.len()
            && tree
                .arenas
                .iter()
                .zip(&self.arenas)
                .all(|(left, right)| Arc::ptr_eq(left, right))
    }

    /// Copy `node`'s whole subtree into the arena under construction.
    ///
    /// Iterative on an explicit stack: the subtree may be thousands of levels
    /// deep (see the module docs). Token records are copied, so the copy does
    /// not depend on the source tree staying alive.
    fn copy_subtree(&mut self, node: &GreenNode) -> GreenChild {
        struct Frame {
            arena: u16,
            index: u32,
            next: usize,
            children: Vec<GreenChild>,
        }
        fn edges(tree: &GreenTree, arena: u16, index: u32) -> &[GreenChild] {
            let arena = &tree.arenas[usize::from(arena)];
            let data = &arena.nodes[index as usize];
            let start = data.first_edge as usize;
            let end = start + data.edge_count as usize;
            &arena.edges[start..end]
        }
        fn token(tree: &GreenTree, arena: u16, index: u32) -> &GreenToken {
            &tree.arenas[usize::from(arena)].tokens[index as usize]
        }
        fn kind(tree: &GreenTree, arena: u16, index: u32) -> SyntaxKind {
            tree.arenas[usize::from(arena)].nodes[index as usize].kind
        }

        let source = &node.tree;
        let mut stack = vec![Frame {
            arena: node.arena,
            index: node.index,
            next: 0,
            children: Vec::new(),
        }];
        loop {
            // Resolve this frame's next child before mutating anything.
            let (child, done) = {
                let frame = stack.last_mut().expect("the stack starts non-empty");
                let edges = edges(source, frame.arena, frame.index);
                match edges.get(frame.next) {
                    Some(child) => {
                        frame.next += 1;
                        (Some(*child), false)
                    }
                    None => (None, true),
                }
            };
            if let Some(child) = child {
                if child.token {
                    let copied = token(source, child.arena, child.index).clone();
                    let reference = self.push_token(copied);
                    stack
                        .last_mut()
                        .expect("the stack starts non-empty")
                        .children
                        .push(reference);
                } else {
                    stack.push(Frame {
                        arena: child.arena,
                        index: child.index,
                        next: 0,
                        children: Vec::new(),
                    });
                }
                continue;
            }
            debug_assert!(done);
            let frame = stack.pop().expect("the stack starts non-empty");
            let node_kind = kind(source, frame.arena, frame.index);
            let built = self.node(node_kind, frame.children);
            match stack.last_mut() {
                Some(parent) => parent.children.push(built),
                None => return built,
            }
        }
    }

    pub fn finish(mut self, root: GreenChild) -> GreenNode {
        debug_assert_eq!(root.arena, self.arena_id);
        let reachable = reachable_arenas_of(&self.arena, root);
        let built = Arc::new(self.arena);
        if self.replace {
            self.arenas[usize::from(self.arena_id)] = built;
        } else {
            self.arenas.push(built);
        }
        // The release is built on the "only a root's edges cross an arena"
        // invariant. Check it **before releasing anything**: releasing first and
        // asserting afterwards cannot save the tree, because the damage is
        // already done (the reviewer's probe on found exactly that).
        let release = self.release && self.releasable;
        #[cfg(debug_assertions)]
        if release {
            assert_reachable_set(&self.arenas, root, &reachable);
        }
        // Release every slot the new root cannot reach. This is what makes the
        // tree's retained set the *reachable* set: a splice that had to append
        // (its previous item's arena was not provably the root's own) still
        // leaves no dead arena behind, so an edit chain that rotates across
        // several items cannot grow the list.
        if release {
            for slot in 0..self.arenas.len() {
                let id = u16::try_from(slot).expect("a slot index is a u16");
                if !reachable.contains(id) && !is_released(&self.arenas[slot]) {
                    self.arenas[slot] = released_slot();
                }
            }
            #[cfg(debug_assertions)]
            assert_all_released(&self.arenas, &reachable);
        }
        GreenNode {
            tree: Arc::new(GreenTree {
                arenas: self.arenas,
                releasable: self.releasable,
            }),
            arena: root.arena,
            index: root.index,
        }
    }
}

impl Default for GreenTreeBuilder {
    fn default() -> GreenTreeBuilder {
        GreenTreeBuilder::new()
    }
}

/// One node's offset or length, as a [`TextSize`].
///
/// A node's length never exceeds the text it was built from, and every text
/// this crate builds a tree over is bounded by
/// the caller's input cap (the language server's `MAX_INPUT_FILE_BYTES`,
/// 64 MiB): the conversion is exact and the `min` never fires for text the
/// crate holds.
///
/// It saturates rather than wraps for text a caller feeds the syntax layer
/// directly (no route the server owns does), where the worst case is an
/// in-range clamped length instead of a wrapped one.
fn text_size(length: usize) -> TextSize {
    TextSize::new(length.min(u32::MAX as usize) as u32)
}

/// Test-only probe: how many node handles a walk minted.
///
/// A handle is the only per-node cost a view pays ([`GreenNode::node_at`],
/// [`Children::element`]), so counting the mints is how a test distinguishes
/// "the walk read slots and kept the ones it needed" from "the walk
/// materialised a handle for every child and threw most away". Per thread,
/// because the unit tests run in parallel.
#[cfg(test)]
pub(crate) mod mint_probe {
    use std::cell::Cell;

    thread_local! {
        static MINTS: Cell<usize> = const { Cell::new(0) };
    }

    pub(crate) fn record() {
        MINTS.with(|mints| mints.set(mints.get() + 1));
    }

    pub(crate) fn reset() {
        MINTS.with(|mints| mints.set(0));
    }

    pub(crate) fn count() -> usize {
        MINTS.with(Cell::get)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn range(start: u32, end: u32) -> TextRange {
        TextRange::new(TextSize::new(start), TextSize::new(end))
    }

    #[test]
    fn a_token_reads_the_generation_it_was_cut_from() {
        let old = FileText::from("let value = old;");
        let new = FileText::from("let value = new;");

        let old_token =
            GreenToken::from_range(SyntaxKind::IdentifierExpression, range(12, 15), &old);
        let new_token =
            GreenToken::from_range(SyntaxKind::IdentifierExpression, range(12, 15), &new);

        assert_eq!(old_token.text(), "old");
        assert_eq!(new_token.text(), "new");
        assert_eq!(old_token.range.range, range(12, 15));
        assert_eq!(old_token.text_len(), TextSize::new(3));

        // The old token keeps reading its own generation; creating a new
        // generation over the same offsets cannot retarget it.
        assert_eq!(old_token.text(), "old");
        assert!(!old.shares_text_with(&new));
    }

    #[test]
    fn a_out_of_bounds_range_contributes_no_text() {
        let text = FileText::from("abc");
        let token = GreenToken::from_range(SyntaxKind::IdentifierExpression, range(1, 99), &text);
        assert_eq!(token.text(), "");
        assert_eq!(token.text_len(), TextSize::new(0));
        assert_eq!(token.range.range, range(0, 0));
    }

    #[test]
    fn a_tree_may_hold_tokens_from_several_generations() {
        let head = FileText::from("head");
        let tail = FileText::from("tail");
        let mut builder = GreenTreeBuilder::new();
        let first = builder.token(SyntaxKind::IdentifierExpression, range(0, 4), &head);
        let second = builder.token(SyntaxKind::IdentifierExpression, range(0, 4), &tail);
        let root = builder.node(SyntaxKind::SourceFile, vec![first, second]);
        let tree = builder.finish(root);

        assert_eq!(tree.text(), "headtail");
        assert_eq!(tree.text_len(), TextSize::new(8));
        let tokens = tree.tokens();
        assert_eq!(tokens[0].text(), "head");
        assert_eq!(tokens[1].text(), "tail");
    }

    #[test]
    fn a_parse_shares_its_callers_generation_with_every_token() {
        let text = FileText::from("let value = 1;");
        let parsed = crate::parse_file_with_config(&text, crate::ParseConfig::arkts());
        let tokens = parsed.green.tokens();
        assert!(!tokens.is_empty());
        assert!(
            tokens.iter().all(|token| token.shares_text_with(&text)),
            "every token must read the caller's generation, not a copy"
        );
    }

    #[test]
    fn the_layout_pins_its_sizes() {
        // The layout pins of: the stored reference is what every
        // edge pays for, the handle is what every view and every root pays, and
        // the token record is what a token costs exactly once.
        assert_eq!(
            std::mem::size_of::<GreenChild>(),
            8,
            "one stored child edge"
        );
        assert_eq!(std::mem::size_of::<GreenNode>(), 16, "one node handle");
        assert_eq!(
            std::mem::size_of::<GreenElement<'_>>(),
            16,
            "one transient traversal view"
        );
        assert_eq!(std::mem::size_of::<GreenToken>(), 24, "one token record");
    }

    /// Every slot read agrees with the handle the same slot resolves to.
    ///
    /// The typed AST now reads kind and text length by id and only mints a
    /// handle for the children it keeps, so the two readings must be the same
    /// fact: a walk over the whole tree, tokens included, checks it.
    #[test]
    fn a_slot_read_agrees_with_the_handle_it_resolves_to() {
        let text = FileText::from("struct S { value: number; run(): void {} }");
        let parsed = crate::parse_file_with_config(&text, crate::ParseConfig::arkts());
        let mut stack = vec![parsed.green.slot()];
        let mut slots = 0usize;
        while let Some(slot) = stack.pop() {
            slots += 1;
            let node = parsed.green.node_at(slot);
            assert_eq!(parsed.green.kind_at(slot), node.kind(), "kind by id");
            assert_eq!(
                parsed.green.text_len_at(slot),
                node.text_len(),
                "text length by id"
            );
            for child in parsed.green.child_refs_of(slot) {
                if child.is_node() {
                    stack.push(*child);
                } else {
                    let token = parsed.green.token_at(*child);
                    assert_eq!(parsed.green.kind_at(*child), token.kind(), "token kind");
                    assert_eq!(
                        parsed.green.text_len_at(*child),
                        token.text_len(),
                        "token text length"
                    );
                }
            }
        }
        assert!(slots > 5, "the walk must reach the tree: {slots}");
    }

    /// A slot the arena does not have panics instead of resolving to a record.
    ///
    /// Ids are minted only by the arena (the fields are private, so a caller
    /// cannot forge one), which is what makes "read by id" safe: the only ids
    /// in circulation name slots the arena wrote.
    #[test]
    fn a_slot_the_arena_does_not_have_fails_closed() {
        let text = FileText::from("let value = 1;");
        let parsed = crate::parse_file_with_config(&text, crate::ParseConfig::arkts());
        let out_of_range = GreenChild::node(0, u32::MAX);
        assert!(
            std::panic::catch_unwind(|| parsed.green.kind_at(out_of_range)).is_err(),
            "an out-of-range slot must panic, not read some other record"
        );
        assert!(
            std::panic::catch_unwind(|| parsed.green.text_len_at(out_of_range)).is_err(),
            "an out-of-range token slot must panic as well"
        );
    }

    /// A **released** slot is empty, so a dangling edge into it panics too.
    ///
    /// `finish` replaces an unreachable arena with the shared empty
    /// placeholder and keeps its id (E1c). Reading that id must fail closed
    /// rather than answer with a zero-length record that looks alive.
    #[test]
    fn a_released_slot_fails_closed_instead_of_resolving() {
        let text = FileText::from("let value = 1;");
        let parsed = crate::parse_file_with_config(&text, crate::ParseConfig::arkts());
        let mut builder = GreenTreeBuilder::based_on(Some(&parsed.green)).releasing();
        let root = builder.node(SyntaxKind::SourceFile, Vec::new());
        let tree = builder.finish(root);

        assert_eq!(tree.arena_count(), 2, "the base arena keeps its id");
        assert_eq!(
            tree.kind_at(GreenChild::node(1, 0)),
            SyntaxKind::SourceFile,
            "the new root is readable"
        );
        assert!(
            std::panic::catch_unwind(|| tree.kind_at(GreenChild::node(0, 0))).is_err(),
            "the released slot must not resolve"
        );
    }

    #[test]
    fn a_cloned_node_shares_its_tree() {
        let text = FileText::from("let value = 1;");
        let parsed = crate::parse_file_with_config(&text, crate::ParseConfig::arkts());
        let GreenElement::Node(statement) = parsed.green.children().at(0) else {
            panic!("the source file holds a declaration");
        };
        let clone = statement.clone();
        assert!(statement.is_same_node(&clone));
        assert_eq!(clone.strong_count(), statement.strong_count());
        assert_eq!(clone.text(), statement.text());

        drop(clone);
        assert_eq!(statement.text(), "let value = 1;");
    }

    #[test]
    fn distinct_nodes_do_not_compare_as_the_same_node() {
        let text = FileText::from("let one = 1; let two = 2;");
        let parsed = crate::parse_file_with_config(&text, crate::ParseConfig::arkts());
        let mut declarations =
            parsed
                .green
                .children()
                .into_iter()
                .filter_map(|child| match child {
                    GreenElement::Node(node) => Some(node),
                    GreenElement::Token(_) => None,
                });
        let first = declarations.next().expect("the file holds a declaration");
        let second = declarations
            .next()
            .expect("the file holds a second declaration");
        assert!(!first.is_same_node(&second));
    }

    #[test]
    fn a_rebuilt_root_shares_its_children_by_identity() {
        let text = FileText::from("struct S { field: number; }");
        let parsed = crate::parse_file_with_config(&text, crate::ParseConfig::arkts());
        let GreenElement::Node(shared) = parsed.green.children().at(0) else {
            panic!("the source file holds a declaration");
        };
        let root =
            GreenNode::with_children(SyntaxKind::SourceFile, vec![shared.clone(), shared.clone()]);
        let children: Vec<_> = root.children().into_iter().collect();
        assert_eq!(children.len(), 2);
        let (GreenElement::Node(left), GreenElement::Node(right)) = (&children[0], &children[1])
        else {
            panic!("both children are nodes");
        };
        assert!(left.is_same_node(right));
        assert!(shared.is_same_node(left));
        assert_eq!(
            root.text(),
            "struct S { field: number; }struct S { field: number; }"
        );
    }

    #[test]
    fn a_rebuilt_root_copies_a_subtree_from_another_tree() {
        // A node from a tree the builder does not carry cannot be named by the
        // new tree's arena list: it must be deep-copied, and the copy must not
        // depend on the source tree staying alive. The first child's tree
        // becomes the base, so the *second* child is the one that is copied.
        let first = crate::parse("struct A { field: number; }");
        let second = crate::parse("struct B { other: string; }");
        let GreenElement::Node(base) = first.green.children().at(0) else {
            panic!("the file holds a declaration");
        };
        let GreenElement::Node(other) = second.green.children().at(0) else {
            panic!("the file holds a declaration");
        };
        let root =
            GreenNode::with_children(SyntaxKind::SourceFile, vec![base.clone(), other.clone()]);
        let GreenElement::Node(kept) = root.children().at(0) else {
            panic!("the rebuilt root holds the base declaration");
        };
        let GreenElement::Node(copied) = root.children().at(1) else {
            panic!("the rebuilt root holds the copied declaration");
        };
        assert!(
            kept.is_same_node(&base),
            "a child from the base tree keeps its slot"
        );
        assert!(
            !copied.is_same_node(&other),
            "a child from another tree is a copy, however equal its content"
        );
        assert_eq!(copied.kind(), other.kind());
        assert_eq!(copied.text(), "struct B { other: string; }");
        drop(second);
        assert_eq!(
            root.text(),
            "struct A { field: number; }struct B { other: string; }"
        );
    }

    #[test]
    fn a_builder_replacing_an_arena_copies_nodes_that_lived_in_it() {
        // The splice invariant: arena 1 currently holds a root and one item, and
        // the builder rebuilds that very slot. A node from the old arena cannot
        // be named by the new tree — its `Arc` is about to be dropped from the
        // list — so `import` must copy it.
        let first = crate::parse("struct A { field: number; }");
        let second = crate::parse("struct B { other: string; }");
        let GreenElement::Node(base) = first.green.children().at(0) else {
            panic!("the file holds a declaration");
        };
        let GreenElement::Node(other) = second.green.children().at(0) else {
            panic!("the file holds a declaration");
        };
        let two =
            GreenNode::with_children(SyntaxKind::SourceFile, vec![base.clone(), other.clone()]);
        assert_eq!(two.arena_count(), 2);
        let GreenElement::Node(in_arena_one) = two.children().at(1) else {
            panic!("the rebuilt root holds the appended copy");
        };
        assert_eq!(
            in_arena_one.arena_index(),
            1,
            "the appended arena holds the copy of the second tree's item"
        );

        let mut builder = GreenTreeBuilder::replacing(&two, 1);
        let kept = builder.import(&base);
        let imported = builder.import(&in_arena_one);
        let root = builder.node(SyntaxKind::SourceFile, vec![kept, imported]);
        let rebuilt = builder.finish(root);
        assert_eq!(rebuilt.arena_count(), 2, "the slot is reused, not appended");

        let GreenElement::Node(copied) = rebuilt.children().at(1) else {
            panic!("the rebuilt root holds the item");
        };
        assert!(
            !copied.is_same_node(&in_arena_one),
            "a rebuilt slot is a new arena"
        );
        assert_eq!(copied.text(), "struct B { other: string; }");
        let GreenElement::Node(still_there) = rebuilt.children().at(0) else {
            panic!("the rebuilt root holds the base declaration");
        };
        assert!(still_there.is_same_node(&base), "arena 0 is untouched");
    }

    #[test]
    fn a_rebuild_from_a_multi_arena_root_keeps_every_arena() {
        // The public constructor can be handed the **root** of a multi-arena
        // tree, whose edge list names another arena. Such a tree must not be
        // released: the shared root's edges would dangle into a released slot.
        // It appends, so every arena the new tree keeps stays reachable.
        let first = crate::parse("struct A { field: number; }");
        let second = crate::parse("struct B { other: string; }");
        let GreenElement::Node(base) = first.green.children().at(0) else {
            panic!("the file holds a declaration");
        };
        let GreenElement::Node(other) = second.green.children().at(0) else {
            panic!("the file holds a declaration");
        };
        let two =
            GreenNode::with_children(SyntaxKind::SourceFile, vec![base.clone(), other.clone()]);
        assert_eq!(two.arena_count(), 2, "an imported child gets its own arena");
        let text = two.text();

        // `two`'s root lives in arena 1, and its edges name arena 0 and arena 1:
        // exactly the cross-arena shape a release must not touch.
        let three = GreenNode::with_children(SyntaxKind::SourceFile, vec![two.clone()]);
        assert_eq!(
            three.arena_count(),
            3,
            "a rebuild appends; it does not release the arena the shared root reads"
        );
        assert!(three.children().at(0).is_node(), "the root is a node");
        assert_eq!(three.text(), text, "the shared root still reads its text");
        assert_eq!(
            three.tokens().len(),
            two.tokens().len(),
            "every token of the shared subtree is still there"
        );
    }

    #[test]
    fn a_tree_with_a_public_constructor_ancestor_is_never_released() {
        // The origin bit makes the release's invariant machine-checked: a tree
        // assembled through `with_children` is marked unreleasable, and a
        // builder that *asks* to release on top of it must refuse.
        let parsed = crate::parse("struct A { field: number; }");
        let GreenElement::Node(item) = parsed.green.children().at(0) else {
            panic!("the file holds a declaration");
        };
        let two = GreenNode::with_children(SyntaxKind::SourceFile, vec![item]);
        assert_eq!(two.arena_count(), 2);
        assert!(
            !two.tree.releasable,
            "the public constructor clears the bit"
        );

        let mut builder = GreenTreeBuilder::based_on(Some(&two)).releasing();
        let shared = builder.import(&two);
        let root = builder.node(SyntaxKind::SourceFile, vec![shared]);
        let three = builder.finish(root);

        assert!(!three.tree.releasable, "the mark is inherited");
        assert_eq!(
            three.arena_count(),
            3,
            "a releasing builder on an unreleasable tree appends instead of releasing"
        );
        assert_eq!(three.text(), "struct A { field: number; }");
        assert_eq!(three.tokens().len(), two.tokens().len());
    }

    #[test]
    fn the_compatibility_constructor_owns_one_generation_per_token() {
        let token = GreenToken::new(SyntaxKind::IdentifierExpression, "value");
        assert_eq!(token.text(), "value");
        assert_eq!(token.range.range, range(0, 5));
        assert_eq!(token.text_len(), TextSize::new(5));
    }
}
