//! Safe single-item incremental reparse.
//!
//! This module owns **one** rule and one splice: when an edit is provably
//! contained in **one** top-level item whose boundaries the edit cannot move,
//! only that item is reparsed and spliced into the previous lossless CST;
//! every other subtree is reused verbatim. Anything that is not provable falls
//! back to a whole-file parse. The rule lives here — in the layer that owns
//! parsing — and the document-change pipeline is a thin caller that only has to
//! supply a previous parse, its text, and the edit.
//!
//! # What "reused" means for a green node
//!
//! A [`GreenNode`] is a handle on one slot of a per-parse arena: the slot holds
//! the kind, the text length and a contiguous range of child references, and
//! those references are 8-byte `(arena, slot, node-or-token)` values over
//! [`GreenToken`]s that store a range bound to the immutable text generation the
//! token was cut from (see [`super::green`]), not text of their own. A node
//! carries **no parent pointer, no absolute offset and no identity table**: a
//! node's position is a running cursor over its siblings' text lengths, and two
//! nodes are the same node exactly when they name the same arena allocation and
//! slot ([`GreenNode::is_same_node`]). There is no hash-consing and no
//! interning, so a partial reparse cannot perturb an identity table.
//!
//! # What a splice shares
//!
//! The spliced tree is the previous tree's arena list with the arena that held
//! the previous root and the replaced item **rebuilt in place** (or, when that
//! is not provable, an arena added and every slot the new root cannot reach
//! released — see `syntax::green`), and every reused sibling is the previous
//! tree's slot named again: reuse is one `Arc` clone per shared arena, with no
//! subtree copied and no child array allocated. The one subtree that *is*
//! copied is the reparsed item — it comes from a separate parse, whose arena
//! cannot be named by the previous tree's list — and that copy is exactly the
//! item that had to be parsed anyway. An edit chain therefore holds one slot
//! per arena the tree can reach, whatever the number of hits.
//!
//! That makes reuse safe under one condition, which the decision below proves
//! before it reuses anything:
//!
//! > A subtree may be reused only when its text is **byte-identical** in the
//! > old and the new source.
//!
//! Because every token carries the generation its range belongs to, a reused
//! subtree *is* its old text: reading it goes through the old generation, and
//! the byte-identity condition is what proves that old text still equals the
//! new source. There is no stored file position to refresh and no cross-
//! generation slice: a range is only ever read through the generation it was
//! cut from. The spliced tree is therefore lossless by construction, and the
//! one quantity that could disagree — the total text length — is re-checked
//! before the result is returned.
//!
//! # What the decision proves
//!
//! [`ReparseDecision::decide`] is the single place that answers "hit or
//! fallback", and it answers **fallback** for every doubt. A fallback is a
//! whole-file parse: the same [`ParseOutput`] the caller would have produced,
//! so an over-eager fallback costs time and never correctness.
//!
//! The conditions, each of which is checked before any work is done:
//!
//! 1. **The edit names bytes of the old text** and sits on character
//!    boundaries ([`FallbackReason::EditOutOfBounds`] /
//!    [`FallbackReason::EditNotCharBoundary`]).
//! 2. **The inserted text contains no delimiter** — no `{`, `}`, quote,
//!    backtick, `/` or `\` ([`FallbackReason::InsertedDelimiter`]). Those
//!    characters open or close a brace group, a string, a template
//!    interpolation, a comment or a regular-expression literal, so an edit that
//!    writes one can change tokenization *outside* the item. `/` is refused
//!    even for division, because the same byte opens all three of a line
//!    comment, a block comment and a regex literal and this lexer decides which
//!    from the preceding token.
//! 3. **The replaced range touches no delimiter token of the old item** —
//!    inclusive of its ends for a pure insertion
//!    ([`FallbackReason::TouchedDelimiter`]). A deletion that removed a quote
//!    would let a string run past the item's `}` into the next item.
//! 4. **The replaced range lies inside exactly one top-level item**
//!    ([`FallbackReason::EditNotInsideOneItem`]), that item's kind is one this
//!    module is willing to reparse on its own
//!    ([`FallbackReason::ItemKindNotReparsable`]), and the range reaches neither
//!    the item's introducer nor its closer
//!    ([`FallbackReason::EditTouchesItemHead`] /
//!    [`FallbackReason::EditTouchesItemTail`]). Those two **significant** tokens
//!    are what fix the item's span, so leaving them byte-identical is what makes
//!    the span stable. What sits between them — modifiers, the name, the
//!    parameter list, the return type — is free, because none of it is what
//!    fixes the span; whether such an edit left the item an item of the same
//!    kind is a question the reparse's own answer settles
//!    ([`FallbackReason::ReparseShape`] /
//!    [`FallbackReason::ReparseNotClean`]).
//! 5. **The item parsed cleanly before the edit**
//!    ([`FallbackReason::ItemHasErrors`]): no `Error` node anywhere in its
//!    subtree and no reported error inside its span. An `Error` node is also
//!    how a *lexical* error is recorded in the tree, so this one check also
//!    proves that no lexer error from elsewhere in the file intersects the
//!    item's tokens. Recovery is where an in-place parse and a standalone parse
//!    of the same bytes could legitimately disagree — the in-place parse sees
//!    the following top-level tokens, the standalone one sees EOF — and no
//!    cheap check can rule that out.
//! 6. **The item parses cleanly after the edit**, as exactly one node of the
//!    same kind covering the whole item text, with one outline item over the
//!    same span and no syntax error
//!    ([`FallbackReason::ReparseShape`] /
//!    [`FallbackReason::ReparseNotClean`]). A parse with no recovery has no
//!    recovery to disagree about, and the shape check is what proves the
//!    standalone parse consumed the item and nothing else.
//! 7. **The outline and fold ranges compose** — exactly one outline item spans
//!    the item, and no fold or error straddles an edit end
//!    ([`FallbackReason::OutlineShape`], [`FallbackReason::FoldStraddlesItem`],
//!    [`FallbackReason::ErrorStraddlesEdit`]). Everything else is shifted by
//!    the edit's delta, which is exact because the rest of the file did not
//!    change.
//!
//! A caller that has no **provable predecessor** — no previous parse, or a
//! previous parse whose text is not the text this edit was applied to — records
//! [`FallbackReason::NoPredecessor`] /
//! [`FallbackReason::PredecessorTextMismatch`] and parses the whole file. Those
//! two reasons are the only ones a caller outside this module can record, which
//! is why [`IncrementalCounters::record_fallback`] is public.
//!
//! # Scope
//!
//! One edit, one top-level item, explicit fallback, measurement counters.
//! Cross-item edits, macros, a persistent cache and a parallel parser are all
//! out of scope, and every one of them falls back rather than being refused.

