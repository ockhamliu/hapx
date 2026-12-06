//! The **structured API-annotation facts** of one declaration.
//!
//! # Why facts beside [`Doc`](super::Doc)
//!
//! [`Doc`](super::Doc) is the *reader-facing* projection of a declaration's
//! leading JSDoc: it keeps the description, `@param`/`@returns`/
//! `@deprecated` and the distinct `@since` values, and drops the tags that
//! describe the SDK packaging (`@syscap`, `@atomicservice`,
//! `@stagemodelonly`, `@systemapi`, …) because a hover reader does not need
//! them. That is a presentation decision, and it must never become the fact
//! that decides whether an API is available on a device or at an API level.
//! This module owns the facts: **one** parse of the leading blocks produces
//! [`DeclAnnotations`], the display projection is derived from it
//! ([`super::docs::extract_doc`]), and everything that needs applicability
//! reads the structured entries instead of re-scanning the comment text.
//!
//! # What one block keeps, and why blocks are not merged
//!
//! A real `.d.ts` repeats one API's comment block once per version, and a tag
//! that was added later carries its own `[since N]` qualifier inside an
//! earlier block (`@atomicservice [since 11]` beside `@since 10`,
//! `@syscap SystemCapability.ArkUI.ArkUI.Full [since 18]`). Taking the
//! maximum or minimum of the `@since` values and attaching every tag to it
//! would associate a capability or an atomic-service claim with the wrong
//! version. So a block is the unit: its own `@since` is the block's version,
//! each entry keeps its qualifier, and the facts never fold the versions into
//! one number. The one derived rule is
//! [`DeclAnnotations::support`], which selects the **latest block whose own
//! version is at or below the asked level** and only then reads that block's
//! tags — the same reading the SDK's own per-version documentation gives.
//!
//! # Unknown, absent and corrupt are different answers
//!
//! * **absent** — the declaration's leading blocks carry no entry of that
//!   kind ([`TagSupport::Absent`]);
//! * **unknown** — the entry exists but its version cannot be read
//!   ([`TagSupport::Unknown`], [`Unknown::NoBlockVersion`]), the SDK publishes
//!   no device mapping, or it does not declare the asked device
//!   ([`DeviceFacts`]);
//! * **corrupt** — a tag line the scanner cannot read, an unbalanced version
//!   qualifier, an oversized value, an unterminated `/**` block or a block
//!   past a parse bound ([`MalformedAnnotation`]). The entries that were read
//!   are still returned, `complete` is `false`, and no consumer may read the
//!   missing half as "no restriction".
//!
//! # `@atomicservice` is support, not exclusivity
//!
//! The pinned SDK's AtomicService documentation states both per-device
//! support versions and "supported in atomic services from API 18"; the marker
//! itself only says the API is *also* offered to atomic services. It is
//! therefore exposed as [`DeclAnnotations::atomic_service`] (a support fact
//! with version ranges) and never as an exclusion in
//! [`DeclAnnotations::support`]. Real exclusivity comes from the markers that
//! state it (`@systemapi`, `@stagemodelonly`/`@famodelonly`) and from the
//! SDK's own device/capability data.
//!
//! # Sharing and cost
//!
//! The facts are immutable and contain **no project/device-filtered API**: the
//! projection is a pure function of the facts plus a [`SupportQuery`], so the
//! same [`DeclAnnotations`] can be shared by every project that loads the same
//! SDK generation (the process-wide cache is; this module's
//! [`AnnotationFacts`] is the budgeted, consumer-owned holder it can adopt).
//! Parsing is bounded ([`MAX_ANNOTATION_BLOCKS`], [`MAX_ANNOTATION_BYTES`],
//! [`MAX_ANNOTATION_ENTRIES`], [`MAX_ANNOTATION_VALUE_BYTES`]) and a cached
//! entry is invalidated by the digest of the leading block bytes, so an edited
//! declaration file re-parses and an unchanged one is free.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use sha2::{Digest, Sha256};

use crate::base_db::path_key;
use crate::syntax::ast::ItemKind;
use crate::text::TextRange;

use super::model::SurfaceDecl;

/// The most `/** … */` blocks one declaration's leading documentation may
/// contribute. The real SDK repeats a block per version: the longest contiguous
/// run in the pinned 26.0.0.105 tree is 5 (`component/common.d.ts`), so this
/// bound is a guard against a pathological file rather than a limit the SDK
/// approaches.
pub const MAX_ANNOTATION_BLOCKS: usize = 64;
/// The most source bytes of leading documentation one declaration may
/// contribute. A declaration commented past this bound keeps the facts it has
/// and is reported incomplete; the bound exists so one hostile file cannot make
/// a hover allocate an unbounded fact set.
pub const MAX_ANNOTATION_BYTES: usize = 256 * 1024;
/// The most tag entries one declaration may contribute (across all blocks).
pub const MAX_ANNOTATION_ENTRIES: usize = 4096;
/// The longest one tag's value may be before it is reported malformed instead
/// of retained. Values are single-line strings in every pinned SDK declaration;
/// a multi-kilobyte one is not a value this parser reads.
pub const MAX_ANNOTATION_VALUE_BYTES: usize = 4096;
/// The default number of declarations whose facts one [`AnnotationFacts`]
/// holder retains.
pub const MAX_CACHED_ANNOTATION_FACTS: usize = 4096;
/// The default byte budget of one [`AnnotationFacts`] holder.
pub const MAX_CACHED_ANNOTATION_BYTES: usize = 8 * 1024 * 1024;

/// The vocabulary an annotation tag is classified into.
///
/// The first block are the **applicability markers**: the pinned SDK
/// (`sdk/default`, HarmonyOS 26.0.0.105, `apiVersion 26`) carries `@since`,
/// `@syscap`, `@atomicservice`, `@stagemodelonly`/`@StageModelOnly`,
/// `@famodelonly`/`@FAModelOnly`, `@FaAndStageModel`, `@crossplatform`,
/// `@form`, `@noninterop`, `@reserved`, `@experimental` and `@permission`;
/// `@systemapi` is part of the vocabulary but **does not occur in that tree**
/// (0 occurrences in its declaration areas), because it marks APIs the system
/// image exposes to system applications in other SDK variants. Classification
/// is case-insensitive — the SDK writes both `@stagemodelonly` and
/// `@StageModelOnly` — and the entry keeps the raw spelling.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AnnotationKind {
    /// `@since 11` — the version the annotated declaration starts at.
    Since,
    /// `@atomicservice [since 11]` — the API is offered to atomic services from
    /// that version. **Support**, never exclusivity.
    AtomicService,
    /// `@syscap SystemCapability.…` — the capability the API needs.
    SysCap,
    /// `@stagemodelonly` / `@StageModelOnly` — stage-model applications only.
    StageModelOnly,
    /// `@systemapi` — system-API-only declarations.
    SystemApi,
    /// `@famodelonly` / `@FAModelOnly` — FA-model applications only.
    FaModelOnly,
    /// `@FaAndStageModel` — both application models.
    FaAndStageModel,
    /// `@form` — offered to form (widget) hosts.
    Form,
    /// `@crossplatform` — offered to cross-platform hosts.
    Crossplatform,
    /// `@noninterop` — not part of the interoperable surface.
    NonInterop,
    /// `@reserved ["liteWearable"]` — the devices the SDK **excludes** the API
    /// from, in the interval the tag states. The raw list is available from
    /// [`DeclAnnotations::reserved_devices`]; [`DeclAnnotations::support`]
    /// derives `Unsupported::ReservedDevice` from the selected block's entries.
    Reserved,
    /// `@experimental` — the API is experimental.
    Experimental,
    /// `@permission ohos.permission.…` — the permission the caller needs.
    Permission,
    /// `@deprecated since 12` — the lifecycle marker.
    Deprecated,
    /// `@useinstead …` — the replacement a deprecated API names.
    UseInstead,
    /// An exception documented by `@throws` on this declaration.
    Throws,
    /// A recognised JSDoc tag that states no applicability (`@param`,
    /// `@returns`, `@example`, `@default`, `@type`, …).
    Other,
    /// A tag outside the vocabulary; its raw name and value are kept so an
    /// unrecognised marker is traceable rather than silently dropped.
    Unknown,
}

impl AnnotationKind {
    /// Classify a raw tag name (without `@`), case-insensitively.
    pub fn of(name: &str) -> AnnotationKind {
        match name.to_ascii_lowercase().as_str() {
            "since" => AnnotationKind::Since,
            "atomicservice" => AnnotationKind::AtomicService,
            "syscap" => AnnotationKind::SysCap,
            "stagemodelonly" => AnnotationKind::StageModelOnly,
            "systemapi" => AnnotationKind::SystemApi,
            "famodelonly" => AnnotationKind::FaModelOnly,
            "faandstagemodel" => AnnotationKind::FaAndStageModel,
            "form" => AnnotationKind::Form,
            "crossplatform" => AnnotationKind::Crossplatform,
            "noninterop" => AnnotationKind::NonInterop,
            "reserved" => AnnotationKind::Reserved,
            "experimental" => AnnotationKind::Experimental,
            "permission" => AnnotationKind::Permission,
            "deprecated" => AnnotationKind::Deprecated,
            "useinstead" => AnnotationKind::UseInstead,
            "throws" => AnnotationKind::Throws,
            "param" | "arg" | "argument" | "returns" | "return" | "example" | "see" | "default"
            | "type" | "typedef" | "enum" | "interface" | "extends" | "implements" | "readonly"
            | "static" | "public" | "private" | "protected" | "class" | "namespace"
            | "property" | "memberof" | "template" | "description" | "remarks" | "file" | "kit"
            | "uicomponent" | "test" | "unionmember" | "alias" | "name" | "version"
            | "constant" | "constructor" => AnnotationKind::Other,
            _ => AnnotationKind::Unknown,
        }
    }

    /// Whether the marker states something about where/when the API applies.
    pub fn is_applicability(self) -> bool {
        matches!(
            self,
            AnnotationKind::Since
                | AnnotationKind::AtomicService
                | AnnotationKind::SysCap
                | AnnotationKind::StageModelOnly
                | AnnotationKind::SystemApi
                | AnnotationKind::FaModelOnly
                | AnnotationKind::FaAndStageModel
                | AnnotationKind::Form
                | AnnotationKind::Crossplatform
                | AnnotationKind::NonInterop
                | AnnotationKind::Reserved
                | AnnotationKind::Experimental
                | AnnotationKind::Permission
        )
    }

