//! The ambient surface model: the declaration records, the discovery
//! observation and the internal scan data. Pure data; no view, no module graph.

use std::path::PathBuf;

use crate::text::TextRange;

/// Upper bound on the ambient declaration files one model scans.
///
/// The bound is on the *scan*, not on the ambient surface: the candidate set is
/// already the SDK's ambient areas read one level deep, and a real SDK's whole
/// ambient area is far below this (124 files for HarmonyOS 26.0.0, measured
/// 2026-09-26), so the cap is a pathological-input safety bound and not a
/// behavioural limit. A model that hits it records
/// [`AmbientDiscovery::truncated`] and every consumer sees an explicitly
/// incomplete surface instead of a short one.
pub const MAX_AMBIENT_SCAN_FILES: usize = 512;

/// Upper bound on the distinct names one ambient surface indexes.
///
/// The real surface is far below it (1878 top-level names for HarmonyOS
/// 26.0.0, before nested members), so the cap is a pathological-input safety
/// bound for a declaration tree whose nested bodies would otherwise index
/// unboundedly. A model that hits it records
/// [`AmbientDiscovery::declarations_truncated`] and the surface is incomplete.
pub const MAX_AMBIENT_DECLARATIONS: usize = 65_536;

/// Upper bound on the re-export fixpoint passes one ambient scan runs.
///
/// A re-export chain is followed by iterating the recorded export tables to a
/// fixpoint rather than by recursive descent, so a cycle (`a` re-exports `b`
/// re-exports `a`) terminates by construction. The number of passes needed is
/// the longest chain, and a real ambient barrel tree is a handful of hops. A
/// scan still changing at the cap records
/// [`AmbientDiscovery::reexport_truncated`] instead of pretending to converge.
pub const MAX_AMBIENT_REEXPORT_PASSES: usize = 64;

/// Upper bound on the edge resolutions one ambient scan spends, across every
/// pass. This is the analogue of the module graph's
/// `MAX_EXPORT_CHAIN_FRAMES` work bound: the pass cap does not bound the work,
/// because a reconvergent barrel fan-out reaches one file by many routes. A
/// scan past the bound stops and records
/// [`AmbientDiscovery::reexport_truncated`].
pub const MAX_AMBIENT_REEXPORT_FRAMES: usize = 8_192;

/// Upper bound on the same-file `extends` expansion rounds one scan runs.
///
/// A round copies one generation's members under each derived type, so a chain
/// declared in source order converges in one or two rounds while a chain
/// declared in reverse order needs one round per edge. The real ArkUI attribute
/// chain is one or two edges; a declaration graph still growing at this bound
/// records [`AmbientDiscovery::heritage_truncated`] rather than silently
/// dropping the members beyond it.
pub const MAX_AMBIENT_HERITAGE_DEPTH: usize = 8;

/// One top-level declaration keyword form whose next identifier names a
/// declaration. `abstract` is absent because it is a modifier
/// (`declare abstract class Foo` is found through `class`); `declare`, `export`
/// and `default` are modifiers the walk simply steps over.
pub(super) const DECL_KEYWORDS: &[&str] = &[
    "const",
    "let",
    "var",
    "function",
    "class",
    "interface",
    "namespace",
    "module",
    "type",
    "enum",
];

/// The declaration keywords whose body is a **container**: its members are
/// reachable under the container's own name (`Ns.Member`, `Type.member`).
pub(super) const CONTAINER_KEYWORDS: &[&str] = &["namespace", "module", "class", "interface"];

/// Words that are never a class/interface member name: modifiers, `constructor`
/// and the type operators that appear in a member's header.
pub(super) const MEMBER_STOPWORDS: &[&str] = &[
    "public",
    "private",
    "protected",
    "static",
    "readonly",
    "abstract",
    "async",
    "declare",
    "override",
    "constructor",
    "new",
    "typeof",
    "extends",
    "implements",
    "keyof",
    "infer",
    "asserts",
    "is",
    "in",
    "out",
];