use std::sync::atomic::{AtomicUsize, Ordering};

use text_size::{TextRange, TextSize};

use super::ast::{DynamicImport, DynamicImportSpecifier, Module};
use super::config::ParseConfig;
use super::error::SyntaxError;
use super::green::{GreenChild, GreenElement, GreenNode, GreenTreeBuilder};
use super::kind::SyntaxKind;
use super::lexer::TokenKind;
use super::tree::tokens_with_ranges;
use super::{ParseOutput, parse_module_with_config};
use crate::metrics::lifecycle::LifecycleClass;
use crate::text::edit::ByteEdit;

/// The top-level kinds this module reparses on their own.
///
/// A *declaration whose boundaries its own first and last token fix*, and which
/// therefore parses identically as a standalone source and inside a file.
/// Anything whose parse can reach past its own span (an expression, a statement,
/// an unterminated construct, a `class` in expression position whose value the
/// enclosing declarator still owns) is not on this list and falls back.
const REPARSEABLE_TOP_LEVEL_KINDS: &[SyntaxKind] = &[
    SyntaxKind::FunctionDeclaration,
    SyntaxKind::ClassDeclaration,
    SyntaxKind::InterfaceDeclaration,
    SyntaxKind::NamespaceDeclaration,
    SyntaxKind::StructDeclaration,
    SyntaxKind::EnumDeclaration,
    SyntaxKind::AnnotationDeclaration,
];

/// Why one edit was not reparsed partially.
///
/// Every variant is a **provable** refusal, never a guess: each names a fact
/// about the edit or the previous tree that this module can check. A variant
/// this module cannot rule out is not listed, which is the conservative
/// direction — an unlisted doubt becomes a full parse.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FallbackReason {
    /// The edit's byte range does not lie inside the previous text, or its ends
    /// are inverted.
    EditOutOfBounds,
    /// The edit's byte range does not sit on UTF-8 character boundaries of the
    /// previous text.
    EditNotCharBoundary,
    /// The edit writes a character that opens or closes a brace group, a
    /// string, a template, a comment or a regular expression.
    InsertedDelimiter,
    /// The replaced range removes, or points into, a delimiter token of the
    /// item.
    TouchedDelimiter,
    /// The replaced range is not wholly inside one top-level item.
    EditNotInsideOneItem,
    /// The containing top-level item is not a declaration this module reparses
    /// on its own.
    ItemKindNotReparsable,
    /// The replaced range touches the item's first token, the introducer that
    /// fixes where the item starts.
    EditTouchesItemHead,
    /// The replaced range touches the item's last token, the closer that fixes
    /// where the item ends.
    EditTouchesItemTail,
    /// The item carried an error node or a reported error before the edit.
    ItemHasErrors,
    /// The standalone reparse did not produce exactly one node of the same kind
    /// covering the whole item text, or its outline did not match.
    ReparseShape,
    /// The standalone reparse reported a syntax error: the edited item is not
    /// clean, so its parse involves recovery.
    ReparseNotClean,
    /// The previous outline does not carry exactly one item over the reparseable
    /// item's span.
    OutlineShape,
    /// A brace-group span of the previous parse starts before the item and ends
    /// inside it, so no shift maps it.
    FoldStraddlesItem,
    /// A reported error of the previous parse crosses an end of the edit.
    ErrorStraddlesEdit,
    /// The caller had no previous parse to reparse against.
    NoPredecessor,
    /// The caller had a previous parse, but not over the text this edit was
    /// applied to.
    PredecessorTextMismatch,
}

impl FallbackReason {
    /// Every reason, in declaration order. The per-reason counter array is
    /// indexed by this list, so a new variant must be added to it.
    pub const ALL: [FallbackReason; 16] = [
        FallbackReason::EditOutOfBounds,
        FallbackReason::EditNotCharBoundary,
        FallbackReason::InsertedDelimiter,
        FallbackReason::TouchedDelimiter,
        FallbackReason::EditNotInsideOneItem,
        FallbackReason::ItemKindNotReparsable,
        FallbackReason::EditTouchesItemHead,
        FallbackReason::EditTouchesItemTail,
        FallbackReason::ItemHasErrors,
        FallbackReason::ReparseShape,
        FallbackReason::ReparseNotClean,
        FallbackReason::OutlineShape,
        FallbackReason::FoldStraddlesItem,
        FallbackReason::ErrorStraddlesEdit,
        FallbackReason::NoPredecessor,
        FallbackReason::PredecessorTextMismatch,
    ];