    /// The canonical spelling of the marker, for evidence text.
    pub fn canonical(self) -> &'static str {
        match self {
            AnnotationKind::Since => "since",
            AnnotationKind::AtomicService => "atomicservice",
            AnnotationKind::SysCap => "syscap",
            AnnotationKind::StageModelOnly => "stagemodelonly",
            AnnotationKind::SystemApi => "systemapi",
            AnnotationKind::FaModelOnly => "famodelonly",
            AnnotationKind::FaAndStageModel => "faandstagemodel",
            AnnotationKind::Form => "form",
            AnnotationKind::Crossplatform => "crossplatform",
            AnnotationKind::NonInterop => "noninterop",
            AnnotationKind::Reserved => "reserved",
            AnnotationKind::Experimental => "experimental",
            AnnotationKind::Permission => "permission",
            AnnotationKind::Deprecated => "deprecated",
            AnnotationKind::UseInstead => "useinstead",
            AnnotationKind::Throws => "throws",
            AnnotationKind::Other => "other",
            AnnotationKind::Unknown => "unknown",
        }
    }
}

/// One API version as a declaration spells it: `12`, `26.0.0`, or the
/// vendor's `5.0.0(12)` shape.
///
/// Comparison is the tuple order, which is exactly the reference toolchain's
/// numeric encoding (`26.0.0` → `26 * 10000`, `12` → `12 * 10000`; see the
/// pinned `SyscapChecker.js`'s `checkSingleDeviceTypeConfig`). The
/// parenthesised form takes the parenthesised API level, as that same checker
/// does — the dotted platform version is not an API level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ApiVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl ApiVersion {
    /// Read one version spelling; `None` when the text is not a version this
    /// reader understands.
    pub fn parse(text: &str) -> Option<ApiVersion> {
        let text = text.trim();
        if let Some((platform, level)) = text.split_once('(') {
            let level = level.strip_suffix(')')?.trim();
            let level: u32 = level.parse().ok()?;
            // The dotted platform part must still be a version, even though the
            // parenthesised level is what an API-level comparison uses.
            let mut parts = platform.trim().split('.');
            parts.next()?.parse::<u32>().ok()?;
            for part in parts {
                part.parse::<u32>().ok()?;
            }
            return Some(ApiVersion {
                major: level,
                minor: 0,
                patch: 0,
            });
        }
        let mut parts = text.split('.');
        let major: u32 = parts.next()?.parse().ok()?;
        let minor: u32 = match parts.next() {
            Some(part) => part.parse().ok()?,
            None => 0,
        };
        let patch: u32 = match parts.next() {
            Some(part) => part.parse().ok()?,
            None => 0,
        };
        if parts.next().is_some() {
            return None;
        }
        Some(ApiVersion {
            major,
            minor,
            patch,
        })
    }

    /// The API level this version names (its major component).
    pub fn level(self) -> u32 {
        self.major
    }
}

/// A half-open-at-the-top version interval: `[from, to]`; `to: None` means "and
/// every later version".
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct VersionRange {
    pub from: ApiVersion,
    pub to: Option<ApiVersion>,
}

impl VersionRange {
    /// A range that starts at `from` and has no upper bound.
    pub fn from(version: ApiVersion) -> VersionRange {
        VersionRange {
            from: version,
            to: None,
        }
    }

    /// Whether `version` falls inside this range.
    pub fn contains(&self, version: ApiVersion) -> bool {
        version >= self.from && self.to.is_none_or(|to| version <= to)
    }

    /// Read one `[since N]` / `[since N - M]` qualifier, brackets included.
    ///
    /// The SDK writes both `[since 11]` and the unspaced `[since11]`, and the
    /// span form `[since 9 - 11]`; a value that is not a `since` qualifier
    /// (for example `@reserved ["liteWearable"]`'s JSON list) is not one.
    pub fn parse_qualifier(text: &str) -> Option<VersionRange> {
        let inner = text.trim().strip_prefix('[')?.strip_suffix(']')?.trim();
        let rest = strip_since_prefix(inner)?;
        let rest = rest.trim();
        if let Some((from, to)) = rest.split_once('-') {
            let from = ApiVersion::parse(from)?;
            let to = ApiVersion::parse(to)?;
            return Some(VersionRange { from, to: Some(to) });
        }
        Some(VersionRange::from(ApiVersion::parse(rest)?))
    }
}

/// Strip a leading `since` (any case) from a qualifier's body.
fn strip_since_prefix(text: &str) -> Option<&str> {
    let lowered = text.to_ascii_lowercase();
    if !lowered.starts_with("since") {
        return None;
    }
    Some(&text["since".len()..])
}

/// The value of one tag as written, split into its prose/name and a version
/// qualifier.
#[derive(Clone, Debug, PartialEq, Eq)]
struct TagValue {
    /// The value without a well-formed qualifier.
    value: String,
    /// The qualifier this entry carries, when it carries a readable one.
    qualifier: Option<VersionRange>,
    /// The qualifier text that could not be read (a malformed `[since …]`).
    malformed_qualifier: Option<String>,
}

/// Split a tag's raw value from a trailing `[since …]` qualifier.
fn split_tag_value(raw: &str) -> TagValue {
    let trimmed = raw.trim();
    let Some(open) = trimmed.rfind('[') else {
        return TagValue {
            value: trimmed.to_string(),
            qualifier: None,
            malformed_qualifier: None,
        };
    };
    let tail = &trimmed[open..];
    let body = tail.strip_prefix('[').unwrap_or(tail);
    if !body.to_ascii_lowercase().starts_with("since") {
        // A bracket group that is part of the value: `@reserved ["liteWearable"]`.
        return TagValue {
            value: trimmed.to_string(),
            qualifier: None,
            malformed_qualifier: None,
        };
    }
    let value = trimmed[..open].trim().to_string();
    if !tail.ends_with(']') {
        return TagValue {
            value,
            qualifier: None,
            malformed_qualifier: Some(tail.to_string()),
        };
    }
    match VersionRange::parse_qualifier(tail) {
        Some(range) => TagValue {
            value,
            qualifier: Some(range),
            malformed_qualifier: None,
        },
        None => TagValue {
            value,
            qualifier: None,
            malformed_qualifier: Some(tail.to_string()),
        },
    }
}

/// One tag of one JSDoc block, with its source range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotationEntry {
    /// The tag name as written, without `@` and with its original case.
    pub name: String,
    /// The classified vocabulary entry.
    pub kind: AnnotationKind,
    /// The tag's value without a version qualifier (`SystemCapability.X`, `11`,
    /// an empty string for a bare marker).
    pub value: String,
    /// The block line(s) that continued this tag's value, if any.
    pub continuation: Vec<String>,
    /// The version qualifier the tag carries, when it carries a readable one.
    pub qualifier: Option<VersionRange>,
    /// Whether the tag wrote a `[since …]` qualifier this reader could not
    /// parse. The declaration's `malformed` list reports the text; this flag
    /// keeps [`range_in`](Self::range_in) from replacing it with the block's
    /// own `@since`, which would invent an interval the SDK never stated.
    qualifier_unreadable: bool,
    /// The tag's source range (from `@` to the end of its first line).
    pub range: TextRange,
}

impl AnnotationEntry {
    /// The whole value as the documentation wrote it: the first line plus every
    /// continuation line, joined by one space (the display projection's rule).
    pub fn display_value(&self) -> String {
        let mut value = self.value.clone();
        for line in &self.continuation {
            if !value.is_empty() {
                value.push(' ');
            }
            value.push_str(line);
        }
        value
    }

    /// The tag value retaining its source line breaks.
    ///
    /// Permission expressions can continue across JSDoc lines, and the
    /// reference diagnostic preserves that newline in its message.
    pub fn display_value_multiline(&self) -> String {
        let mut value = self.value.clone();
        for line in &self.continuation {
            if !value.is_empty() {
                value.push('\n');
            }
            value.push_str(line);
        }
        value
    }

    /// The version interval this entry applies to, given the block's own
    /// version: its own qualifier when it wrote one, otherwise the block's
    /// `@since`. `None` when neither is readable, **and** when the tag wrote a
    /// qualifier this reader could not parse: falling back to the block's
    /// version there would report an interval the SDK did not state.
    pub fn range_in(&self, block: &AnnotationBlock) -> Option<VersionRange> {
        if self.qualifier_unreadable {
            return None;
        }
        self.qualifier.or(block.version.map(VersionRange::from))
    }
}

/// One leading `/** … */` block of a declaration: its description lines and the
/// tags it states, with its own version when it declares one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotationBlock {
    /// The block's source range, braces included.
    pub range: TextRange,
    /// The block's version: its first readable `@since` value.
    pub version: Option<ApiVersion>,
    /// The description lines before the first tag, cleaned line by line.
    pub description: Vec<String>,
    /// The block's tags, in source order.
    pub entries: Vec<AnnotationEntry>,
}

/// Why an annotation could not be read in full.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MalformedReason {
    /// A `/**` block that is not closed before the declaration.
    UnterminatedBlock,
    /// A tag line with no tag name (`@` alone, `@ 10`).
    MissingTagName,
    /// A `[since …]` qualifier this reader cannot parse.
    UnparsableQualifier,
    /// A tag value longer than [`MAX_ANNOTATION_VALUE_BYTES`].
    OversizedValue,
    /// A block or entry past one of this module's parse bounds.
    BudgetExhausted,
    /// Two `@since` values in one block that disagree.
    ConflictingSince,
}

impl MalformedReason {
    /// A stable tag for the fact digest (the variant itself is not hashable).
    fn code(self) -> u8 {
        match self {
            MalformedReason::UnterminatedBlock => 1,
            MalformedReason::MissingTagName => 2,
            MalformedReason::UnparsableQualifier => 3,
            MalformedReason::OversizedValue => 4,
            MalformedReason::BudgetExhausted => 5,
            MalformedReason::ConflictingSince => 6,
        }
    }
}

/// One part of a declaration's annotations that could not be read, with the
/// source range it occupies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MalformedAnnotation {
    pub range: TextRange,
    pub reason: MalformedReason,
    /// The offending text, so a reader can see what the SDK wrote.
    pub text: String,
}

/// The annotation facts of one declaration: every leading block, unmerged, plus
/// what could not be read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeclAnnotations {
    /// The leading blocks in source order.
    pub blocks: Vec<AnnotationBlock>,
    /// The parts that could not be read, in source order.
    pub malformed: Vec<MalformedAnnotation>,
    /// Whether every leading block and tag was read within the parse bounds.
    pub complete: bool,
}