/// Upper bound on the `extends` base names one declaration file contributes to
/// the bootstrap plan's heritage closure.
///
/// Real declaration files name a handful of bases apiece (the largest measured
/// HarmonyOS 26.0.0 file stays far below this), so the cap is a
/// pathological-input safety bound. A file that hits it records
/// [`AmbientDiscovery::heritage_truncated`] instead of silently contributing a
/// short reference list.
pub const MAX_AMBIENT_HERITAGE_REFERENCES: usize = 4_096;

/// Upper bound on the **type-name candidates** one declaration file
/// contributes to the bootstrap plan's alias closure.
///
/// A declaration file writes type names in its member signatures, its heritage
/// clauses and its `type` alias right-hand sides; the scan records the
/// capitalized dotted names among them (the same lexical candidate rule the
/// project-side scan uses, [`crate::resolution::bootstrap::ambient_candidate_names`])
/// and the plan keeps only those the index declares as `type` aliases. The
/// largest measured real declaration file (`component/common.d.ts`, 17k lines)
/// writes about 1.5k distinct capitalized identifiers with its comments
/// included, so this is a pathological-input safety bound, not a behavioural
/// limit. A file that hits it records
/// [`AmbientDiscovery::references_truncated`] rather than silently contributing
/// a short list.
pub const MAX_AMBIENT_TYPE_REFERENCES: usize = 4_096;

/// One name the ambient surface declares, with the span of its name token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AmbientDeclaration {
    pub name: String,
    /// The name token's span in the declaring file — the span
    /// [`crate::analysis::scope::canonical_identity`] canonicalizes a merged
    /// group from.
    pub range: TextRange,
    /// The declaration keyword this site came from (`interface`, `function`,
    /// `namespace`, …), or `member` for a container member. Two same-name
    /// declarations **of different kinds** in one file are both kept — the
    /// `function Util` / `namespace Util` merge — while a repeated declaration
    /// of the same kind keeps its first site.
    pub kind: String,
}

/// How completely one model observed the SDK's ambient declaration surface.
///
/// Every field is an observation, not a guess: `candidates` is the recorded
/// ambient file list, `scanned` counts the candidates whose text was read and
/// scanned, `unreadable` and `unlistable` name the two ways a candidate can
/// escape the scan, and the `*_truncated` flags record the budgets.
/// `is_complete` is the one derived claim.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AmbientDiscovery {
    /// Ambient declaration files the model recorded.
    pub candidates: usize,
    /// Candidate files whose text the scan read.
    pub scanned: usize,
    /// Candidate files whose text the view could not answer.
    pub unreadable: Vec<PathBuf>,
    /// Ambient area directories the model could not list, so no candidate below
    /// them was ever recorded.
    pub unlistable: Vec<PathBuf>,
    /// Candidate files whose text lexed with at least one error.
    ///
    /// A malformed declaration file still contributes the names the lexer *did*
    /// read, because dropping a whole file's usable declarations would be its
    /// own dishonesty. What it cannot do is prove the *absence* of the rest, so
    /// the file is recorded here and the surface is incomplete.
    pub corrupt: Vec<PathBuf>,
    /// Valid escaped identifier spellings whose canonical names this lexical
    /// index does not decode. Their presence makes a negative name lookup
    /// unproven, including escaped contextual keywords in global augmentations.
    pub unmodelled_identifiers: Vec<PathBuf>,
    /// [`MAX_AMBIENT_SCAN_FILES`] cut the candidate list short.
    pub truncated: bool,
    /// [`MAX_AMBIENT_REEXPORT_PASSES`] or [`MAX_AMBIENT_REEXPORT_FRAMES`] cut
    /// the re-export walk short, so a re-exported name may be missing.
    pub reexport_truncated: bool,
    /// [`MAX_AMBIENT_DECLARATIONS`] cut the indexed name set short.
    pub declarations_truncated: bool,
    /// [`MAX_AMBIENT_HERITAGE_DEPTH`] cut the same-file member expansion short,
    /// so an inherited member may be missing.
    pub heritage_truncated: bool,
    /// [`MAX_AMBIENT_TYPE_REFERENCES`] cut a file's type-name candidate list
    /// short, so the bootstrap plan's alias closure may be missing a file.
    pub references_truncated: bool,
}