    /// How many reasons there are; the counter array's length.
    pub const COUNT: usize = FallbackReason::ALL.len();

    const fn index(self) -> usize {
        match self {
            FallbackReason::EditOutOfBounds => 0,
            FallbackReason::EditNotCharBoundary => 1,
            FallbackReason::InsertedDelimiter => 2,
            FallbackReason::TouchedDelimiter => 3,
            FallbackReason::EditNotInsideOneItem => 4,
            FallbackReason::ItemKindNotReparsable => 5,
            FallbackReason::EditTouchesItemHead => 6,
            FallbackReason::EditTouchesItemTail => 7,
            FallbackReason::ItemHasErrors => 8,
            FallbackReason::ReparseShape => 9,
            FallbackReason::ReparseNotClean => 10,
            FallbackReason::OutlineShape => 11,
            FallbackReason::FoldStraddlesItem => 12,
            FallbackReason::ErrorStraddlesEdit => 13,
            FallbackReason::NoPredecessor => 14,
            FallbackReason::PredecessorTextMismatch => 15,
        }
    }

    /// A stable, machine-readable name for reports and test tables.
    pub const fn name(self) -> &'static str {
        match self {
            FallbackReason::EditOutOfBounds => "edit_out_of_bounds",
            FallbackReason::EditNotCharBoundary => "edit_not_char_boundary",
            FallbackReason::InsertedDelimiter => "inserted_delimiter",
            FallbackReason::TouchedDelimiter => "touched_delimiter",
            FallbackReason::EditNotInsideOneItem => "edit_not_inside_one_item",
            FallbackReason::ItemKindNotReparsable => "item_kind_not_reparsable",
            FallbackReason::EditTouchesItemHead => "edit_touches_item_head",
            FallbackReason::EditTouchesItemTail => "edit_touches_item_tail",
            FallbackReason::ItemHasErrors => "item_has_errors",
            FallbackReason::ReparseShape => "reparse_shape",
            FallbackReason::ReparseNotClean => "reparse_not_clean",
            FallbackReason::OutlineShape => "outline_shape",
            FallbackReason::FoldStraddlesItem => "fold_straddles_item",
            FallbackReason::ErrorStraddlesEdit => "error_straddles_edit",
            FallbackReason::NoPredecessor => "no_predecessor",
            FallbackReason::PredecessorTextMismatch => "predecessor_text_mismatch",
        }
    }
}

/// How many reparses hit and how many fell back, per reason.
///
/// Interior mutability behind atomics, so the counters can be shared the way
/// the parse cache is: one instance owned by the state owner, read by every
/// snapshot and by the measurement harness.
#[derive(Debug, Default)]
pub struct IncrementalCounters {
    hits: AtomicUsize,
    fallbacks: AtomicUsize,
    by_reason: [AtomicUsize; FallbackReason::COUNT],
}

impl IncrementalCounters {
    /// Counters that have seen nothing.
    pub fn new() -> IncrementalCounters {
        IncrementalCounters::default()
    }

    /// One incremental reparse: the item was reparsed and spliced.
    pub fn record_hit(&self) {
        self.hits.fetch_add(1, Ordering::Relaxed);
    }

    /// One fallback: the whole file is parsed.
    ///
    /// Public because two reasons belong to the **caller**, not to this
    /// module: a caller with no previous parse
    /// ([`FallbackReason::NoPredecessor`]) or one whose retained text is not the
    /// text the edit was applied to
    /// ([`FallbackReason::PredecessorTextMismatch`]) cannot reach
    /// [`reparse_after_edit`] at all, and a fallback it decides is as much a
    /// fallback as one decided here.
    pub fn record_fallback(&self, reason: FallbackReason) {
        self.fallbacks.fetch_add(1, Ordering::Relaxed);
        self.by_reason[reason.index()].fetch_add(1, Ordering::Relaxed);
    }

    /// Every counter, as one value.
    pub fn stats(&self) -> ReparseStats {
        let mut by_reason = [0; FallbackReason::COUNT];
        for (reason, slot) in FallbackReason::ALL.iter().zip(&mut by_reason) {
            *slot = self.by_reason[reason.index()].load(Ordering::Relaxed);
        }
        ReparseStats {
            hits: self.hits.load(Ordering::Relaxed),
            fallbacks: self.fallbacks.load(Ordering::Relaxed),
            by_reason,
        }
    }
}

/// A snapshot of [`IncrementalCounters`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReparseStats {
    /// Reparses that reparsed one item and spliced it.
    pub hits: usize,
    /// Reparses that fell back to a whole-file parse.
    pub fallbacks: usize,
    /// Per-reason fallback counts, indexed by [`FallbackReason::index`]; read
    /// them through [`ReparseStats::fallbacks_for`].
    pub by_reason: [usize; FallbackReason::COUNT],
}

impl ReparseStats {
    /// How many fallbacks named `reason`.
    pub fn fallbacks_for(&self, reason: FallbackReason) -> usize {
        self.by_reason[reason.index()]
    }

    /// Every reason with a non-zero count, as `(name, count)` pairs, in
    /// [`FallbackReason::ALL`] order.
    pub fn reported_reasons(&self) -> Vec<(&'static str, usize)> {
        FallbackReason::ALL
            .iter()
            .map(|reason| (reason.name(), self.fallbacks_for(*reason)))
            .filter(|(_, count)| *count > 0)
            .collect()
    }
}