impl DeclAnnotations {
    /// Whether the declaration carries no block at all.
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty()
    }

    /// Every entry of every block, in source order, with its block's index.
    pub fn entries(&self) -> impl Iterator<Item = (usize, &AnnotationEntry)> {
        self.blocks
            .iter()
            .enumerate()
            .flat_map(|(index, block)| block.entries.iter().map(move |entry| (index, entry)))
    }

    /// Declared exceptions with the leading documentation block that supplies each claim.
    pub fn throws(&self) -> impl Iterator<Item = (usize, &AnnotationEntry)> {
        self.entries()
            .filter(|(_, entry)| entry.kind == AnnotationKind::Throws)
    }

    /// The `@since` values as written, in block order.
    pub fn since_values(&self) -> Vec<&str> {
        self.entries()
            .filter(|(_, entry)| entry.kind == AnnotationKind::Since)
            .map(|(_, entry)| entry.value.as_str())
            .collect()
    }

    /// The version interval an entry applies to (its qualifier, else its
    /// block's `@since`).
    pub fn entry_range(&self, block: usize, entry: &AnnotationEntry) -> Option<VersionRange> {
        self.blocks
            .get(block)
            .and_then(|block| entry.range_in(block))
    }

    /// The support the `@atomicservice` marker states, per version interval.
    pub fn atomic_service(&self) -> TagSupport {
        self.tag_support(AnnotationKind::AtomicService)
    }

    /// The support the `@systemapi` marker states.
    pub fn system_api(&self) -> TagSupport {
        self.tag_support(AnnotationKind::SystemApi)
    }

    /// The `@syscap` claims, each with the interval it applies to.
    ///
    /// A claim whose interval cannot be read is not invented: it is left out
    /// (and the declaration's `complete` flag plus [`MalformedAnnotation`]
    /// report why), so a caller never reads a missing range as "every version".
    pub fn syscaps(&self) -> Vec<SysCapClaim> {
        let mut claims = Vec::new();
        for (index, entry) in self.entries() {
            if entry.kind != AnnotationKind::SysCap || entry.value.is_empty() {
                continue;
            }
            let Some(range) = self.entry_range(index, entry) else {
                continue;
            };
            claims.push(SysCapClaim {
                capability: entry.value.clone(),
                range,
                block: index,
            });
        }
        claims
    }

    /// The devices the SDK excludes the API from, from every `@reserved [...]`.
    ///
    /// The value is a JSON list in the pinned SDK
    /// (`@reserved ["liteWearable"]`, optionally with a `[since N]` qualifier on
    /// the tag); a list this reader cannot parse yields no devices rather than
    /// an invented set. This is the raw fact across **all** blocks;
    /// [`support`](Self::support) applies only the entries of the block it
    /// selected, and only in their own interval.
    pub fn reserved_devices(&self) -> Vec<String> {
        let mut devices: Vec<String> = Vec::new();
        for (_, entry) in self.entries() {
            if entry.kind != AnnotationKind::Reserved {
                continue;
            }
            for device in reserved_devices_in(&entry.value) {
                if !devices.iter().any(|existing| existing == device) {
                    devices.push(device.to_string());
                }
            }
        }
        devices
    }

    /// The unrecognised tags, with their blocks, so an unknown marker is
    /// observable instead of silently dropped.
    pub fn unknown_tags(&self) -> Vec<(usize, &AnnotationEntry)> {
        self.entries()
            .filter(|(_, entry)| entry.kind == AnnotationKind::Unknown)
            .collect()
    }

    /// The approximate heap footprint of these facts, for a cache budget.
    pub fn bytes(&self) -> usize {
        let mut bytes = std::mem::size_of::<Self>();
        for block in &self.blocks {
            bytes += std::mem::size_of::<AnnotationBlock>();
            bytes += block
                .description
                .iter()
                .map(|line| line.len() + std::mem::size_of::<String>())
                .sum::<usize>();
            for entry in &block.entries {
                bytes += std::mem::size_of::<AnnotationEntry>();
                bytes += entry.name.len() + entry.value.len();
                bytes += entry
                    .continuation
                    .iter()
                    .map(|line| line.len() + std::mem::size_of::<String>())
                    .sum::<usize>();
            }
        }
        for malformed in &self.malformed {
            bytes += std::mem::size_of::<MalformedAnnotation>() + malformed.text.len();
        }
        bytes
    }

    /// The support a tag kind states, per version interval.
    fn tag_support(&self, kind: AnnotationKind) -> TagSupport {
        let mut present = false;
        let mut ranges = Vec::new();
        let mut unreadable = false;
        for (index, entry) in self.entries() {
            if entry.kind != kind {
                continue;
            }
            present = true;
            match self.entry_range(index, entry) {
                Some(range) => {
                    if !ranges.contains(&range) {
                        ranges.push(range);
                    }
                }
                None => unreadable = true,
            }
        }
        if !present {
            return TagSupport::Absent;
        }
        if ranges.is_empty() && unreadable {
            return TagSupport::Unknown(Unknown::NoBlockVersion);
        }
        TagSupport::Present(ranges)
    }

    /// The block a declaration reads at `api_level`: the **latest block whose
    /// own version is at or below the level**, in source order when two blocks
    /// declare the same version.
    pub fn block_at(&self, api_level: ApiVersion) -> Option<usize> {
        let mut selected: Option<usize> = None;
        for (index, block) in self.blocks.iter().enumerate() {
            let Some(version) = block.version else {
                continue;
            };
            if version > api_level {
                continue;
            }
            let newer = selected.is_some_and(|current| {
                self.blocks[current]
                    .version
                    .is_some_and(|selected_version| selected_version <= version)
            });
            if newer || selected.is_none() {
                selected = Some(index);
            }
        }
        selected
    }

    /// Evaluate whether the declaration applies at `query.api_level` on
    /// `query.device`.
    ///
    /// The rules are the marker's own meaning and the SDK's own data; nothing
    /// here invents a device capability or an exclusive reading of
    /// `@atomicservice`:
    ///
    /// * the block selection is [`block_at`](Self::block_at) — one block, never
    ///   a merge of several blocks' versions;
    /// * `@stagemodelonly` / `@famodelonly` exclude the other application model
    ///   (and report `unknown` when the queried model is not stated);
    /// * `@systemapi` states system-only availability and is reported as such;
    /// * `@syscap` claims are checked against the device's declared capability
    ///   set; no mapping or no such device is `unknown`, never "unsupported".
    ///   Unlike the other markers it also reads **other** blocks: an
    ///   unqualified claim of the selected block uses that block's `@since`, an
    ///   explicitly qualified claim uses the tag's own interval, and an
    ///   explicitly qualified claim from another block is included too (the
    ///   SDK's `@syscap … [since 18]` pattern does not repeat the marker in the
    ///   later block);
    /// * `@reserved` names the devices the SDK does not offer the API to, from
    ///   the interval its own qualifier states (`@reserved […] [since 11]`
    ///   inside an `@since 9` block starts at 11); the tagged device is
    ///   `unsupported`, and a query naming another device is unaffected. It is
    ///   read from **the selected block only** (like `@stagemodelonly`/
    ///   `@famodelonly`/`@systemapi`): a reservation written in a superseded
    ///   block and not repeated by the newer block is not applied. The pinned
    ///   SDK repeats the marker in the later block, so no real declaration is
    ///   affected today;
    /// * a declaration with no leading block is `unknown` (`NoAnnotations`),
    ///   never `unsupported`: missing metadata is not a restriction.
    pub fn support(&self, query: &SupportQuery<'_>) -> Support {
        if !self.complete {
            // A truncated or corrupt parse may have dropped the very marker
            // that decides this answer, so a positive answer would be a claim
            // the facts do not support. "Unreadable" is not "no restriction".
            return Support::Unknown(Unknown::FactsIncomplete);
        }
        if self.blocks.is_empty() {
            // No leading block states nothing at all. "No metadata" is not
            // "explicitly unsupported": the same guard as
            // `SdkSurface::decl_support` keeps the missing case in `unknown`.
            return Support::Unknown(Unknown::NoAnnotations);
        }
        let Some(index) = self.block_at(query.api_level) else {
            // "Not available yet" needs a version to prove it. When any block
            // states no readable `@since`, the absence of a block at this level
            // is unknown evidence, not an explicit refusal.
            let every_block_versioned = self.blocks.iter().all(|block| block.version.is_some());
            return if every_block_versioned {
                Support::Unsupported(Unsupported::NoBlockAtLevel)
            } else {
                Support::Unknown(Unknown::NoBlockVersion)
            };
        };
        let block = &self.blocks[index];
        // A tag applies when its own interval (qualifier, else the block's
        // `@since`) contains the asked level. Every restriction marker below
        // reads this one rule, so a `[since 11]` qualifier inside an `@since 9`
        // block starts at 11 for `@syscap`, `@reserved` and the model markers
        // alike.
        let applies = |entry: &AnnotationEntry| {
            entry
                .range_in(block)
                .is_none_or(|range| range.contains(query.api_level))
        };
        let active = |kind: AnnotationKind| {
            block
                .entries
                .iter()
                .any(|entry| entry.kind == kind && applies(entry))
        };
        if active(AnnotationKind::StageModelOnly) {
            match query.model {
                Some(AppModel::Fa) => {
                    return Support::Unsupported(Unsupported::ModelMismatch {
                        required: AppModel::Stage,
                    });
                }
                None => return Support::Unknown(Unknown::ModelUndeclared),
                Some(AppModel::Stage) => {}
            }
        }
        if active(AnnotationKind::FaModelOnly) {
            match query.model {
                Some(AppModel::Stage) => {
                    return Support::Unsupported(Unsupported::ModelMismatch {
                        required: AppModel::Fa,
                    });
                }
                None => return Support::Unknown(Unknown::ModelUndeclared),
                Some(AppModel::Fa) => {}
            }
        }
        if active(AnnotationKind::SystemApi) {
            return Support::Unsupported(Unsupported::SystemApiOnly);
        }
        // The reservation is a device-name fact, so it holds whether the
        // device's capability set is complete or only partly read.
        let named_device = match query.device {
            DeviceFacts::Known { device, .. } | DeviceFacts::Incomplete { device, .. } => {
                Some(device)
            }
            DeviceFacts::Undeclared { .. } | DeviceFacts::NoMapping => None,
        };
        if let Some(device) = named_device
            && block
                .entries
                .iter()
                .filter(|entry| entry.kind == AnnotationKind::Reserved && applies(entry))
                .flat_map(|entry| reserved_devices_in(&entry.value))
                .any(|reserved| reserved == device)
        {
            return Support::Unsupported(Unsupported::ReservedDevice {
                device: device.to_string(),
            });
        }
        // Capability requirements are read the same way the block selection
        // reads the declaration: the selected block's unqualified `@syscap`
        // claims describe the API at this level, and a claim any block wrote
        // **with an explicit qualifier** states its own interval (the SDK's
        // `@syscap … [since 18]` pattern, which does not repeat the marker in a
        // later block). An unqualified claim of a superseded block does not
        // apply: that block's shape was replaced.
        let claims: Vec<SysCapClaim> = self
            .blocks
            .iter()
            .enumerate()
            .flat_map(|(block_index, block)| {
                block
                    .entries
                    .iter()
                    .filter(|entry| entry.kind == AnnotationKind::SysCap && !entry.value.is_empty())
                    .filter_map(move |entry| {
                        let range = match entry.qualifier {
                            Some(qualifier) => qualifier,
                            None if block_index == index => VersionRange::from(block.version?),
                            None => return None,
                        };
                        Some(SysCapClaim {
                            capability: entry.value.clone(),
                            range,
                            block: block_index,
                        })
                    })
            })
            .collect();
        let mut capability_gap = None;
        let mut capability_unknown = None;
        for claim in claims
            .iter()
            .filter(|claim| claim.range.contains(query.api_level))
        {
            match query.device {
                DeviceFacts::Known { syscaps, .. } => {
                    if !syscaps.contains(&claim.capability) {
                        capability_gap = Some(Unsupported::SysCapMissing {
                            capability: claim.capability.clone(),
                            device: query.device.name().to_string(),
                        });
                        break;
                    }
                }
                DeviceFacts::Undeclared { device } => {
                    capability_unknown = Some(Unknown::DeviceUndeclared {
                        device: device.to_string(),
                    });
                }
                DeviceFacts::Incomplete { device, .. } => {
                    // The capability might live in the file that could not be
                    // read; a missing one is unknown evidence, not a refusal.
                    capability_unknown = Some(Unknown::DeviceIncomplete {
                        device: device.to_string(),
                    });
                }
                DeviceFacts::NoMapping => {
                    capability_unknown = Some(Unknown::NoDeviceMapping);
                }
            }
        }
        if let Some(gap) = capability_gap {
            return Support::Unsupported(gap);
        }
        if let Some(unknown) = capability_unknown {
            return Support::Unknown(unknown);
        }
        Support::Supported(Supported {
            block: index,
            since: block.version.unwrap_or(query.api_level),
            atomic_service: self.atomic_service().supports(query.api_level),
        })
    }
}