impl AmbientDiscovery {
    /// Whether a name the index does not hold is **positively absent** from the
    /// SDK's ambient surface.
    ///
    /// Every way of losing a declaration must be absent: no budget cut of any
    /// of the four bounds, no unlistable area, no unreadable file, and every
    /// recorded candidate actually scanned.
    pub const fn is_complete(&self) -> bool {
        !self.truncated
            && !self.reexport_truncated
            && !self.declarations_truncated
            && !self.heritage_truncated
            && !self.references_truncated
            && self.unlistable.is_empty()
            && self.unreadable.is_empty()
            && self.corrupt.is_empty()
            && self.unmodelled_identifiers.is_empty()
            && self.scanned == self.candidates
    }
}

/// One ambient candidate file as this scan read it: the names it declares
/// locally, the re-export edges of its export table, and its fallthrough
/// `export * from` specifiers.
pub(super) struct ScannedFile {
    pub(super) path: PathBuf,
    pub(super) surface: AmbientSurface,
}

/// What one declaration file's text contributes to the ambient surface before
/// re-exports are followed.
pub(super) struct AmbientSurface {
    /// Local declarations (top-level, `declare global` members, and qualified
    /// container members), in source order and deduplicated.
    pub(super) declarations: Vec<AmbientDeclaration>,
    /// The `extends` base names every container in this file writes, in source
    /// order and deduplicated — including the generic bases
    /// (`CommonMethod<TextAttribute>` records `CommonMethod`). This is the
    /// file's **heritage reference** list: the loader's bootstrap plan follows
    /// it so a component attribute class whose base is declared in another
    /// ambient file (`class TextAttribute extends CommonMethod<TextAttribute>`
    /// in `component/common.d.ts`) is published together with the base it
    /// needs, instead of resolving against an unpublished declaration.
    pub(super) heritage: Vec<String>,
    /// The capitalized dotted type names this file writes, in source order and
    /// deduplicated — a **candidate** list, not a resolved one: the scan cannot
    /// know which of them name a `type` alias without the whole index, so the
    /// index filters it (see [`AmbientNameIndex::alias_of`]).
    ///
    /// This is the file's half of the bootstrap plan's **alias closure**, the
    /// same kind of declaration-dependency edge as
    /// [`heritage`](Self::heritage): `component/text.d.ts` writes
    /// `fontColor(value: ResourceColor)`, and `ResourceColor` is declared in
    /// `component/units.d.ts`, so the file that aliases the type needs the file
    /// that declares it exactly as a derived class needs its base's file.
    pub(super) referenced: Vec<String>,
    /// Keyed re-export edges, in export-table order.
    pub(super) edges: Vec<AmbientEdge>,
    /// Fallthrough `export * from` specifiers, in source order.
    pub(super) stars: Vec<String>,
}

/// One keyed re-export: the name this file publishes, the specifier it comes
/// from, and the exported name to look up there.
#[derive(Clone)]
pub(super) struct AmbientEdge {
    pub(super) exported: String,
    pub(super) specifier: String,
    pub(super) imported: String,
}

/// One declaration container's state while the walk is inside its body.
pub(super) struct Container {
    /// The brace depth of the body (the depth at which a direct member sits).
    pub(super) body_depth: usize,
    /// The container's qualified name (`ohos`, `TextAttribute`).
    pub(super) qualified: String,
    pub(super) kind: ContainerKind,
    /// Every member published under this container, with its name token.
    pub(super) members: Vec<(String, TextRange)>,
    /// The `extends` bases named in the container's header.
    pub(super) bases: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ContainerKind {
    Namespace,
    Type,
}

/// A container declaration whose `{` body the walk has not entered yet.
pub(super) struct Pending {
    pub(super) qualified: String,
    pub(super) kind: ContainerKind,
    /// The token index of the declaration keyword, for [`header_bases`].
    pub(super) header: usize,
}

/// Append `name` to `out` unless it is already there (first declaration wins).
pub(super) fn emit(out: &mut Vec<AmbientDeclaration>, name: &str, kind: &str, range: TextRange) {
    if name.is_empty()
        || out
            .iter()
            .any(|held| held.name == name && held.kind == kind)
    {
        return;
    }
    out.push(AmbientDeclaration {
        name: name.to_string(),
        range,
        kind: kind.to_string(),
    });
}