/// What one call decided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReparseDecision {
    /// The edit was provably inside one reparseable item; that item was
    /// reparsed and spliced, and every other subtree was reused.
    Incremental {
        /// The node kind of the item that was replaced.
        item_kind: SyntaxKind,
        /// The item's span **in the new source**.
        item_range: TextRange,
    },
    /// The edit was reparsed as a whole file.
    Fallback(FallbackReason),
}

impl ReparseDecision {
    /// Whether this decision reused the previous tree's other subtrees.
    pub const fn is_incremental(&self) -> bool {
        matches!(self, ReparseDecision::Incremental { .. })
    }

    /// Why this decision fell back, when it did.
    pub const fn fallback_reason(&self) -> Option<FallbackReason> {
        match self {
            ReparseDecision::Fallback(reason) => Some(*reason),
            ReparseDecision::Incremental { .. } => None,
        }
    }
}

/// The result of one [`reparse_after_edit`] call.
///
/// The parse is always there — an incremental decision and a fallback produce
/// the same shape of answer — so a caller never branches on the decision and a
/// bug in the incremental path cannot become a missing parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReparseOutcome {
    /// The parse of the new text.
    pub output: ParseOutput,
    /// What this call decided.
    pub decision: ReparseDecision,
}

/// Reparse `previous_text` + `edit` against `previous`, reusing every subtree
/// the edit cannot reach.
///
/// `previous` must be the parse of exactly `previous_text` and `config` must be
/// the configuration the caller would have parsed the new text with; both are
/// the caller's proof obligation, because neither can be checked from here
/// without re-parsing. When this function returns
/// [`ReparseDecision::Incremental`], `output` is the parse a whole-file parse
/// of the new text would have produced; otherwise it is exactly that whole-file
/// parse. The one exception is an edit [`plan`] refuses because it names no
/// range of `previous_text` ([`FallbackReason::EditOutOfBounds`] /
/// [`FallbackReason::EditNotCharBoundary`]): such an edit produces no new text,
/// so the fallback answer is the whole-file parse of `previous_text` itself.
/// `counters` records the decision either way.
pub fn reparse_after_edit(
    counters: &IncrementalCounters,
    previous: &ParseOutput,
    previous_text: &str,
    edit: &ByteEdit,
    config: ParseConfig,
) -> ReparseOutcome {
    let outcome = match plan(previous, previous_text, edit) {
        Ok(slot) => splice(previous, previous_text, edit, config, &slot),
        Err(reason) => Err(reason),
    };
    match outcome {
        Ok((output, item_range, item_kind)) => {
            counters.record_hit();
            ReparseOutcome {
                output,
                decision: ReparseDecision::Incremental {
                    item_kind,
                    item_range,
                },
            }
        }
        Err(reason) => {
            counters.record_fallback(reason);
            // Every reason but the two the plan answers before it can apply the
            // edit still names a text this edit produces. Those two
            // ([`FallbackReason::EditOutOfBounds`] and
            // [`FallbackReason::EditNotCharBoundary`]) say the edit is not a
            // transformation of `previous_text` at all, so the whole-file answer
            // is the parse of the text in hand rather than of a slice the text
            // does not have. The document pipeline proves predecessor-hood
            // before it calls here, so it never reaches that branch; this
            // function is public and must not panic on an edit it has already
            // refused.
            let new_text = apply_edit(previous_text, edit);
            ReparseOutcome {
                output: parse_module_with_config(
                    new_text.as_deref().unwrap_or(previous_text),
                    config,
                ),
                decision: ReparseDecision::Fallback(reason),
            }
        }
    }
}