/// The devices one `@reserved [...]` value names, when it is a JSON list this
/// reader understands (`@reserved ["liteWearable"]`). A value it does not
/// understand yields no devices rather than an invented set.
fn reserved_devices_in(value: &str) -> impl Iterator<Item = &str> {
    let text = value.trim();
    let inner = text
        .strip_prefix('[')
        .and_then(|rest| rest.strip_suffix(']'))
        .unwrap_or("");
    inner
        .split(',')
        .map(|part| part.trim().trim_matches('"').trim_matches('\''))
        .filter(|part| !part.is_empty())
}

/// Whether a marker states support, absence, or an unreadable version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TagSupport {
    /// The declaration carries no entry of this kind.
    Absent,
    /// The marker applies in these version intervals.
    Present(Vec<VersionRange>),
    /// The marker is present but no interval could be read.
    Unknown(Unknown),
}

impl TagSupport {
    /// Whether the marker applies at `api_level`.
    pub fn supports(&self, api_level: ApiVersion) -> bool {
        match self {
            TagSupport::Present(ranges) => ranges.iter().any(|range| range.contains(api_level)),
            TagSupport::Absent | TagSupport::Unknown(_) => false,
        }
    }
}

/// One `@syscap` claim with the interval it applies to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SysCapClaim {
    pub capability: String,
    pub range: VersionRange,
    /// The block index this claim was read from.
    pub block: usize,
}

/// The application model a query is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppModel {
    Stage,
    Fa,
}

/// What the SDK's device mapping says about the device a query targets.
#[derive(Clone, Copy, Debug)]
pub enum DeviceFacts<'a> {
    /// The SDK ships a device mapping and it declares this device, with these
    /// SysCaps.
    Known {
        device: &'a str,
        syscaps: &'a BTreeSet<String>,
    },
    /// The SDK ships a device mapping but does not declare this device.
    Undeclared { device: &'a str },
    /// The SDK declares this device, but at least one of its own device-define
    /// files could not be read: `syscaps` is only the readable half, so a
    /// missing capability is *unknown*, never "unsupported".
    Incomplete {
        device: &'a str,
        syscaps: &'a BTreeSet<String>,
    },
    /// The SDK ships no device mapping at all.
    NoMapping,
}

impl<'a> DeviceFacts<'a> {
    /// The device name this fact is about, when it names one.
    pub fn name(&self) -> &'a str {
        match self {
            DeviceFacts::Known { device, .. }
            | DeviceFacts::Undeclared { device }
            | DeviceFacts::Incomplete { device, .. } => device,
            DeviceFacts::NoMapping => "",
        }
    }
}

/// The question an availability projection answers.
#[derive(Clone, Copy, Debug)]
pub struct SupportQuery<'a> {
    /// The API level the project compiles against.
    pub api_level: ApiVersion,
    /// The project's stage/FA model, when it is known.
    pub model: Option<AppModel>,
    /// What the SDK's device mapping says about the target device.
    pub device: DeviceFacts<'a>,
}

/// The answer to a [`SupportQuery`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Support {
    Supported(Supported),
    Unsupported(Unsupported),
    Unknown(Unknown),
}

/// Why the declaration applies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Supported {
    /// The block the answer was read from.
    pub block: usize,
    /// That block's own `@since` (or the asked level when it states none).
    pub since: ApiVersion,
    /// Whether `@atomicservice` applies at the asked level — a support fact
    /// that never narrows this answer.
    pub atomic_service: bool,
}

/// Why the declaration does not apply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unsupported {
    /// No block declares this declaration at or below the asked level.
    NoBlockAtLevel,
    /// The device's declared capability set does not contain the required
    /// capability.
    SysCapMissing { capability: String, device: String },
    /// The declaration is limited to the other application model.
    ModelMismatch { required: AppModel },
    /// `@systemapi`: system applications only.
    SystemApiOnly,
    /// `@reserved` names this device in the interval the entry states.
    ReservedDevice { device: String },
}

/// Why the declaration's applicability cannot be decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unknown {
    /// The SDK publishes no device mapping.
    NoDeviceMapping,
    /// The SDK publishes device mappings but does not declare this device.
    DeviceUndeclared { device: String },
    /// No block states a version at or below the asked level, and the blocks
    /// that exist state no readable version.
    NoBlockVersion,
    /// The query states no application model while a marker needs one.
    ModelUndeclared,
    /// The facts were truncated by a parse bound or a corrupt block.
    FactsIncomplete,
    /// The declaration has no leading `/** … */` block at all: there is no
    /// metadata to decide from, which is not the same as an explicit
    /// restriction.
    NoAnnotations,
    /// The SDK declares this device, but at least one of its device-define
    /// files could not be read, so its capability set may be missing an entry.
    DeviceIncomplete { device: String },
}

/// The stable identity of one declaration of one file.
///
/// Identity is what makes the facts **shareable**: two projects that resolve
/// the same SDK declaration — directly, through a kit barrel, or through an
/// `export { x } from …` re-export — produce the same [`DeclIdentity`], so one
/// parse answers both. An alias declaration (`type A = B`) has its own identity
/// (it is a declaration); reading through it resolves to `B`'s declaration and
/// therefore to `B`'s identity, which is the documented difference between "a
/// declaration" and "a name that resolves to a declaration". Two overloads of
/// one function group are two declarations with two item paths, so they are two
/// identities without any extra ordinal.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DeclIdentity {
    /// The declaration file's normalized absolute path
    /// ([`crate::base_db::path_key`]).
    pub module: PathBuf,
    /// The declaration's index path inside its module's item tree.
    pub path: Vec<usize>,
    /// The declaration's kind.
    pub kind: ItemKind,
    /// The declared name (`None` for a whole-module surface).
    pub name: Option<String>,
}

impl DeclIdentity {
    /// The identity of one resolved declaration.
    ///
    /// The item path already distinguishes two overloads of one function group
    /// (their sibling indices differ), so one declaration has exactly one
    /// identity: the identity an overload enumeration reports is the same one
    /// [`of`](Self::of) computes for that declaration, and a shared fact holder
    /// cannot end up with two keys (and two parses) for one declaration.
    pub fn of(decl: &SurfaceDecl) -> DeclIdentity {
        DeclIdentity {
            module: path_key(&decl.module.path),
            path: decl.path.clone(),
            kind: decl.kind,
            name: decl.name.clone(),
        }
    }
}

/// The budget of one [`AnnotationFacts`] holder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FactsBudget {
    pub max_entries: usize,
    pub max_bytes: usize,
}

impl Default for FactsBudget {
    fn default() -> FactsBudget {
        FactsBudget {
            max_entries: MAX_CACHED_ANNOTATION_FACTS,
            max_bytes: MAX_CACHED_ANNOTATION_BYTES,
        }
    }
}

/// A budgeted, consumer-owned holder of raw annotation facts.
///
/// The holder stores **only** [`DeclAnnotations`] — the declaration's raw
/// blocks — and never a [`Support`] or any other project/device-filtered
/// answer. A parse-backed read uses the full input digest plus
/// [`crate::syntax::ParseConfig`] in its key, so a repeat is answered before
/// scanning the declaration's leading blocks. A plain-text read has no such
/// generation, so it keys on the declaration's block digest and offsets instead.
///
/// Cloning a holder is sharing it: the state lives in an `Arc`, so every clone
/// is a consumer and the state — the map and every cached fact — is freed when
/// the last consumer drops. There is no process-global registry here to leak
/// into; owns the process-wide lifetime and can hold these handles
/// per project, with the budget keeping each holder's retention bounded.
#[derive(Clone, Debug)]
pub struct AnnotationFacts {
    inner: Arc<Mutex<FactsState>>,
    budget: FactsBudget,
}

impl Default for AnnotationFacts {
    fn default() -> AnnotationFacts {
        AnnotationFacts::with_budget(FactsBudget::default())
    }
}

type FactGeneration = ([u8; 32], u8, Option<u32>, u64);
type FactKey = (DeclIdentity, Option<FactGeneration>);

