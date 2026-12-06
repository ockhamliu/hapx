//! Declaration identity and the semantics facade's handles.
//!
//! Three values describe "which declaration":
//!
//! * [`DefSite`] — the generation-scoped, **source-map** identity: the file and
//!   the declaration's own name token. Two answers with equal sites name the
//!   same declaration of the same frozen inputs; nothing else may be used as a
//!   key for "same declaration" inside one generation.
//! * [`DefPath`] — the declaration's position in the file's declaration tree.
//!   It is the cross-revision shape of the same declaration (an edit that moves
//!   a body without adding a declaration keeps it). It is **not** what the
//!   member query walks: members are answered by the declaration-driven surface
//!   and identified by their own [`DefSite`] (architecture §32). In this slice
//!   `DefPath` is the **outline** path (top-level item, then its `members`
//!   index), registered as `R-429-S1-DEFPATH-TYPED-VIEW` in architecture §30
//!   rather than forced onto the typed views before their isomorphism is proven.
//! * `DefId` — the facade's handle identity: a file plus a [`DefPath`].
//!
//! [`DeclarationSite`](crate::analysis::imports::catalog::DeclarationSite) is
//! the **persistent** spelling of a declaration (path plus name range), used by
//! the on-disk index; the facade re-exports it so consumers see the one catalog
//! type instead of inventing a third. It is not [`DefSite`]: it
//! outlives a snapshot and therefore cannot name a [`FileId`]. The SDK facts'
//! `DeclIdentity` is a third, deliberately separate key (a cross-project SDK
//! annotation key); see architecture §30 for why the two axes are never merged.
//!
//! [`Absent`] is an **answer**, not an error: a query returns what the model
//! can prove, and "I cannot prove a unique declaration here" is a value a
//! consumer can branch on. The reason codes are a closed set so evidence can be
//! counted per reason instead of parsed from prose.

use std::sync::Arc;

use crate::analysis::version::ModelVersion;
use crate::base_db::FileId;
use crate::syntax::ItemKind;
use crate::text::TextRange;

/// A declaration's generation-scoped identity: its file and its own name token.
///
/// The range is the **declaration's** token, not a group identity: a `var`
/// merged into an earlier declaration and every function of an overload group
/// each keep the site of the token they spell. Grouping is a separate question
/// ([`DeclarationSet`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct DefSite {
    /// The file the declaration lives in, as this snapshot's table names it.
    pub file: FileId,
    /// The declaration's own name token.
    pub name_range: TextRange,
}

impl PartialOrd for DefSite {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DefSite {
    /// Hand-written because [`TextRange`] has no `Ord`; the order is
    /// `(file, start, end)`, the same key the import catalog's persistent site
    /// uses for its path spelling.
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.file
            .cmp(&other.file)
            .then_with(|| {
                u32::from(self.name_range.start()).cmp(&u32::from(other.name_range.start()))
            })
            .then_with(|| u32::from(self.name_range.end()).cmp(&u32::from(other.name_range.end())))
    }
}

/// A declaration's position in its file's declaration tree.
///
/// Segment 0 is the declaration's index in the file's top-level outline item
/// list; each further segment is the index into the parent item's `members`.
/// Empty paths do not exist: a declaration always has at least a top-level
/// owner.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DefPath(Box<[u32]>);

impl DefPath {
    /// The path these segments name.
    pub(crate) fn from_segments(segments: Vec<u32>) -> DefPath {
        DefPath(segments.into_boxed_slice())
    }

    /// The path's segments, root first.
    pub fn segments(&self) -> &[u32] {
        &self.0
    }
}

/// The facade's handle identity: which file, and where in that file's
/// declaration tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DefId {
    /// The declaration's file.
    pub file: FileId,
    /// The declaration's position in that file's declaration tree.
    pub path: DefPath,
}

/// One declaration the facade can answer for.
///
/// The handle holds no syntax tree: everything is re-read from the snapshot by
/// [`DefSite`]/[`DefId`], so a handle cannot pin a file's text alive.
#[derive(Clone, PartialEq, Eq)]
pub struct Def {
    id: DefId,
    site: DefSite,
    kind: ItemKind,
    version: ModelVersion,
}

impl Def {
    /// The handle this declaration is addressable by.
    pub(crate) fn new(id: DefId, site: DefSite, kind: ItemKind, version: ModelVersion) -> Def {
        Def {
            id,
            site,
            kind,
            version,
        }
    }

    /// The declaration's source-map identity.
    pub fn site(&self) -> DefSite {
        self.site
    }

    /// The declaration's outline kind.
    pub fn kind(&self) -> ItemKind {
        self.kind
    }

    /// The model version this handle was minted under.
    pub fn version(&self) -> ModelVersion {
        self.version
    }
}

impl core::fmt::Debug for Def {
    /// The fields are private (a handle is opaque to consumers), so the debug
    /// form is the one place they are all read together.
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("Def")
            .field("file", &self.id.file)
            .field("path", &self.id.path.segments())
            .field("site", &self.site)
            .field("kind", &self.kind)
            .field("version", &self.version)
            .finish()
    }
}

/// What a cursor-to-definition query can prove.
///
/// The three answers are not "success or error": [`Absent`] is the third
/// answer, and a consumer maps it to its own surface (definition answers no
/// location, rename refuses) instead of guessing a nearest candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeclarationSet {
    /// Exactly one declaration answers.
    One(Def),
    /// One binding whose declaration group has several declarations (an
    /// overload group or a merged `var` group). Members are in source order.
    Merged(Arc<[Def]>),
    /// The model cannot answer, with the reason.
    Absent(Absent),
}

/// Why a declaration query has no answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Absent {
    /// The position is not on a declaration or use identifier.
    NotAnIdentifier,
    /// Nothing in the lookup path binds the name.
    NoBinding,
    /// The model is incomplete for this question; the reason is one of the
    /// `PARTIAL_*` codes below.
    Partial(&'static str),
    /// The name is bound, but its type is not known to this model.
    UnknownType,
    /// A handle from a different [`ModelVersion`] was asked of this facade.
    Stale,
}

/// The parse the snapshot's query entry point could not serve for the queried
/// file.
pub const PARTIAL_PARSE_UNAVAILABLE: &str = "parse-unavailable";
/// The site is an import binding. The binder knows the binding, but the
/// declaration tree this slice paths over holds clauses, not bindings; the
/// import's **exported** declaration is a cross-file question (S4).
pub const PARTIAL_IMPORT_BINDING: &str = "import-binding";
/// The site is a typed signature slot (a parameter or type parameter). The
/// outline item tree does not hold signature slots, so this slice can name the
/// token but not path it; see §30's `R-429-S1-SIGNATURE-SLOT` for the typed
/// signature view that would.
pub const PARTIAL_SIGNATURE_SLOT: &str = "signature-slot";

/// A member query could not prove the full member list, so an absent member
/// name is not an answer.
pub const PARTIAL_MEMBER_SURFACE: &str = "member-surface-incomplete";
/// The declaration a site names could not be located in the declaration-driven
/// surface (a site the outline records but the surface's own declaration walk
/// does not, or one from a file this snapshot no longer holds).
pub const PARTIAL_UNLOCATED_DECLARATION: &str = "unlocated-declaration";