/// Reparse the edited item, splice it into the previous tree, and shift the
/// outline, the folds and the errors around it.
///
/// `Ok(output, item_range)` means the item was reparsed on its own and the
/// result is the parse a whole-file parse of the new text would have produced;
/// `Err(reason)` means the decision's conditions all held but the standalone
/// reparse did not come back as exactly one clean node of the same kind
/// covering the whole item text — the caller then parses the whole file.
fn splice(
    previous: &ParseOutput,
    previous_text: &str,
    edit: &ByteEdit,
    config: ParseConfig,
    slot: &ItemSlot,
) -> Result<(ParseOutput, TextRange, SyntaxKind), FallbackReason> {
    let start = usize::from(edit.range.start());
    let end = usize::from(edit.range.end());
    let item_start = usize::from(slot.range.start());
    let item_end = usize::from(slot.range.end());

    // The item's own text under the edit: the unchanged head, the edit, the
    // unchanged tail. Slicing it here is what makes this a reparse of *this*
    // item rather than of a file-shaped approximation of it.
    let mut item_text = String::with_capacity(item_end - item_start + edit.inserted.len());
    item_text.push_str(&previous_text[item_start..start]);
    item_text.push_str(&edit.inserted);
    item_text.push_str(&previous_text[end..item_end]);

    let reparsed = parse_module_with_config(&item_text, config);
    let node = standalone_item_node(&reparsed, &item_text, slot.kind)?;
    let mut item_outline = reparsed.module.items.clone();
    let outline = match item_outline.len() {
        1 => item_outline.remove(0),
        _ => return Err(FallbackReason::ReparseShape),
    };
    let mut outline = outline;
    outline.translate_ranges(item_start as isize);

    // The root's children with the item's slot replaced. Every other reference
    // is the *same* stored value the previous tree held — an arena slot id, not
    // a copy — so this is the structural sharing the green tree makes possible
    // and nothing else.
    let GreenElement::Node(previous_item) = previous.green.children().at(slot.child_index) else {
        return Err(FallbackReason::EditNotInsideOneItem);
    };
    if previous_item.kind() != slot.kind {
        return Err(FallbackReason::ReparseShape);
    }
    // The new tree is the previous tree's arena list with **one arena rebuilt
    // in place**: the arena that held the previous root and the item being
    // replaced. Nothing in the new tree names that arena any more — its root was
    // the tree's root and its item is the slot rewritten below — so reusing its
    // id keeps a long edit chain at two arenas instead of retaining one dead
    // arena per edit ( on: appending made the live set grow with
    // every hit). The rebuilt arena holds the reparsed item's subtree (copied,
    // because it comes from a different tree), the new root, and the root's
    // child list with the item's slot re-pointed. Every other edge still names
    // the previous tree's slot, which is the same node by construction — no
    // subtree is copied and no child array is allocated.
    //
    // The reuse is only sound while that arena is named by the one slot being
    // replaced; the two guards below prove it for the trees this function
    // builds (a whole-file parse keeps everything in arena 0, and every splice
    // makes the last-built arena the root's and the edited item's).
    let reusable_arena = previous_item.arena_index();
    let reuse = reusable_arena != 0
        && reusable_arena == previous.green.arena_index()
        && previous
            .green
            .child_refs()
            .iter()
            .filter(|child| child.arena() == reusable_arena)
            .count()
            == 1;
    let mut builder = if reuse {
        GreenTreeBuilder::replacing(&previous.green, reusable_arena)
    } else {
        // The append path releases whatever the new root cannot reach. It may
        // do so because a splice builds on a tree whose arena graph satisfies
        // "only a root's edges cross an arena" — the property the release
        // needs, and one that `with_children` (a public constructor) does not
        // promise.
        GreenTreeBuilder::based_on(Some(&previous.green)).releasing()
    };
    let imported = builder.import(&node);
    let mut children: Vec<GreenChild> = previous.green.child_refs().to_vec();
    children[slot.child_index] = imported;
    let root = builder.node(SyntaxKind::SourceFile, children);
    let green = builder.finish(root);

    let new_item_range = TextRange::new(
        slot.range.start(),
        TextSize::from(offset_u32(item_start + item_text.len())),
    );
    let delta = edit.delta();
    // The lossless invariant, re-checked on the spliced tree rather than
    // assumed: a splice that did not reproduce the edited text would be a
    // wrong answer whatever its shape, and the length is the cheapest fact that
    // catches it.
    if green.text_len() != new_source_length(previous_text, edit) {
        return Err(FallbackReason::ReparseShape);
    }

    let mut items = previous.module.items.clone();
    items[slot.outline_index] = outline;
    for (index, item) in items.iter_mut().enumerate() {
        if index != slot.outline_index && starts_after(&item.range, &edit.range) {
            item.translate_ranges(delta);
        }
    }
    let folds = shifted_folds(&previous.module.folds, slot, edit, &reparsed, item_start)?;
    let dynamic_imports = merged_dynamic_imports(
        &previous.module.dynamic_imports,
        slot,
        edit,
        &reparsed,
        item_start,
    );
    let errors = shifted_errors(&previous.errors, edit)?;

    Ok((
        ParseOutput::new(
            green,
            Module {
                items,
                folds,
                dynamic_imports,
            },
            errors,
        )
        .attach(LifecycleClass::ParseOutput.track()),
        new_item_range,
        slot.kind,
    ))
}

/// The previous parse's dynamic-import records after the edit:
/// the replaced item's own records come from the standalone reparse, a record
/// that starts after the edit shifts, every other record stays untouched.
///
/// No straddling check is needed here, unlike [`shifted_folds`]: a record is
/// one contiguous `import(…)` expression, and in a clean parse — which the
/// decision proves — one expression never spans two sibling top-level
/// children, so every previous record lies wholly inside the item, wholly
/// before it, or wholly after the edit. The merge then matches the full parse
/// of the edited text exactly, which is the invariant.
fn merged_dynamic_imports(
    previous: &[DynamicImport],
    slot: &ItemSlot,
    edit: &ByteEdit,
    reparsed: &ParseOutput,
    item_start: usize,
) -> Vec<DynamicImport> {
    let mut merged: Vec<DynamicImport> = previous
        .iter()
        .filter(|record| !contains(&slot.range, record.range))
        .map(|record| {
            if starts_after(&record.range, &edit.range) {
                DynamicImport {
                    range: shift_range(record.range, edit.delta()),
                    specifier: record
                        .specifier
                        .as_ref()
                        .map(|specifier| DynamicImportSpecifier {
                            text: specifier.text.clone(),
                            range: shift_range(specifier.range, edit.delta()),
                        }),
                }
            } else {
                record.clone()
            }
        })
        .collect();
    merged.extend(reparsed.module.dynamic_imports.iter().map(|record| {
        DynamicImport {
            range: to_file_range(record.range, item_start),
            specifier: record
                .specifier
                .as_ref()
                .map(|specifier| DynamicImportSpecifier {
                    text: specifier.text.clone(),
                    range: to_file_range(specifier.range, item_start),
                }),
        }
    }));
    // The before/after halves keep the source order the previous parse
    // recorded, and the reparse's own records sit between them, so one sort
    // restores "in source order" for the merged outline.
    merged.sort_by_key(|record| (record.range.start(), record.range.end()));
    merged
}