#[derive(Debug, Default)]
struct FactsState {
    entries: BTreeMap<FactKey, FactsEntry>,
    order: VecDeque<FactKey>,
    bytes: usize,
    #[cfg(debug_assertions)]
    scans: usize,
    #[cfg(debug_assertions)]
    scanned_bytes: usize,
    extractions: usize,
    pins: Vec<(Weak<DeclAnnotations>, usize)>,
}

#[derive(Debug)]
struct FactsEntry {
    digest: u64,
    facts: Arc<DeclAnnotations>,
}

impl AnnotationFacts {
    /// A holder with an explicit budget.
    pub fn with_budget(budget: FactsBudget) -> AnnotationFacts {
        AnnotationFacts {
            inner: Arc::new(Mutex::new(FactsState::default())),
            budget,
        }
    }

    /// The facts of `declaration` in `text`, from the holder when the same
    /// generation is already cached, otherwise parsed and retained within
    /// budget.
    ///
    /// This entry has no full-file generation, so its lookup key includes a
    /// digest of the declaration's own leading block bytes and offsets. A
    /// shifted block is therefore a new generation, because its facts carry
    /// source ranges. Parse-backed readers use
    /// [`declarations_for_parse`](Self::declarations_for_parse) and avoid this
    /// digest scan.
    pub fn declarations(
        &self,
        identity: &DeclIdentity,
        text: &str,
        declaration: TextRange,
    ) -> Arc<DeclAnnotations> {
        self.declarations_key((identity.clone(), None), text, declaration)
    }

    pub(crate) fn declarations_for_parse(
        &self,
        identity: &DeclIdentity,
        text: &crate::text::FileText,
        declaration: TextRange,
        config: crate::syntax::ParseConfig,
    ) -> Arc<DeclAnnotations> {
        let generation = (
            text.content_digest(),
            config.language_mode as u8,
            config.api_level,
            config.features.bits(),
        );
        let key = (identity.clone(), Some(generation));
        #[cfg(debug_assertions)]
        super::super::member_candidates::record_request_annotation_lookup();
        if let Some(entry) = self.state().entries.get(&key) {
            #[cfg(debug_assertions)]
            super::super::member_candidates::record_request_annotation_hit();
            return Arc::clone(&entry.facts);
        }
        self.declarations_after_lookup(key, text.text(), declaration)
    }

    fn declarations_key(
        &self,
        key: FactKey,
        text: &str,
        declaration: TextRange,
    ) -> Arc<DeclAnnotations> {
        #[cfg(debug_assertions)]
        super::super::member_candidates::record_request_annotation_lookup();
        self.declarations_after_lookup(key, text, declaration)
    }

    fn declarations_after_lookup(
        &self,
        key: FactKey,
        text: &str,
        declaration: TextRange,
    ) -> Arc<DeclAnnotations> {
        let scan = LeadingScan::read(text, declaration);
        #[cfg(debug_assertions)]
        let scanned_bytes = scan.scanned_bytes;
        #[cfg(debug_assertions)]
        {
            let mut state = self.state();
            state.scans += 1;
            state.scanned_bytes += scanned_bytes;
        }
        #[cfg(debug_assertions)]
        super::super::member_candidates::record_request_annotation_scan(scanned_bytes);
        let digest = scan.digest;
        let mut state = self.state();
        if let Some(entry) = state.entries.get(&key)
            && entry.digest == digest
        {
            #[cfg(debug_assertions)]
            super::super::member_candidates::record_request_annotation_hit();
            return Arc::clone(&entry.facts);
        }
        let facts = Arc::new(scan.into_facts());
        state.extractions += 1;
        #[cfg(debug_assertions)]
        super::super::member_candidates::record_request_annotation_build();
        state.pins.retain(|(facts, _)| facts.strong_count() > 0);
        state.pins.push((Arc::downgrade(&facts), facts.bytes()));
        self.retain_in(&mut state, key, digest, Arc::clone(&facts));
        facts
    }

    /// The facts already held for `identity` at `digest`, if any.
    pub fn lookup(&self, identity: &DeclIdentity, digest: u64) -> Option<Arc<DeclAnnotations>> {
        let state = self.state();
        let entry = state.entries.get(&(identity.clone(), None))?;
        (entry.digest == digest).then(|| Arc::clone(&entry.facts))
    }

    /// Retain one fact set, evicting the oldest entries until the budget holds.
    /// A fact set larger than the whole budget is not retained (the caller still
    /// gets it back; only the cache refuses it).
    pub fn retain(&self, identity: DeclIdentity, digest: u64, facts: Arc<DeclAnnotations>) {
        let mut state = self.state();
        self.retain_in(&mut state, (identity, None), digest, facts);
    }

    fn retain_in(
        &self,
        state: &mut FactsState,
        identity: FactKey,
        digest: u64,
        facts: Arc<DeclAnnotations>,
    ) {
        let bytes = facts.bytes();
        if bytes > self.budget.max_bytes || self.budget.max_entries == 0 {
            return;
        }
        if let Some(previous) = state.entries.remove(&identity) {
            state.bytes = state.bytes.saturating_sub(previous.facts.bytes());
            state.order.retain(|key| key != &identity);
        }
        while !state.entries.is_empty()
            && (state.entries.len() >= self.budget.max_entries
                || bytes > self.budget.max_bytes.saturating_sub(state.bytes))
        {
            let Some(oldest) = state.order.pop_front() else {
                break;
            };
            if let Some(entry) = state.entries.remove(&oldest) {
                state.bytes = state.bytes.saturating_sub(entry.facts.bytes());
            }
        }
        state.bytes += bytes;
        state.order.push_back(identity.clone());
        state.entries.insert(identity, FactsEntry { digest, facts });
    }

    /// How many fact sets the holder retains.
    pub fn len(&self) -> usize {
        self.state().entries.len()
    }

    /// Whether the holder retains no facts.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The approximate bytes the holder retains.
    pub fn bytes(&self) -> usize {
        self.state().bytes
    }

    pub(crate) fn extractions(&self) -> usize {
        self.state().extractions
    }

    #[cfg(all(test, debug_assertions))]
    pub(crate) fn scans(&self) -> usize {
        self.state().scans
    }

    #[cfg(all(test, debug_assertions))]
    pub(crate) fn scanned_bytes(&self) -> usize {
        self.state().scanned_bytes
    }

    pub(crate) fn pinned_bytes(&self) -> usize {
        let mut state = self.state();
        state.pins.retain(|(facts, _)| facts.strong_count() > 0);
        state
            .pins
            .iter()
            .filter_map(|(facts, bytes)| facts.upgrade().map(|facts| (facts, *bytes)))
            .filter(|(facts, _)| {
                let cached = state
                    .entries
                    .values()
                    .any(|entry| Arc::ptr_eq(&entry.facts, facts));
                Arc::strong_count(facts) > if cached { 2 } else { 1 }
            })
            .map(|(_, bytes)| bytes)
            .sum()
    }

    pub(crate) fn invalidate(&self, roots: &[PathBuf]) {
        let mut state = self.state();
        state
            .entries
            .retain(|identity, _| !roots.iter().any(|root| identity.0.module.starts_with(root)));
        state
            .order
            .retain(|identity| !roots.iter().any(|root| identity.0.module.starts_with(root)));
        state.bytes = state
            .entries
            .values()
            .map(|entry| entry.facts.bytes())
            .sum();
        state.pins.retain(|(facts, _)| facts.strong_count() > 0);
    }

    /// How many consumers (clones, including this one) share the holder.
    pub fn consumers(&self) -> usize {
        Arc::strong_count(&self.inner)
    }

    /// A weak probe for proving that the last consumer's drop frees the holder
    /// (the cleanup contract), instead of leaving its facts in a global.
    pub fn weak(&self) -> AnnotationFactsWeak {
        AnnotationFactsWeak(Arc::downgrade(&self.inner))
    }

    fn state(&self) -> MutexGuard<'_, FactsState> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// A weak probe over an [`AnnotationFacts`] holder.
#[derive(Clone, Debug)]
pub struct AnnotationFactsWeak(Weak<Mutex<FactsState>>);

impl AnnotationFactsWeak {
    /// Whether the holder is still alive (some consumer still holds it).
    pub fn is_alive(&self) -> bool {
        self.0.strong_count() > 0
    }
}

/// The annotation facts of `declaration` in `text`: every leading `/** … */`
/// block, unmerged, with the parts that could not be read.
///
/// This is the one parser of a declaration's leading documentation; the display
/// projection ([`super::docs::extract_doc`]) and every applicability read are
/// derived from its result.
pub(super) fn leading_annotations(text: &str, declaration: TextRange) -> DeclAnnotations {
    LeadingScan::read(text, declaration).into_facts()
}

/// The leading-block scan of one declaration: the blocks, the parts that could
/// not be read, and the digest of both (bytes, source offsets and malformed
/// text/reasons) that identifies the generation for [`AnnotationFacts`].
struct LeadingScan {
    blocks: Vec<AnnotationBlock>,
    malformed: Vec<MalformedAnnotation>,
    complete: bool,
    digest: u64,
    #[cfg(debug_assertions)]
    scanned_bytes: usize,
}

impl LeadingScan {
    fn read(text: &str, declaration: TextRange) -> LeadingScan {
        let at = usize::from(declaration.start()).min(text.len());
        let ranges = super::docs::leading_block_ranges(text, at);
        let mut malformed = Vec::new();
        let mut complete = true;
        if ranges.is_empty() {
            // No closed block leads the declaration. A `/**` with no `*/` after
            // it is the corrupt case (`fontColor(…);` before a block is the
            // normal boundary, not an unterminated block).
            let prefix = text[..at].trim_end();
            if let Some(open) = prefix.rfind("/**")
                && prefix[open..].rfind("*/").is_none()
            {
                malformed.push(MalformedAnnotation {
                    range: range_of(open, prefix.len()),
                    reason: MalformedReason::UnterminatedBlock,
                    text: prefix[open..].to_string(),
                });
                complete = false;
            }
        }
        // The digest identifies the fact set's *generation*, not merely its
        // text: every fact carries a source range, so two snapshots that shift
        // the same block to a new offset must not share a cached fact set. The
        // declaration's own offset is part of the key too, because a corrupt
        // leading `/**` still records a range.
        let mut hasher = Sha256::new();
        hasher.update((at as u64).to_le_bytes());
        let mut blocks = Vec::new();
        let mut entries = 0usize;
        let mut bytes = 0usize;
        #[cfg(debug_assertions)]
        let mut scanned_bytes = 0usize;
        for (index, range) in ranges.into_iter().enumerate() {
            hasher.update((usize::from(range.start()) as u64).to_le_bytes());
            let length = usize::from(range.end()).saturating_sub(usize::from(range.start()));
            #[cfg(debug_assertions)]
            {
                scanned_bytes = scanned_bytes.saturating_add(length);
            }
            if index >= MAX_ANNOTATION_BLOCKS || bytes.saturating_add(length) > MAX_ANNOTATION_BYTES
            {
                malformed.push(MalformedAnnotation {
                    range,
                    reason: MalformedReason::BudgetExhausted,
                    text: String::new(),
                });
                complete = false;
                break;
            }
            bytes += length;
            let start = usize::from(range.start());
            let Some(block_text) = text.get(start..usize::from(range.end())) else {
                continue;
            };
            hasher.update(block_text.as_bytes());
            let parsed = parse_block(range, block_text, entries);
            entries += parsed.kept;
            if parsed.overflowed {
                complete = false;
            }
            malformed.extend(parsed.problems);
            blocks.push(parsed.block);
        }
        // The unreadable parts are facts too: an unterminated `/**` records a
        // range and its text, and a same-length rewrite of that text is a new
        // generation. Without this, a corrupt block that keeps the declaration
        // offset and length would hit the stale cached fact set.
        for malformed in &malformed {
            hasher.update([malformed.reason.code()]);
            hasher.update((usize::from(malformed.range.start()) as u64).to_le_bytes());
            hasher.update((usize::from(malformed.range.end()) as u64).to_le_bytes());
            hasher.update(malformed.text.as_bytes());
        }
        let digest = u64::from_le_bytes(
            hasher.finalize()[..8]
                .try_into()
                .expect("sha256 always yields at least eight bytes"),
        );
        // Any unreadable part makes the fact set incomplete: a consumer must
        // not read the missing half as "no such marker".
        let complete = complete && malformed.is_empty();
        LeadingScan {
            blocks,
            malformed,
            complete,
            digest,
            #[cfg(debug_assertions)]
            scanned_bytes,
        }
    }