/// One range of the standalone item parse lifted to file coordinates.
fn to_file_range(range: TextRange, item_start: usize) -> TextRange {
    TextRange::new(
        TextSize::from(offset_u32(item_start + usize::from(range.start()))),
        TextSize::from(offset_u32(item_start + usize::from(range.end()))),
    )
}

/// The one node a standalone item parse must be: exactly one child of the
/// previous item's kind, covering the whole item text, with no error node
/// anywhere inside it and no syntax error reported.
fn standalone_item_node(
    reparsed: &ParseOutput,
    item_text: &str,
    kind: SyntaxKind,
) -> Result<GreenNode, FallbackReason> {
    if reparsed.green.kind() != SyntaxKind::SourceFile
        || reparsed.green.text_len() != TextSize::from(offset_u32(item_text.len()))
        || !reparsed.errors.is_empty()
    {
        return Err(FallbackReason::ReparseNotClean);
    }
    let mut children = reparsed.green.children().into_iter();
    let child = children.next().ok_or(FallbackReason::ReparseShape)?;
    if children.next().is_some() {
        return Err(FallbackReason::ReparseShape);
    }
    let GreenElement::Node(node) = child else {
        return Err(FallbackReason::ReparseShape);
    };
    if node.kind() != kind || node.contains_node(SyntaxKind::Error) {
        return Err(FallbackReason::ReparseShape);
    }
    Ok(node.clone())
}

/// The previous parse's brace-group spans after the edit: the ones before the
/// item unchanged, the item's own taken from the standalone reparse, and the
/// ones after it shifted. A span that starts before the item and ends inside it
/// belongs to neither half and is refused.
fn shifted_folds(
    folds: &[TextRange],
    slot: &ItemSlot,
    edit: &ByteEdit,
    reparsed: &ParseOutput,
    item_start: usize,
) -> Result<Vec<TextRange>, FallbackReason> {
    let mut shifted = Vec::with_capacity(folds.len() + reparsed.module.folds.len());
    for range in folds {
        if range.end() <= slot.range.start() {
            // Wholly before the item: the edit is after it, nothing moves.
            shifted.push(*range);
        } else if range.start() >= slot.range.end() {
            // Wholly after the item: the edit is before it, everything moves.
            shifted.push(shift_range(*range, edit.delta()));
        } else if range.start() >= slot.range.start() && range.end() <= slot.range.end() {
            // Wholly inside the item: the standalone reparse's own folds
            // replace it, and this pass only keeps the before/after halves.
            continue;
        } else {
            return Err(FallbackReason::FoldStraddlesItem);
        }
    }
    let mut inner = reparsed
        .module
        .folds
        .iter()
        .map(|range| {
            TextRange::new(
                TextSize::from(offset_u32(item_start + usize::from(range.start()))),
                TextSize::from(offset_u32(item_start + usize::from(range.end()))),
            )
        })
        .collect::<Vec<_>>();
    inner.sort_by_key(|range| (range.start(), range.end()));
    shifted.extend(inner);
    // `folds` was sorted before the edit and the two kept halves keep that
    // order, so the concatenation is sorted too; the final sort keeps that
    // true even if a future caller hands over an unsorted list.
    shifted.sort_by_key(|range| (range.start(), range.end()));
    Ok(shifted)
}

/// The previous parse's errors after the edit.
///
/// A hit implies the edited item carried no error at all (the decision checks
/// that), so every remaining error lies wholly outside the edit: before it
/// unchanged, after it shifted. A straddling error is refused rather than
/// guessed at.
fn shifted_errors(
    errors: &[SyntaxError],
    edit: &ByteEdit,
) -> Result<Vec<SyntaxError>, FallbackReason> {
    let mut shifted = Vec::with_capacity(errors.len());
    for error in errors {
        if ends_before_or_at(&error.range, edit.range.start()) {
            shifted.push(error.clone());
        } else if starts_after(&error.range, &edit.range) {
            shifted.push(shifted_error(error, edit.delta()));
        } else {
            return Err(FallbackReason::ErrorStraddlesEdit);
        }
    }
    Ok(shifted)
}

/// The one top-level item `edit` lies inside, checked against every condition
/// of the [decision](self#what-the-decision-proves).
fn plan(
    previous: &ParseOutput,
    previous_text: &str,
    edit: &ByteEdit,
) -> Result<ItemSlot, FallbackReason> {
    let start = usize::from(edit.range.start());
    let end = usize::from(edit.range.end());
    if start > end || end > previous_text.len() {
        return Err(FallbackReason::EditOutOfBounds);
    }
    if !previous_text.is_char_boundary(start) || !previous_text.is_char_boundary(end) {
        return Err(FallbackReason::EditNotCharBoundary);
    }
    if edit.inserted.chars().any(is_delimiter_character) {
        return Err(FallbackReason::InsertedDelimiter);
    }

    // Arena ids are 16-bit, and a slot is a position in the tree's list even
    // when its storage was released. `finish` keeps that list at the reachable
    // set (plus one released slot), so this bound is a backstop for a
    // pathological tree rather than the edit-chain guarantee: running out falls
    // back to a whole-file parse instead of overflowing an id.
    if previous.green.arena_count() >= usize::from(u16::MAX) {
        return Err(FallbackReason::ReparseShape);
    }
    let slot = locate(previous, start, end)?;
    if !REPARSEABLE_TOP_LEVEL_KINDS.contains(&slot.kind) {
        return Err(FallbackReason::ItemKindNotReparsable);
    }
    if start < usize::from(slot.first_token.end()) {
        return Err(FallbackReason::EditTouchesItemHead);
    }
    if end > usize::from(slot.last_token.start()) {
        return Err(FallbackReason::EditTouchesItemTail);
    }
    if touches_delimiter(&previous.green, &slot, start, end) {
        return Err(FallbackReason::TouchedDelimiter);
    }
    let GreenElement::Node(node) = previous.green.children().at(slot.child_index) else {
        return Err(FallbackReason::EditNotInsideOneItem);
    };
    if node.contains_node(SyntaxKind::Error)
        || previous
            .errors
            .iter()
            .any(|error| contains(&slot.range, error.range))
    {
        return Err(FallbackReason::ItemHasErrors);
    }
    if !outline_covers(previous, &slot) {
        return Err(FallbackReason::OutlineShape);
    }
    Ok(slot)
}

/// The single top-level item `edit` lies inside, or the reason there is none.
///
/// Top-level items are siblings, so their spans are disjoint and at most one
/// can contain the edit. A deletion that runs from one item into the next
/// contains neither, which is the same refusal as an edit in inter-item trivia.
fn locate(previous: &ParseOutput, start: usize, end: usize) -> Result<ItemSlot, FallbackReason> {
    let mut offset = 0usize;
    for (child_index, child) in previous.green.children().into_iter().enumerate() {
        let length = usize::from(child.text_len());
        let range = TextRange::new(
            TextSize::from(offset_u32(offset)),
            TextSize::from(offset_u32(offset + length)),
        );
        offset += length;
        let GreenElement::Node(node) = child else {
            continue;
        };
        if usize::from(range.start()) > start || end > usize::from(range.end()) {
            continue;
        }
        let tokens = tokens_with_ranges(&node, range.start());
        // The head and the tail are the **significant** tokens, so the check
        // names the introducer and the closer whatever trivia the parser chose
        // to attach around them. Today this parser attaches leading and
        // trailing trivia to the root, which makes the two the same range; the
        // rule does not lean on that, because a trivia attachment that moved
        // into the node would otherwise silently widen what the edit may touch.
        let mut significant = tokens
            .iter()
            .filter(|(token, _)| !token.kind().is_trivia())
            .map(|(_, range)| *range);
        let (Some(first_range), Some(last_range)) = (significant.next(), significant.next_back())
        else {
            return Err(FallbackReason::EditNotInsideOneItem);
        };
        let Some(outline_index) = previous
            .module
            .items
            .iter()
            .position(|item| item.range == range)
        else {
            return Err(FallbackReason::OutlineShape);
        };
        return Ok(ItemSlot {
            child_index,
            range,
            kind: node.kind(),
            first_token: first_range,
            last_token: last_range,
            outline_index,
        });
    }
    Err(FallbackReason::EditNotInsideOneItem)
}

/// Whether exactly one outline item spans `slot`, and no other item touches it.
fn outline_covers(previous: &ParseOutput, slot: &ItemSlot) -> bool {
    previous
        .module
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| contains(&slot.range, item.range))
        .map(|(index, _)| index)
        .eq(std::iter::once(slot.outline_index))
}

/// Whether the replaced range removes, or (for a pure insertion) points into,
/// a delimiter token of the item.
fn touches_delimiter(root: &GreenNode, slot: &ItemSlot, start: usize, end: usize) -> bool {
    let GreenElement::Node(node) = root.children().at(slot.child_index) else {
        return true;
    };
    let insertion = start == end;
    tokens_with_ranges(&node, slot.range.start())
        .into_iter()
        .any(|(token, range)| {
            if !is_delimiter_token(token.kind()) {
                return false;
            }
            let token_start = usize::from(range.start());
            let token_end = usize::from(range.end());
            if insertion {
                token_start <= start && start <= token_end
            } else {
                token_start < end && start < token_end
            }
        })
}

/// `previous_text` with `edit` applied: the whole-file answer on the fallback
/// path, so the caller never branches into two different parsers.
///
/// `None` when `edit` names no range of `previous_text` — it is out of bounds,
/// inverted, or off a character boundary — which is exactly what
/// [`plan`] refuses with [`FallbackReason::EditOutOfBounds`] or
/// [`FallbackReason::EditNotCharBoundary`]. Such an edit states no
/// transformation of `previous_text`, so there is no new text to build and the
/// caller must answer with the text it holds instead of slicing by bytes the
/// text does not have.
fn apply_edit(previous_text: &str, edit: &ByteEdit) -> Option<String> {
    let start = usize::from(edit.range.start());
    let end = usize::from(edit.range.end());
    if start > end {
        return None;
    }
    let head = previous_text.get(..start)?;
    let tail = previous_text.get(end..)?;
    let mut text = String::with_capacity(head.len() + edit.inserted.len() + tail.len());
    text.push_str(head);
    text.push_str(&edit.inserted);
    text.push_str(tail);
    Some(text)
}

/// One byte offset as the `u32` this crate's [`TextSize`] holds.
///
/// Every text this crate parses is bounded by
/// [`MAX_INPUT_FILE_BYTES`](crate::base_db::MAX_INPUT_FILE_BYTES), so the
/// conversion is exact and the `expect` cannot fire for text the crate holds.
fn offset_u32(offset: usize) -> u32 {
    u32::try_from(offset).expect("text this crate parses is bounded by the input limit")
}