    fn into_facts(self) -> DeclAnnotations {
        DeclAnnotations {
            blocks: self.blocks,
            malformed: self.malformed,
            complete: self.complete,
        }
    }
}

/// The outcome of parsing one block.
struct BlockParse {
    block: AnnotationBlock,
    problems: Vec<MalformedAnnotation>,
    overflowed: bool,
    /// How many entries this block contributed (the declaration-wide bound is
    /// shared across the blocks of one declaration).
    kept: usize,
}

fn parse_block(range: TextRange, text: &str, already: usize) -> BlockParse {
    let mut block = AnnotationBlock {
        range,
        version: None,
        description: Vec::new(),
        entries: Vec::new(),
    };
    let mut problems = Vec::new();
    let mut overflowed = false;
    let inner = text
        .strip_prefix("/**")
        .and_then(|rest| rest.strip_suffix("*/"))
        .unwrap_or(text);
    // `inner` starts after the `/**` opener, so the first line's absolute
    // offset is three bytes into the block; the tag ranges would otherwise all
    // point three bytes before the text they name.
    let mut offset = usize::from(range.start()) + "/**".len();
    let mut kept = 0usize;
    for piece in inner.split_inclusive('\n') {
        let line = piece.strip_suffix('\n').unwrap_or(piece);
        let line_start = offset;
        offset += piece.len();
        let cleaned = clean_line(line);
        // The tag's own span starts at its `@`, not at the line's comment
        // decoration, so a fact points at the marker a reader can find.
        let tag_start = line_start + line.find('@').unwrap_or(0);
        let Some(rest) = cleaned.strip_prefix('@') else {
            if block.entries.is_empty() {
                block.description.push(cleaned);
            } else if !cleaned.is_empty()
                && let Some(last) = block.entries.last_mut()
            {
                last.continuation.push(cleaned);
            }
            continue;
        };
        if already + kept >= MAX_ANNOTATION_ENTRIES {
            problems.push(MalformedAnnotation {
                range: range_of(tag_start, offset),
                reason: MalformedReason::BudgetExhausted,
                text: cleaned.clone(),
            });
            overflowed = true;
            continue;
        }
        kept += 1;
        let (name, value) = split_tag(rest);
        if name.is_empty() {
            problems.push(MalformedAnnotation {
                range: range_of(tag_start, offset),
                reason: MalformedReason::MissingTagName,
                text: cleaned,
            });
            continue;
        }
        if value.len() > MAX_ANNOTATION_VALUE_BYTES {
            problems.push(MalformedAnnotation {
                range: range_of(tag_start, offset),
                reason: MalformedReason::OversizedValue,
                text: cleaned,
            });
            continue;
        }
        let split = split_tag_value(&value);
        let qualifier_unreadable = split.malformed_qualifier.is_some();
        if let Some(malformed) = split.malformed_qualifier {
            problems.push(MalformedAnnotation {
                range: range_of(tag_start, offset),
                reason: MalformedReason::UnparsableQualifier,
                text: malformed,
            });
        }
        let kind = AnnotationKind::of(&name);
        if kind == AnnotationKind::Since {
            match (ApiVersion::parse(&split.value), block.version) {
                (Some(version), None) => block.version = Some(version),
                (Some(version), Some(existing)) if version != existing => {
                    problems.push(MalformedAnnotation {
                        range: range_of(tag_start, offset),
                        reason: MalformedReason::ConflictingSince,
                        text: split.value.clone(),
                    });
                }
                _ => {}
            }
        }
        block.entries.push(AnnotationEntry {
            name,
            kind,
            value: split.value,
            continuation: Vec::new(),
            qualifier: split.qualifier,
            qualifier_unreadable,
            range: range_of(tag_start, offset),
        });
    }
    BlockParse {
        block,
        problems,
        overflowed,
        kept,
    }
}

fn range_of(start: usize, end: usize) -> TextRange {
    TextRange::new((start as u32).into(), (end as u32).into())
}

/// One comment line without its decoration: leading whitespace and the `*`
/// gutter, then surrounding whitespace.
pub(super) fn clean_line(line: &str) -> String {
    let line = line.trim_start();
    let line = line.strip_prefix('*').unwrap_or(line);
    line.trim().to_string()
}

/// Split `name rest` after `@`: the tag name (case preserved) and the trimmed
/// rest of the line.
pub(super) fn split_tag(rest: &str) -> (String, String) {
    let end = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    (rest[..end].to_string(), rest[end..].trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Parse `docs` as the leading documentation of one declaration.
    fn parse(docs: &str) -> DeclAnnotations {
        let text = format!("{docs}declare function f(): void;\n");
        let start = docs.len();
        leading_annotations(
            &text,
            TextRange::new((start as u32).into(), (text.len() as u32).into()),
        )
    }

    fn level(value: u32) -> ApiVersion {
        ApiVersion {
            major: value,
            minor: 0,
            patch: 0,
        }
    }

    fn known<'a>(device: &'a str, caps: &'a BTreeSet<String>) -> DeviceFacts<'a> {
        DeviceFacts::Known {
            device,
            syscaps: caps,
        }
    }

    fn caps(values: &[&str]) -> BTreeSet<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    #[test]
    fn throws_claims_keep_their_declaration_and_version_block() {
        let facts = parse(concat!(
            "/** @since 10 */\n",
            "/**\n * @since 11\n * @throws {BusinessError} - Invalid argument\n */\n",
        ));
        let claims: Vec<_> = facts.throws().collect();
        let [(block, claim)] = claims.as_slice() else {
            panic!("expected one exception, got {claims:?}");
        };
        assert_eq!(*block, 1);
        assert_eq!(facts.blocks[*block].version, Some(level(11)));
        assert_eq!(claim.value, "{BusinessError} - Invalid argument");
        assert!(!claim.kind.is_applicability());
        assert_eq!(
            parse("/** See @throws for an example. */\n")
                .throws()
                .count(),
            0
        );
    }

    #[test]
    fn a_block_keeps_its_own_version_and_qualified_tags() {
        let facts = parse(
            "/**\n * First.\n * @since 9\n * @syscap SystemCapability.Example.Core\n */\n\
             /**\n * Second.\n * @since 10\n * @syscap SystemCapability.Example.Core\n \
             * @syscap SystemCapability.Example.Extra [since 18]\n \
             * @atomicservice [since 11]\n * @crossplatform [since12]\n */\n",
        );
        assert!(facts.complete);
        assert_eq!(facts.blocks.len(), 2, "blocks are kept unmerged");
        assert_eq!(facts.blocks[0].version, Some(level(9)));
        assert_eq!(facts.blocks[1].version, Some(level(10)));
        let syscaps = facts.syscaps();
        assert_eq!(syscaps.len(), 3);
        // The first block's claim starts at the block's own version; the
        // qualified claim keeps its own start even though its block is `@since
        // 10` — no max/min of the `@since` values is taken.
        assert_eq!(syscaps[0].range, VersionRange::from(level(9)));
        assert_eq!(syscaps[2].range.from, level(18));
        assert_eq!(syscaps[2].block, 1);
        let atomic = facts.atomic_service();
        assert_eq!(
            atomic,
            TagSupport::Present(vec![VersionRange::from(level(11))])
        );
        assert_eq!(
            facts.blocks[1]
                .entries
                .iter()
                .find(|entry| entry.kind == AnnotationKind::Crossplatform)
                .and_then(|entry| entry.qualifier)
                .map(|range| range.from),
            Some(level(12)),
            "the unspaced `[since12]` the SDK also writes is read"
        );
    }

    #[test]
    fn an_unqualified_tag_takes_its_blocks_version_and_keeps_its_source_range() {
        let docs = "/**\n * @since 9\n * @syscap SystemCapability.Example.Core\n */\n";
        let text = format!("{docs}declare function f(): void;\n");
        let facts = leading_annotations(
            &text,
            TextRange::new((docs.len() as u32).into(), (text.len() as u32).into()),
        );
        assert_eq!(
            facts.entry_range(0, &facts.blocks[0].entries[0]),
            Some(VersionRange::from(level(9)))
        );
        // The block range and every tag range are spans of the declaration
        // file's own text, so a fact can be traced back to the SDK bytes.
        let block_start = usize::from(facts.blocks[0].range.start());
        assert_eq!(&text[block_start..block_start + 3], "/**");
        for (index, entry) in facts.entries() {
            let start = usize::from(entry.range.start());
            assert_eq!(
                text[start..].chars().next(),
                Some('@'),
                "entry {index} `{}` starts at its own `@`",
                entry.name
            );
            let end = usize::from(entry.range.end());
            assert!(end > start && end <= text.len());
        }
    }

    #[test]
    fn version_formats_are_read_like_the_reference_toolchain() {
        assert_eq!(ApiVersion::parse("12"), Some(level(12)));
        assert_eq!(
            ApiVersion::parse("26.0.0"),
            Some(ApiVersion {
                major: 26,
                minor: 0,
                patch: 0
            })
        );
        // The vendor `platformVersion(apiVersion)` spelling takes the
        // parenthesised API level (the pinned SyscapChecker's own rule).
        assert_eq!(ApiVersion::parse("5.0.0(12)"), Some(level(12)));
        assert_eq!(ApiVersion::parse("since11"), None);
        assert_eq!(ApiVersion::parse("v12"), None);
        assert_eq!(ApiVersion::parse("12.0.0.1"), None);
        assert_eq!(
            VersionRange::parse_qualifier("[since 9 - 11]"),
            Some(VersionRange {
                from: level(9),
                to: Some(level(11))
            })
        );
        // A JSON list is a value, not a `since` qualifier.
        assert_eq!(VersionRange::parse_qualifier("[\"liteWearable\"]"), None);
    }

    #[test]
    fn unknown_tags_and_malformed_parts_are_observable() {
        let facts = parse(
            "/**\n * @since 9\n * @xcustom some value\n * @atomicservice [since abc]\n * @ 10\n */\n",
        );
        let unknown = facts.unknown_tags();
        assert_eq!(unknown.len(), 1);
        assert_eq!(unknown[0].1.name, "xcustom");
        assert_eq!(unknown[0].1.value, "some value");
        let reasons: Vec<MalformedReason> =
            facts.malformed.iter().map(|part| part.reason).collect();
        assert!(reasons.contains(&MalformedReason::UnparsableQualifier));
        assert!(reasons.contains(&MalformedReason::MissingTagName));
        assert!(
            !facts.complete,
            "an unreadable tag makes the facts incomplete"
        );
        // The readable entries are still there: an unreadable sibling never
        // erases a fact.
        assert!(facts.since_values().contains(&"9"));
    }

    #[test]
    fn a_conflicting_second_since_is_reported() {
        let facts = parse("/**\n * @since 9\n * @since 11\n */\n");
        assert_eq!(facts.blocks.len(), 1);
        assert_eq!(facts.blocks[0].version, Some(level(9)));
        assert!(
            facts
                .malformed
                .iter()
                .any(|part| part.reason == MalformedReason::ConflictingSince)
        );
        // Both `@since` values stay observable; the display projection keeps
        // them as two values.
        assert_eq!(facts.since_values(), vec!["9", "11"]);
    }

    #[test]
    fn a_truncated_block_and_its_declaration_are_not_read_as_absent() {
        let text = "/**\n * Unterminated.\n * @since 9\ndeclare function f(): void;\n";
        let start = text.find("declare").expect("declaration");
        let facts = leading_annotations(
            text,
            TextRange::new((start as u32).into(), (text.len() as u32).into()),
        );
        assert!(facts.blocks.is_empty());
        assert_eq!(facts.malformed.len(), 1);
        assert_eq!(
            facts.malformed[0].reason,
            MalformedReason::UnterminatedBlock
        );
        assert!(!facts.complete);
        assert_eq!(
            facts.support(&SupportQuery {
                api_level: level(9),
                model: None,
                device: DeviceFacts::NoMapping,
            }),
            Support::Unknown(Unknown::FactsIncomplete)
        );
    }

    #[test]
    fn the_scan_is_bounded_and_reports_the_bound() {
        let mut docs = String::new();
        for index in 0..MAX_ANNOTATION_BLOCKS + 4 {
            docs.push_str(&format!("/**\n * @since {}\n */\n", 9 + index));
        }
        let facts = parse(&docs);
        assert!(facts.blocks.len() <= MAX_ANNOTATION_BLOCKS);
        assert!(
            facts
                .malformed
                .iter()
                .any(|part| part.reason == MalformedReason::BudgetExhausted)
        );
        assert!(!facts.complete);
        // The blocks that were read are still answerable.
        assert!(!facts.blocks.is_empty());
    }

    #[test]
    fn an_oversized_value_is_refused_without_inventing_one() {
        let long = "x".repeat(MAX_ANNOTATION_VALUE_BYTES + 1);
        let facts = parse(&format!("/**\n * @since 9\n * @syscap {long}\n */\n"));
        assert!(facts.syscaps().is_empty());
        assert!(
            facts
                .malformed
                .iter()
                .any(|part| part.reason == MalformedReason::OversizedValue)
        );
        assert!(!facts.complete);
    }

    #[test]
    fn atomic_service_is_support_not_exclusivity() {
        let facts = parse(
            "/**\n * @since 10\n * @syscap SystemCapability.Example.Core\n \
             * @atomicservice [since 11]\n */\n",
        );
        let device_caps = caps(&["SystemCapability.Example.Core"]);
        // Level 10: the marker's own qualifier starts at 11, so it is not a
        // support fact here — and it does not hide the API either.
        let at_ten = facts.support(&SupportQuery {
            api_level: level(10),
            model: None,
            device: known("tablet", &device_caps),
        });
        assert_eq!(
            at_ten,
            Support::Supported(Supported {
                block: 0,
                since: level(10),
                atomic_service: false,
            })
        );
        let at_eleven = facts.support(&SupportQuery {
            api_level: level(11),
            model: None,
            device: known("tablet", &device_caps),
        });
        assert!(matches!(
            at_eleven,
            Support::Supported(Supported {
                atomic_service: true,
                ..
            })
        ));
        // A declaration WITHOUT the marker is still supported: the marker is a
        // positive support fact, not an exclusive one.
        let plain = parse("/**\n * @since 10\n */\n");
        assert_eq!(plain.atomic_service(), TagSupport::Absent);
        assert_eq!(
            plain.support(&SupportQuery {
                api_level: level(10),
                model: None,
                device: known("tablet", &device_caps),
            }),
            Support::Supported(Supported {
                block: 0,
                since: level(10),
                atomic_service: false,
            })
        );
    }

    #[test]
    fn stage_only_and_system_api_are_real_restrictions() {
        let facts = parse(
            "/**\n * @since 9\n * @stagemodelonly\n * @syscap SystemCapability.Example.Core\n */\n",
        );
        let device_caps = caps(&["SystemCapability.Example.Core"]);
        assert_eq!(
            facts.support(&SupportQuery {
                api_level: level(9),
                model: Some(AppModel::Fa),
                device: known("tablet", &device_caps),
            }),
            Support::Unsupported(Unsupported::ModelMismatch {
                required: AppModel::Stage
            })
        );
        assert_eq!(
            facts.support(&SupportQuery {
                api_level: level(9),
                model: None,
                device: known("tablet", &device_caps),
            }),
            Support::Unknown(Unknown::ModelUndeclared)
        );
        assert!(matches!(
            facts.support(&SupportQuery {
                api_level: level(9),
                model: Some(AppModel::Stage),
                device: known("tablet", &device_caps),
            }),
            Support::Supported(_)
        ));

        let system = parse("/**\n * @since 9\n * @systemapi\n */\n");
        assert_eq!(
            system.support(&SupportQuery {
                api_level: level(9),
                model: Some(AppModel::Stage),
                device: DeviceFacts::NoMapping,
            }),
            Support::Unsupported(Unsupported::SystemApiOnly)
        );
    }

    #[test]
    fn a_missing_device_mapping_is_unknown_not_unsupported() {
        let facts = parse("/**\n * @since 9\n * @syscap SystemCapability.Example.Extra\n */\n");
        assert_eq!(
            facts.support(&SupportQuery {
                api_level: level(9),
                model: None,
                device: DeviceFacts::NoMapping,
            }),
            Support::Unknown(Unknown::NoDeviceMapping)
        );
        assert_eq!(
            facts.support(&SupportQuery {
                api_level: level(9),
                model: None,
                device: DeviceFacts::Undeclared { device: "car" },
            }),
            Support::Unknown(Unknown::DeviceUndeclared {
                device: "car".to_string()
            })
        );
        let device_caps = caps(&["SystemCapability.Example.Core"]);
        assert_eq!(
            facts.support(&SupportQuery {
                api_level: level(9),
                model: None,
                device: known("tablet", &device_caps),
            }),
            Support::Unsupported(Unsupported::SysCapMissing {
                capability: "SystemCapability.Example.Extra".to_string(),
                device: "tablet".to_string(),
            })
        );
    }

    #[test]
    fn a_superseded_blocks_unqualified_capability_does_not_apply() {
        // The v18 block replaces the v9 block's shape; only a claim with its
        // own qualifier survives its block being superseded.
        let facts = parse(
            "/**\n * @since 9\n * @syscap SystemCapability.Example.Old\n */\n\
             /**\n * @since 18\n * @syscap SystemCapability.Example.New\n */\n",
        );
        let device_caps = caps(&["SystemCapability.Example.New"]);
        assert_eq!(
            facts.support(&SupportQuery {
                api_level: level(20),
                model: None,
                device: known("tablet", &device_caps),
            }),
            Support::Supported(Supported {
                block: 1,
                since: level(18),
                atomic_service: false,
            }),
            "the superseded block's unqualified claim is not a requirement"
        );
        // The declaration-wide view still reports every claim the SDK wrote.
        assert_eq!(facts.syscaps().len(), 2);
    }

    #[test]
    fn reserved_devices_are_read_from_the_sdks_own_list() {
        let facts = parse(
            "/**\n * @since 9\n * @reserved [\"liteWearable\"]\n              * @reserved [\"tv\", \"wearable\"] [since 11]\n */\n",
        );
        assert_eq!(
            facts.reserved_devices(),
            vec!["liteWearable", "tv", "wearable"],
            "the SDK's own JSON list is the only source of a reserved device"
        );
        let device_caps = caps(&["SystemCapability.Example.Core"]);
        // The unqualified `@reserved ["liteWearable"]` starts with its block
        // (`@since 9`); the qualified `["tv", "wearable"]` starts at 11.
        assert_eq!(
            facts.support(&SupportQuery {
                api_level: level(9),
                model: None,
                device: known("liteWearable", &device_caps),
            }),
            Support::Unsupported(Unsupported::ReservedDevice {
                device: "liteWearable".to_string()
            })
        );
        for device in ["tv", "wearable"] {
            assert!(
                matches!(
                    facts.support(&SupportQuery {
                        api_level: level(9),
                        model: None,
                        device: known(device, &device_caps),
                    }),
                    Support::Supported(_)
                ),
                "`{device}` is reserved only from the qualifier's version 11"
            );
            assert_eq!(
                facts.support(&SupportQuery {
                    api_level: level(11),
                    model: None,
                    device: known(device, &device_caps),
                }),
                Support::Unsupported(Unsupported::ReservedDevice {
                    device: device.to_string()
                }),
                "the `[since 11]` qualifier starts the reservation at 11"
            );
        }
        assert!(matches!(
            facts.support(&SupportQuery {
                api_level: level(9),
                model: None,
                device: known("tablet", &device_caps),
            }),
            Support::Supported(_)
        ));
        assert_eq!(
            facts.support(&SupportQuery {
                api_level: level(11),
                model: None,
                device: DeviceFacts::Incomplete {
                    device: "wearable",
                    syscaps: &device_caps,
                },
            }),
            Support::Unsupported(Unsupported::ReservedDevice {
                device: "wearable".to_string()
            }),
            "the reservation is a device fact, independent of capability completeness"
        );
    }

    #[test]
    fn a_malformed_declaration_is_unknown_not_supported() {
        // An unreadable part could have carried the deciding marker, so no
        // positive answer is derived from the readable half.
        let facts = parse("/**\n * @since 9\n * @syscap [since abc]\n */\n");
        assert!(!facts.complete);
        assert_eq!(
            facts.support(&SupportQuery {
                api_level: level(9),
                model: None,
                device: DeviceFacts::NoMapping,
            }),
            Support::Unknown(Unknown::FactsIncomplete)
        );
    }

    #[test]
    fn a_block_below_the_asked_level_is_the_one_read() {
        // The SDK's per-version repetition: at 9 the first block applies, at 18
        // the second. 20 must read the second, not a merge of both.
        let facts = parse(
            "/**\n * @since 9\n * @syscap SystemCapability.Example.Core\n */\n\
             /**\n * @since 18\n * @syscap SystemCapability.Example.New\n */\n",
        );
        let device_caps = caps(&["SystemCapability.Example.Core"]);
        assert!(matches!(
            facts.support(&SupportQuery {
                api_level: level(9),
                model: None,
                device: known("tablet", &device_caps),
            }),
            Support::Supported(Supported { block: 0, .. })
        ));
        assert_eq!(
            facts.support(&SupportQuery {
                api_level: level(20),
                model: None,
                device: known("tablet", &device_caps),
            }),
            Support::Unsupported(Unsupported::SysCapMissing {
                capability: "SystemCapability.Example.New".to_string(),
                device: "tablet".to_string(),
            })
        );
        assert_eq!(
            facts.support(&SupportQuery {
                api_level: level(8),
                model: None,
                device: known("tablet", &device_caps),
            }),
            Support::Unsupported(Unsupported::NoBlockAtLevel)
        );
    }

    fn identity(path: &str) -> DeclIdentity {
        DeclIdentity {
            module: path_key(std::path::Path::new(path)),
            path: vec![0],
            kind: ItemKind::Function,
            name: Some("f".to_string()),
        }
    }

    #[test]
    fn facts_are_cached_by_identity_and_invalidated_by_the_block_digest() {
        let identity = identity("/cache/@ohos.example.d.ts");
        let holder = AnnotationFacts::default();
        let first_text = "/**\n * @since 9\n */\ndeclare function f(): void;\n";
        let start = first_text.find("declare").expect("declaration");
        let range = TextRange::new((start as u32).into(), (first_text.len() as u32).into());
        let first = holder.declarations(&identity, first_text, range);
        assert_eq!(first.since_values(), vec!["9"]);
        assert_eq!(holder.len(), 1);
        // The same declaration text is one cache hit.
        let again = holder.declarations(&identity, first_text, range);
        assert!(Arc::ptr_eq(&first, &again));
        // An edited documentation block under the same identity is a different
        // generation and must not answer the stale facts.
        let edited_text = "/**\n * @since 18\n */\ndeclare function f(): void;\n";
        let edited = holder.declarations(&identity, edited_text, range);
        assert_eq!(edited.since_values(), vec!["18"]);
        assert!(!Arc::ptr_eq(&first, &edited));
        assert_eq!(holder.len(), 1, "the superseded generation is replaced");
    }

    #[cfg(debug_assertions)]
    #[test]
    fn parse_backed_hits_do_not_rescan_leading_blocks() {
        let identity = identity("/cache/@ohos.parse-keyed.d.ts");
        let holder = AnnotationFacts::default();
        let text = "/**\n * @since 9\n */\ndeclare function f(): void;\n";
        let file = crate::text::FileText::new(Arc::from(text));
        let range = TextRange::new(
            (text.find("declare").expect("declaration") as u32).into(),
            (text.len() as u32).into(),
        );
        let config = crate::syntax::ParseConfig::typescript();

        let first = holder.declarations_for_parse(&identity, &file, range, config);
        assert_eq!(first.since_values(), vec!["9"]);
        assert_eq!(holder.scans(), 1);
        let scanned_bytes = holder.scanned_bytes();

        let second = holder.declarations_for_parse(&identity, &file, range, config);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(
            holder.scans(),
            1,
            "the full-file generation key proves the hit without a second scan"
        );
        assert_eq!(holder.scanned_bytes(), scanned_bytes);

        let changed_text = text.replacen("@since 9", "@since 18", 1);
        let changed_file = crate::text::FileText::new(Arc::from(changed_text));
        let changed = holder.declarations_for_parse(&identity, &changed_file, range, config);
        assert!(!Arc::ptr_eq(&first, &changed));
        assert_eq!(changed.since_values(), vec!["18"]);
        assert_eq!(
            holder.scans(),
            2,
            "a new full-file digest must not answer the previous generation"
        );
    }

    #[test]
    fn a_shifted_block_is_a_new_cache_generation_because_facts_carry_ranges() {
        let identity = identity("/cache/@ohos.shifted.d.ts");
        let holder = AnnotationFacts::default();
        // The block text is byte-identical; only its offset changes, exactly as
        // when an edit above the declaration shifts every following line.
        let before =
            "declare function f(): void;\n/**\n * @since 9\n */\ndeclare function g(): void;\n";
        let before_start = before.find("/**").expect("block");
        let before_decl = before.rfind("declare function g").expect("declaration");
        let first = holder.declarations(
            &identity,
            before,
            TextRange::new((before_decl as u32).into(), (before.len() as u32).into()),
        );
        let after = format!("/* a new leading comment shifts every following line */\n{before}");
        let after_start = after.find("/**").expect("block");
        let after_decl = after.rfind("declare function g").expect("declaration");
        let second = holder.declarations(
            &identity,
            &after,
            TextRange::new((after_decl as u32).into(), (after.len() as u32).into()),
        );
        assert_ne!(
            before_start, after_start,
            "the fixture really shifts the block"
        );
        assert!(
            !Arc::ptr_eq(&first, &second),
            "a shifted block is a new generation: the cached ranges would be stale"
        );
        assert_eq!(
            usize::from(second.blocks[0].range.start()),
            after_start,
            "the returned facts carry the new source range"
        );
        assert_eq!(holder.len(), 1, "the superseded generation is replaced");
    }

    #[test]
    fn a_same_length_corrupt_rewrite_is_a_new_cache_generation() {
        let identity = identity("/cache/@ohos.corrupt.d.ts");
        let holder = AnnotationFacts::default();
        let declaration_range = |text: &str| {
            let start = text.find("declare").expect("declaration");
            TextRange::new((start as u32).into(), (text.len() as u32).into())
        };
        // No `*/` closes the block, so the scan records an unterminated-block
        // fact. Both texts have exactly the same length and declaration offset.
        let first_text = "/** aaa\ndeclare function f(): void;\n";
        let first = holder.declarations(&identity, first_text, declaration_range(first_text));
        assert_eq!(first.malformed.len(), 1);
        assert_eq!(first.malformed[0].text, "/** aaa");
        let second_text = "/** bbb\ndeclare function f(): void;\n";
        assert_eq!(first_text.len(), second_text.len());
        let second = holder.declarations(&identity, second_text, declaration_range(second_text));
        assert_eq!(second.malformed[0].text, "/** bbb");
        assert!(
            !Arc::ptr_eq(&first, &second),
            "the corrupt text is part of the generation, even at the same length"
        );
        assert_eq!(holder.len(), 1, "the superseded generation is replaced");
    }

    #[test]
    fn an_unreadable_qualifier_is_not_replaced_by_the_block_version() {
        let facts =
            parse("/**\n * @since 9\n * @syscap SystemCapability.Example.Core [since abc]\n */\n");
        assert!(
            facts
                .malformed
                .iter()
                .any(|part| part.reason == MalformedReason::UnparsableQualifier),
            "the unreadable qualifier is reported"
        );
        assert!(!facts.complete);
        assert!(
            facts.syscaps().is_empty(),
            "an unreadable `[since …]` must not fall back to the block's @since"
        );
        assert!(
            matches!(
                facts.support(&SupportQuery {
                    api_level: level(9),
                    model: None,
                    device: DeviceFacts::NoMapping,
                }),
                Support::Unknown(Unknown::FactsIncomplete)
            ),
            "the incomplete facts cannot support a positive answer"
        );
    }

    #[test]
    fn no_leading_block_is_unknown_not_unsupported() {
        let facts = parse("");
        assert!(facts.is_empty());
        assert!(facts.complete, "no block is not a corrupt parse");
        assert_eq!(
            facts.support(&SupportQuery {
                api_level: level(9),
                model: None,
                device: DeviceFacts::NoMapping,
            }),
            Support::Unknown(Unknown::NoAnnotations),
            "missing metadata is unknown, never explicitly unsupported"
        );
    }

    #[test]
    fn the_last_consumer_drop_frees_the_facts_and_the_budget_reclaims() {
        let identity = |path: &str| identity(path);
        let holder = AnnotationFacts::with_budget(FactsBudget {
            max_entries: 1,
            max_bytes: MAX_CACHED_ANNOTATION_BYTES,
        });
        let text = "/**\n * @since 9\n */\ndeclare function f(): void;\n";
        let range = TextRange::new(
            (text.find("declare").expect("declaration") as u32).into(),
            (text.len() as u32).into(),
        );
        holder.declarations(&identity("/first.d.ts"), text, range);
        holder.declarations(&identity("/second.d.ts"), text, range);
        assert_eq!(holder.len(), 1, "the oldest entry is evicted");
        assert_eq!(holder.consumers(), 1);
        let weak = holder.weak();
        assert!(weak.is_alive());
        let shared = holder.clone();
        assert_eq!(holder.consumers(), 2);
        drop(shared);
        assert!(weak.is_alive(), "one consumer still holds the facts");
        drop(holder);
        assert!(
            !weak.is_alive(),
            "the last consumer's drop frees the holder and every cached fact"
        );
    }
}