/// `outer` wholly contains `inner`.
fn contains(outer: &TextRange, inner: TextRange) -> bool {
    outer.start() <= inner.start() && inner.end() <= outer.end()
}

/// `range` ends at or before `position`: the text after it moved by the edit,
/// the text before it did not.
fn ends_before_or_at(range: &TextRange, position: TextSize) -> bool {
    range.end() <= position
}

/// `range` starts at or after `range_of_edit`: the text after it moved by the
/// edit's delta.
fn starts_after(range: &TextRange, range_of_edit: &TextRange) -> bool {
    range.start() >= range_of_edit.end()
}

/// One range moved by `delta`, rebuilt from its own length so a move can never
/// silently resize it.
fn shift_range(range: TextRange, delta: isize) -> TextRange {
    let start = usize::from(range.start());
    let length = usize::from(range.len());
    let moved = isize::try_from(start).expect("a range start fits in isize") + delta;
    let moved = usize::try_from(moved).expect("a moved range start stays a usize offset");
    TextRange::new(
        TextSize::from(offset_u32(moved)),
        TextSize::from(offset_u32(moved + length)),
    )
}

/// One error moved by `delta`, keeping its kind and message.
fn shifted_error(error: &SyntaxError, delta: isize) -> SyntaxError {
    SyntaxError {
        range: shift_range(error.range, delta),
        kind: error.kind,
        message: error.message.clone(),
    }
}

/// The length the edited source has, computed from the lengths alone.
fn new_source_length(previous_text: &str, edit: &ByteEdit) -> TextSize {
    let start = usize::from(edit.range.start());
    let end = usize::from(edit.range.end());
    TextSize::from(offset_u32(
        previous_text.len() + edit.inserted.len() - (end - start),
    ))
}

/// The characters an incremental edit may not write.
///
/// `{`, `}`, a quote, a backtick, `/` and `\` are exactly the bytes that open
/// or close a brace group, a string, a template interpolation, a comment or a
/// regular-expression literal. `/` is refused even for division, because the
/// same byte opens all three of a line comment, a block comment and a regex
/// literal and this lexer decides which from the preceding token — which is
/// exactly the context a partial reparse cannot reconstruct.
fn is_delimiter_character(character: char) -> bool {
    matches!(character, '{' | '}' | '"' | '\'' | '`' | '/' | '\\')
}

/// The tokens an incremental edit may not remove or point into.
///
/// `/` and `/=` are here as *ordinary* tokens because deleting a space beside
/// one can join it with a neighbouring `/` into a comment, or drop the `/` that
/// turned a `/=` into an `=`. The rest are the brace/string/template/comment/
/// regex tokens the rule names outright.
fn is_delimiter_token(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        SyntaxKind::Token(TokenKind::LBrace)
            | SyntaxKind::Token(TokenKind::RBrace)
            | SyntaxKind::Token(TokenKind::String)
            | SyntaxKind::Token(TokenKind::Regex)
            | SyntaxKind::Token(TokenKind::Template)
            | SyntaxKind::Token(TokenKind::TemplateHead)
            | SyntaxKind::Token(TokenKind::TemplateMiddle)
            | SyntaxKind::Token(TokenKind::TemplateTail)
            | SyntaxKind::Token(TokenKind::Slash)
            | SyntaxKind::Token(TokenKind::SlashEq)
            | SyntaxKind::LineComment
            | SyntaxKind::BlockComment
            | SyntaxKind::Shebang
    )
}

/// The one top-level item an edit may replace, located in the previous tree.
struct ItemSlot {
    /// Index of the item among the root's children.
    child_index: usize,
    /// The item's span in the previous source.
    range: TextRange,
    /// The item's node kind.
    kind: SyntaxKind,
    /// The item's first **significant** token span, in the previous source:
    /// the introducer (`function`, `class`, `@`, …) that fixes where the item
    /// starts.
    first_token: TextRange,
    /// The item's last **significant** token span, in the previous source: the
    /// closing `}` that fixes where the item ends.
    last_token: TextRange,
    /// Index of the item's outline entry in [`super::ast::Module::items`].
    outline_index: usize,
}

impl ItemSlot {
    /// The item's span after `edit` grew or shrank the text at or after its
    /// start: the same start, the same length adjusted by the edit's delta.
    fn new_range(&self, edit: &ByteEdit) -> TextRange {
        let end = isize::try_from(usize::from(self.range.end()))
            .expect("a text range end fits in isize")
            + edit.delta();
        TextRange::new(
            self.range.start(),
            TextSize::from(offset_u32(
                usize::try_from(end).expect("a moved range end stays a usize offset"),
            )),
        )
    }
}

impl ReparseDecision {
    /// Decide whether `edit` over `previous_text`/`previous` is a provably
    /// single-item edit, and which item it may replace.
    ///
    /// This is the **named** decision the whole module defers to: the splice
    /// path runs exactly these conditions through [`plan`], and a caller that
    /// wants to know what would happen — a measurement harness, a test — asks
    /// here instead of reading the conditions off the counters.
    pub fn decide(previous: &ParseOutput, previous_text: &str, edit: &ByteEdit) -> ReparseDecision {
        match plan(previous, previous_text, edit) {
            Ok(slot) => ReparseDecision::Incremental {
                item_kind: slot.kind,
                item_range: slot.new_range(edit),
            },
            Err(reason) => ReparseDecision::Fallback(reason),
        }
    }
}
