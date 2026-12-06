//! System (`sys.*`) and rawfile (`$rawfile`) resources: their own identities,
//! their trusted inputs and the queries that link a reference to them.
//!
//! # Why these are a separate identity family
//!
//! An app resource is identified by [`ResourceId`](super::model::ResourceId)
//! (`app.<kind>.<name>`) and resolved through the dependency-merged
//! [`ResourceVisibility`](super::ResourceVisibility). A system resource and a
//! rawfile are **not** that identity:
//!
//! * `$r('sys.color.ohos_id_color_background')` names a resource the **SDK**
//!   declares, not the project; it has no scope, no qualifier variant and no
//!   dependency merge, and its answer must carry the SDK/API **provenance** it
//!   came from. A [`SysResourceId`] plus a [`SysResourceDecl`] own that fact.
//! * `$rawfile('assets/logo.png')` names a **file** under a module's
//!   `resources/rawfile` directory by its nested relative path; it is not a
//!   kind+name identity at all. A [`RawfileEntry`] owns it.
//!
//! They reuse the **same** frozen-input boundary
//! ([`ResourceInputs`](super::index::ResourceInputs)) and the same completeness
//! vocabulary ([`ResourceCompleteness`](super::model::ResourceCompleteness)) as
//! app resources, because the discipline — an unprovable input is *reported*,
//! never silently treated as "absent" — is the one this module already lives by.
//! They do **not** reuse the dependency-merged visibility: `$rawfile` has no
//! dependency semantics ( dependency merging is a declared
//! non-goal), and `sys.*` has no scope at all.
//!
//! # The trusted inputs, and honest degradation
//!
//! The inputs are built by the **state owner** from trusted sources — the SDK's
//! resource table for [`SysResourceInputs`] and the project's published
//! `rawfile` listing for [`build_rawfile_index`] — and this module only indexes
//! and queries them; it reads no file and starts no process.
//!
//! When the SDK surface was never published
//! ([`ResourceCompleteness::Missing`]), **no** `$r('sys.*')` reference is
//! reported missing: a missing SDK is not evidence that *every* system resource
//! is absent, and claiming so would be a mass false positive. The same rule
//! guards `$rawfile`: an absent `rawfile` directory or a listing that hit a
//! budget suppresses the missing diagnostic instead of inventing one. Only a
//! **complete** surface may say "absent".
//!
//! # What is deliberately not modelled
//!
//! Dynamic (`${...}`) and non-literal arguments, an absolute or escaping (`..`)
//! rawfile path, and dependency-merged rawfile are refused rather than guessed;
//! see [`parse_rawfile_reference`] and the feature-layer shadowing in
//! [`super::ets`].

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::config_lang::{ConfigDiagnostic, DiagnosticSeverity};
use crate::text::{TextPosition, TextRange};

use super::discover;
use super::ets::{RCall, ResourceRefParse, decode_literal};
use super::index::{ResourceIndex, ResourceInputs};
use super::model::{
    RCompletionItem, RCompletionOutcome, RHoverOutcome, ResourceCompleteness, ResourceLimits,
    ResourceRoot, ResourceScope,
};
use super::query::{call_covering, escape_segment, shift, source_to_decoded};
use super::visibility::ResourceVisibility;

// ---------------------------------------------------------------- sys identity

/// The type segment of a **system** resource identity: `sys.<kind>.<name>`.
///
/// This is the supported set of `$r('sys.<kind>.<name>')` kinds this slice
/// resolves. It is deliberately narrower than
/// [`ResourceKind`](super::model::ResourceKind): `sys.*` carries no
/// `intarray`/`strarray`/`theme`, and an unlisted spelling fails closed rather
/// than borrowing a nearby app kind. The set is documented and tested;
/// extending it is additive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SysResourceKind {
    Color,
    Float,
    Font,
    String,
    Symbol,
    Media,
}

impl SysResourceKind {
    /// Every system kind, in the stable order completion renders.
    pub const ALL: &'static [SysResourceKind] = &[
        SysResourceKind::Color,
        SysResourceKind::Float,
        SysResourceKind::Font,
        SysResourceKind::String,
        SysResourceKind::Symbol,
        SysResourceKind::Media,
    ];

    /// The lower-case spelling between `sys.` and the name.
    pub const fn name(self) -> &'static str {
        match self {
            SysResourceKind::Color => "color",
            SysResourceKind::Float => "float",
            SysResourceKind::Font => "font",
            SysResourceKind::String => "string",
            SysResourceKind::Symbol => "symbol",
            SysResourceKind::Media => "media",
        }
    }

    /// The kind a `sys.<kind>` segment names; `None` for an unknown or
    /// case-folded spelling, which then fails closed as a non-resource.
    pub fn from_key(key: &str) -> Option<SysResourceKind> {
        SysResourceKind::ALL
            .iter()
            .copied()
            .find(|kind| kind.name() == key)
    }
}

/// The identity of a system resource, independent of the SDK that declares it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SysResourceId {
    pub kind: SysResourceKind,
    pub name: String,
}

impl SysResourceId {
    pub fn new(kind: SysResourceKind, name: impl Into<String>) -> SysResourceId {
        SysResourceId {
            kind,
            name: name.into(),
        }
    }

    /// The canonical spelling `sys.<kind>.<name>`.
    pub fn display(&self) -> String {
        format!("sys.{}.{}", self.kind.name(), self.name)
    }
}

/// Where a system resource's declaration came from: the SDK identity and, when
/// the SDK carried one, the API level that provides it.
///
/// This is the provenance the acceptance requires `sys` resources to record. It
/// is a **label** the trusted input attaches at load time, never a value the
/// query reads off disk — an answer that lost the SDK it came from would be a
/// guess about which version a name is valid on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysProvenance {
    /// The SDK's stable identity (root basename + version marker), or a short
    /// fallback when the SDK was not resolvable.
    pub sdk: String,
    /// The compile SDK / API level the table was read at, when known.
    pub api: Option<u32>,
}

impl SysProvenance {
    /// A one-line stable spelling for hover: `HarmonyOS-SDK 5.0.0 (API 12)` or,
    /// with no API level, just the SDK identity.
    pub fn display(&self) -> String {
        match self.api {
            Some(api) => format!("{} (API {api})", self.sdk),
            None => self.sdk.clone(),
        }
    }
}

/// One system-resource declaration the SDK's trusted table contributed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysResourceDecl {
    pub id: SysResourceId,
    /// The SDK file that declares it, for "go to definition"; `None` when the
    /// table is a flattened list with no per-resource source location.
    pub file: Option<PathBuf>,
    /// The exact byte range of the name inside `file`, when the table carried
    /// one; empty otherwise.
    pub name_range: TextRange,
    /// The declared value's rendered text for hover, when the table carried one.
    pub value: Option<String>,
    /// The SDK/API this declaration was read from.
    pub provenance: SysProvenance,
}

/// The complete, IO-free system-resource input one index build reads.
///
/// The state owner's SDK loader is what opens the SDK's resource table and
/// publishes the declarations; this module only indexes them. `provenance`
/// labels the **whole** surface it came from, so an answer can name its source
/// even for a declaration the table located at no range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SysResourceInputs {
    pub provenance: SysProvenance,
    pub declarations: Vec<SysResourceDecl>,
    /// Reasons the caller already knows the table is short (an unreadable
    /// section, a per-file budget): folded into the sys index's completeness so
    /// a "not found" over a partial table never claims a definite absence.
    pub degraded: Vec<String>,
}

/// The system-resource index a [`ResourceIndex`] carries.
///
/// A `sys` identity is global — it belongs to the SDK, not to a module — so this
/// index has no visibility walk and no per-scope ranking; the "nearest scope"
/// question does not exist for a system resource.
#[derive(Debug, Clone)]
pub struct SysResourceIndex {
    by: BTreeMap<(SysResourceKind, String), Vec<SysResourceDecl>>,
    provenance: Option<SysProvenance>,
    completeness: ResourceCompleteness,
}

impl SysResourceIndex {
    /// The declaration this identity resolves to, `None` when the surface never
    /// declared it.
    pub fn resolve(&self, id: &SysResourceId) -> Option<&SysResourceDecl> {
        self.by.get(&(id.kind, id.name.clone()))?.first()
    }

    /// Every declaration of this identity (a multi-section table can list one
    /// name more than once); empty when none.
    pub fn variants(&self, id: &SysResourceId) -> &[SysResourceDecl] {
        self.by
            .get(&(id.kind, id.name.clone()))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// The distinct names of `kind` with their declaration counts, stable order.
    pub fn names_of(&self, kind: SysResourceKind) -> Vec<(&str, usize)> {
        let mut names: Vec<(&str, usize)> = self
            .by
            .iter()
            .filter(|((candidate, _), _)| *candidate == kind)
            .map(|((_, name), declarations)| (name.as_str(), declarations.len()))
            .collect();
        names.sort_unstable();
        names
    }

    /// The SDK/API the whole surface came from; `None` when no table was
    /// published at all.
    pub fn provenance(&self) -> Option<&SysProvenance> {
        self.provenance.as_ref()
    }

    pub fn completeness(&self) -> &ResourceCompleteness {
        &self.completeness
    }
}

/// Fold one published [`SysResourceInputs`] into a [`SysResourceIndex`], or say
/// the surface is [`ResourceCompleteness::Missing`] when none was.
///
/// Pure and total; a declaration count past
/// [`ResourceLimits::max_declarations`] truncates and reports itself `Partial`
/// rather than silently dropping names.
pub fn build_sys_index(
    inputs: Option<&SysResourceInputs>,
    limits: &ResourceLimits,
) -> SysResourceIndex {
    let Some(inputs) = inputs else {
        return SysResourceIndex {
            by: BTreeMap::new(),
            provenance: None,
            // A surface the load never published is *unknown*, not empty: an
            // answer that turns "not found" into a missing diagnostic over it
            // would report every system resource absent on a machine with no
            // SDK, the exact mass false positive the contract forbids.
            completeness: ResourceCompleteness::Missing,
        };
    };
    let mut by: BTreeMap<(SysResourceKind, String), Vec<SysResourceDecl>> = BTreeMap::new();
    let mut reasons = inputs.degraded.clone();
    for (count, declaration) in inputs.declarations.iter().enumerate() {
        if count >= limits.max_declarations {
            reasons.push(format!(
                "stopped at the {} system-resource declaration budget",
                limits.max_declarations
            ));
            break;
        }
        by.entry((declaration.id.kind, declaration.id.name.clone()))
            .or_default()
            .push(declaration.clone());
    }
    let completeness = if reasons.is_empty() {
        ResourceCompleteness::Complete
    } else {
        ResourceCompleteness::Partial { reasons }
    };
    SysResourceIndex {
        by,
        provenance: Some(inputs.provenance.clone()),
        completeness,
    }
}

// ------------------------------------------------------------- rawfile identity

/// One rawfile: a project file under `<module>/src/main/resources/rawfile/`,
/// addressed by its nested **relative** path (POSIX separators).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawfileEntry {
    /// The normalised relative path inside the rawfile directory, e.g.
    /// `assets/logo.png`. Never empty, never absolute, never escaping.
    pub rel_path: String,
    /// The absolute path of the file — the definition target the editor opens.
    pub file: PathBuf,
    /// The owning scope: a module's own rawfile directory. `AppScope` and a
    /// dependency's rawfile are **not** merged (no dependency merge, ).
    pub scope: ResourceScope,
}

impl RawfileEntry {
    fn belongs_to(&self, module: Option<&str>) -> bool {
        matches!(&self.scope, ResourceScope::Module(name) if Some(name.as_str()) == module)
    }
}

/// The rawfile index: every published `rawfile/` file keyed by relative path,
/// plus the derived directory prefixes completion navigates.
#[derive(Debug, Clone)]
pub struct RawfileIndex {
    entries: BTreeMap<String, Vec<RawfileEntry>>,
    directories: Vec<String>,
    completeness: ResourceCompleteness,
}

impl RawfileIndex {
    /// The unique entry for this relative path, `None` when absent or shared
    /// by multiple scopes. Protocol consumers use `resolve_in` instead.
    pub fn resolve(&self, rel: &str) -> Option<&RawfileEntry> {
        let entries = self.entries.get(rel)?;
        (entries.len() == 1).then(|| &entries[0])
    }

    /// Resolve only inside the referencing module. Equal paths in other
    /// modules must neither shadow this file nor prove its existence.
    pub fn resolve_in(&self, rel: &str, module: Option<&str>) -> Option<&RawfileEntry> {
        self.entries
            .get(rel)?
            .iter()
            .find(|entry| entry.belongs_to(module))
    }

    fn entries_in(&self, module: Option<&str>) -> impl Iterator<Item = &RawfileEntry> {
        self.entries
            .values()
            .filter_map(move |entries| entries.iter().find(|entry| entry.belongs_to(module)))
    }

    /// The relative paths of every rawfile, stable order.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    /// The derived directory prefixes, stable order.
    pub fn directories(&self) -> &[String] {
        &self.directories
    }

    pub fn completeness(&self) -> &ResourceCompleteness {
        &self.completeness
    }

    /// Whether this surface has any rawfile directory at all; a `$rawfile`
    /// diagnostic over `false` is suppressed instead of claiming absence.
    pub fn has_surface(&self) -> bool {
        !self.entries.is_empty() || !self.directories.is_empty()
    }
}

/// Derive the rawfile index from the same frozen inputs the app index reads.
///
/// A file is a rawfile when one of its components under a resource root is the
/// literal `rawfile` directory; its identity is the path after it. The scan
/// touches no filesystem — it reads `inputs.files`/`inputs.directories` — and
/// bounds itself by [`ResourceLimits::max_files`], reporting a truncation as
/// `Partial` so a later "not found" is never certain.
pub fn build_rawfile_index(inputs: &ResourceInputs, limits: &ResourceLimits) -> RawfileIndex {
    let mut entries: BTreeMap<String, Vec<RawfileEntry>> = BTreeMap::new();
    let mut directories: Vec<String> = Vec::new();
    let mut reasons: Vec<String> = Vec::new();
    let mut scanned = 0usize;
    let mut saw_rawfile_dir = false;

    // A listed directory whose path runs through `rawfile` proves a rawfile
    // surface exists even when its files were not enumerated.
    for dir in &inputs.directories {
        if rawfile_rel(dir).is_some() || ends_in_rawfile(dir) {
            saw_rawfile_dir = true;
        }
    }

    for path in inputs.files.keys() {
        if scanned >= limits.max_files {
            reasons.push(format!(
                "stopped scanning rawfiles at the {} file budget",
                limits.max_files
            ));
            break;
        }
        let Some(rel) = rawfile_rel(path) else {
            continue;
        };
        scanned += 1;
        saw_rawfile_dir = true;
        let scope = owning_scope(&inputs.roots, path);
        // Index the file and every **directory** prefix along its path (the
        // file segment itself is not a directory) so completion can navigate
        // nested relative paths.
        let segments: Vec<&str> = rel.split('/').collect();
        let mut prefix = String::new();
        for segment in &segments[..segments.len() - 1] {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(segment);
            if !directories.contains(&prefix) {
                directories.push(prefix.clone());
            }
        }
        let variants = entries.entry(rel.clone()).or_default();
        if !variants.iter().any(|entry| entry.scope == scope) {
            variants.push(RawfileEntry {
                rel_path: rel,
                file: path.clone(),
                scope,
            });
        }
    }
    directories.sort();
    directories.dedup();

    let completeness = if !reasons.is_empty() {
        ResourceCompleteness::Partial { reasons }
    } else if saw_rawfile_dir {
        ResourceCompleteness::Complete
    } else {
        // No rawfile directory was ever published: `$rawfile` has nothing to
        // resolve against, so a not-found is *unknown*, never a definite absent.
        ResourceCompleteness::Missing
    };
    RawfileIndex {
        entries,
        directories,
        completeness,
    }
}

/// The component-after-`rawfile` relative path of `path`, or `None` when the
/// path is not under a `rawfile` directory or names the directory itself.
fn rawfile_rel(path: &Path) -> Option<String> {
    let components: Vec<_> = path.components().collect();
    let position = components
        .iter()
        .position(|component| component.as_os_str() == "rawfile")?;
    let tail = &components[position + 1..];
    if tail.is_empty() {
        return None;
    }
    let rel = tail
        .iter()
        .map(|component| component.as_os_str().to_str())
        .collect::<Option<Vec<_>>>()?
        .join("/");
    (!rel.is_empty()).then_some(rel)
}

/// Whether `path` names a `rawfile` directory itself (nothing after it).
fn ends_in_rawfile(path: &Path) -> bool {
    let components: Vec<_> = path.components().collect();
    components
        .last()
        .is_some_and(|component| component.as_os_str() == "rawfile")
}

/// The scope of the resource root that owns `path`; `AppScope` when no root
/// matches, the conservative bottom tier.
fn owning_scope(roots: &[ResourceRoot], path: &Path) -> ResourceScope {
    for root in roots {
        if discover::is_under(&root.dir, path) {
            return root.scope.clone();
        }
    }
    ResourceScope::AppScope
}

/// How a `$rawfile` argument's decoded text reads as a path query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RawfileRefParse {
    /// A legal nested relative path, normalised to POSIX form.
    Rel(String),
    /// The empty argument — the mid-typing state, never a missing rawfile.
    Empty,
    /// An absolute path (`/...`): `$rawfile` is always project-relative.
    Absolute,
    /// A path with a `.`/`..` component or a trailing slash: it escapes or
    /// targets a directory, which resolution refuses rather than follows.
    Escaping,
    /// A shape with an empty or otherwise illegal segment (`a//b`).
    Illegal,
}

/// Parse and normalise a `$rawfile(...)` argument into a path query.
///
/// Legal nested relative paths survive intact; anything that could resolve
/// outside the rawfile directory (absolute, `..`) or to a directory (trailing
/// slash) is classified so the caller degrades honestly instead of navigating
/// the file system out of bounds.
pub fn parse_rawfile_reference(value: &str) -> RawfileRefParse {
    if value.is_empty() {
        return RawfileRefParse::Empty;
    }
    if value.starts_with('/') {
        return RawfileRefParse::Absolute;
    }
    if value.ends_with('/') {
        return RawfileRefParse::Escaping;
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in value.split('/') {
        match segment {
            "" => return RawfileRefParse::Illegal,
            "." | ".." => return RawfileRefParse::Escaping,
            other => parts.push(other),
        }
    }
    RawfileRefParse::Rel(parts.join("/"))
}

/// How a `$r('sys.*')` argument's decoded text reads.
///
/// The `$r` reader keeps `app.*` in [`super::ets::parse_reference`]; a
/// `sys`-namespaced spelling is routed here so it gets a distinct
/// [`SysResourceId`] and never borrows an app identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SysResourceRefParse {
    /// A proven `sys.<kind>.<name>` with a known kind and a non-empty name.
    Static(SysResourceId),
    /// `sys.<kind>.` — the name is still being typed under a known kind.
    PartialKind { kind: SysResourceKind },
    /// A `sys.*` spelling this reader will not trust: an unknown kind or an
    /// amount of segments other than three.
    NotSystemResource,
}

/// Parse a decoded `$r('sys.*')` argument into a system-resource shape.
pub fn parse_sys_reference(value: &str) -> SysResourceRefParse {
    let mut segments = value.split('.');
    if segments.next() != Some("sys") {
        return SysResourceRefParse::NotSystemResource;
    }
    let Some(kind) = segments.next().and_then(SysResourceKind::from_key) else {
        return SysResourceRefParse::NotSystemResource;
    };
    let Some(name) = segments.next() else {
        return SysResourceRefParse::NotSystemResource;
    };
    if segments.next().is_some() {
        return SysResourceRefParse::NotSystemResource;
    }
    if name.is_empty() {
        return SysResourceRefParse::PartialKind { kind };
    }
    SysResourceRefParse::Static(SysResourceId::new(kind, name))
}

// -------------------------------------------------------------------- queries

/// A protocol-agnostic resource location: the file to open and the exact range
/// to select. Both the system-resource and rawfile definition queries return
/// these; the LSP projection turns one into a `Location`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceLocation {
    pub file: PathBuf,
    pub range: TextRange,
}

/// The resource family the `$r`/`$rawfile` call under `offset` belongs to.
///
/// The one place the dispatch decision lives, so the feature layer never
/// re-parses a literal: it asks which owning query to run and projects the
/// answer. A shadowed or dynamic position is `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallFamily {
    /// An `app.*` reference or an in-progress `app.`/empty segment.
    App,
    /// A `sys.*` reference or an in-progress `sys.` segment.
    Sys,
    /// A `$rawfile(...)` reference or an in-progress rawfile path.
    Rawfile,
}

/// Which resource family `offset` sits in, or `None` for a shadowed, dynamic or
/// unrecognised position.
pub fn call_family(calls: &[RCall], offset: TextPosition) -> Option<CallFamily> {
    let call = call_covering(calls, offset, false)?;
    if call.shadowed || matches!(call.parsed, ResourceRefParse::Dynamic) {
        return None;
    }
    if call.is_rawfile {
        return Some(CallFamily::Rawfile);
    }
    match &call.parsed {
        ResourceRefParse::Sys(_) => Some(CallFamily::Sys),
        ResourceRefParse::Static(_) => Some(CallFamily::App),
        // `NotResource` still covers an in-progress `sys.`/`app.` segment; the
        // literal's leading namespace, not the parse, decides that family.
        _ => {
            if decode_literal(&call.raw).value.starts_with("sys") {
                Some(CallFamily::Sys)
            } else {
                Some(CallFamily::App)
            }
        }
    }
}

/// System-resource hover for the `sys.*` reference under `offset`.
///
/// Renders the identity, the declared value when the table carried one, and the
/// SDK/API provenance. Completeness is reported in `degraded`; an unknown
/// resource over a partial or missing surface still hovers its own spelling but
/// says the surface may be short.
pub fn sys_hover(
    visibility: &ResourceVisibility<'_>,
    calls: &[RCall],
    offset: TextPosition,
) -> Option<RHoverOutcome> {
    let call = call_covering(calls, offset, false)?;
    let ResourceRefParse::Sys(SysResourceRefParse::Static(id)) = &call.parsed else {
        return None;
    };
    let index = visibility.index().sys();
    let degraded = surface_degraded(index.completeness(), "system-resource");
    let mut markdown = format!("### {}\n\n", id.display());
    markdown.push_str(&format!("- kind: `sys.{}`\n", id.kind.name()));
    match index.resolve(id) {
        Some(declaration) => {
            if let Some(value) = &declaration.value {
                markdown.push_str(&format!("- value: `{value}`\n"));
            }
            markdown.push_str(&format!(
                "- provided by: `{}`\n",
                declaration.provenance.display()
            ));
            if let Some(file) = &declaration.file {
                markdown.push_str(&format!("- declared in: `{}`\n", file.display()));
            }
        }
        None => {
            markdown.push_str("- not found in the published system-resource table\n");
        }
    }
    Some(RHoverOutcome {
        markdown,
        range: call.argument_range,
        degraded,
    })
}

/// The definition locations of the `sys.*` reference under `offset`, when the
/// SDK table carried a source location for the declaration.
pub fn sys_definition(
    visibility: &ResourceVisibility<'_>,
    calls: &[RCall],
    offset: TextPosition,
) -> Vec<ResourceLocation> {
    let Some(call) = call_covering(calls, offset, false) else {
        return Vec::new();
    };
    let ResourceRefParse::Sys(SysResourceRefParse::Static(id)) = &call.parsed else {
        return Vec::new();
    };
    visibility
        .index()
        .sys()
        .variants(id)
        .iter()
        .filter_map(|declaration| {
            declaration.file.clone().map(|file| ResourceLocation {
                file,
                range: declaration.name_range,
            })
        })
        .collect()
}

/// Missing-system-resource diagnostics for a document's `sys.*` references.
///
/// `resource-missing` is claimed **only** over a `Complete` system surface; a
/// missing or partial one (no SDK published, a truncated table) suppresses it so
/// the absence of an SDK never turns into "every system resource is absent".
pub fn sys_diagnostics(
    visibility: &ResourceVisibility<'_>,
    calls: &[RCall],
    limits: &ResourceLimits,
) -> Vec<ConfigDiagnostic> {
    let index = visibility.index().sys();
    if !index.completeness().is_complete() {
        return Vec::new();
    }
    let mut diagnostics = Vec::new();
    for call in calls {
        if call.shadowed {
            continue;
        }
        let ResourceRefParse::Sys(SysResourceRefParse::Static(id)) = &call.parsed else {
            continue;
        };
        if index.resolve(id).is_some() {
            continue;
        }
        diagnostics.push(ConfigDiagnostic::new(
            call.argument_range,
            DiagnosticSeverity::Error,
            "resource-missing",
            format!(
                "system resource {} is not declared by the SDK",
                id.display()
            ),
            "resource",
        ));
    }
    diagnostics.truncate(limits.max_diagnostics);
    diagnostics
}

/// The system-resource names completion for a `sys.<kind>.<segment>` position.
///
/// `sys_kind_level` selects whether the caret is completing the kind (offering
/// [`SysResourceKind`]) or a name under a known kind. Shared by
/// [`super::query::r_completion`] so `sys.*` completion and `app.*` completion
/// come out of one function and cannot diverge.
pub(crate) fn sys_name_candidates(
    index: &ResourceIndex,
    kind: SysResourceKind,
    current: &str,
    quote: char,
) -> Vec<RCompletionItem> {
    index
        .sys()
        .names_of(kind)
        .into_iter()
        .filter(|(name, _)| name.starts_with(current))
        .map(|(name, count)| RCompletionItem {
            label: name.to_string(),
            kind: None,
            detail: Some(format!(
                "system · {count} declaration{}",
                if count == 1 { "" } else { "s" }
            )),
            insert_text: super::query::escape_segment(name, quote),
        })
        .collect()
}

/// Resolve the `$rawfile` reference under `offset`, `None` when the caret is not
/// on a rawfile call.
pub fn rawfile_resolve(
    visibility: &ResourceVisibility<'_>,
    calls: &[RCall],
    offset: TextPosition,
) -> Option<RawfileLookup> {
    let call = call_covering(calls, offset, false)?;
    if !call.is_rawfile {
        return None;
    }
    let value = match &call.parsed {
        ResourceRefParse::Rawfile(value) => value.clone(),
        ResourceRefParse::Empty => String::new(),
        _ => return None,
    };
    let parsed = parse_rawfile_reference(&value);
    let module = visibility.module().map(str::to_string);
    let entry = match &parsed {
        RawfileRefParse::Rel(rel) => visibility
            .index()
            .rawfile()
            .resolve_in(rel, module.as_deref())
            .cloned(),
        _ => None,
    };
    Some(RawfileLookup { parsed, entry })
}

/// What a `$rawfile` lookup concluded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawfileLookup {
    pub parsed: RawfileRefParse,
    /// The resolved entry, only when the path is legal, the file was published,
    /// and it belongs to the querying module.
    pub entry: Option<RawfileEntry>,
}

/// Rawfile hover.
pub fn rawfile_hover(
    visibility: &ResourceVisibility<'_>,
    calls: &[RCall],
    offset: TextPosition,
) -> Option<RHoverOutcome> {
    let call = call_covering(calls, offset, false)?;
    let lookup = rawfile_resolve(visibility, calls, offset)?;
    let mut degraded = surface_degraded(visibility.index().rawfile().completeness(), "rawfile");
    let markdown = match (&lookup.parsed, &lookup.entry) {
        (RawfileRefParse::Rel(rel), Some(entry)) => format!(
            "### $rawfile('{rel}')\n\n- file: `{}`\n- module: `{}`\n",
            entry.file.display(),
            entry.scope.module_name().unwrap_or("app")
        ),
        (RawfileRefParse::Rel(rel), None) => {
            format!("### $rawfile('{rel}')\n\n- no such rawfile in the published listing\n")
        }
        (RawfileRefParse::Empty, _) => {
            "### $rawfile('')\n\n- type a path under `rawfile/`\n".to_string()
        }
        (RawfileRefParse::Absolute, _) | (RawfileRefParse::Escaping, _) => {
            "### $rawfile\n\n- the path escapes or is absolute; rawfile paths must stay inside `rawfile/`\n".to_string()
        }
        (RawfileRefParse::Illegal, _) => {
            "### $rawfile\n\n- the path has an illegal segment\n".to_string()
        }
    };
    degraded.extend(path_issue_degraded(&lookup.parsed));
    Some(RHoverOutcome {
        markdown,
        range: call.argument_range,
        degraded,
    })
}

/// The definition location of the `$rawfile` reference under `offset`.
pub fn rawfile_definition(
    visibility: &ResourceVisibility<'_>,
    calls: &[RCall],
    offset: TextPosition,
) -> Vec<ResourceLocation> {
    let Some(lookup) = rawfile_resolve(visibility, calls, offset) else {
        return Vec::new();
    };
    lookup
        .entry
        .map(|entry| {
            vec![ResourceLocation {
                file: entry.file,
                range: TextRange::empty(TextPosition::new(0)),
            }]
        })
        .unwrap_or_default()
}

/// Missing-rawfile diagnostics.
///
/// A legal relative path is reported `rawfile-missing` **only** over a complete
/// rawfile surface; an empty/partial one is suppressed so an unenumerated
/// directory never reads as "absent". An absolute, escaping or illegal path is
/// reported `rawfile-invalid` regardless of completeness, because that is a fact
/// about the spelling, not about what the listing happened to publish.
pub fn rawfile_diagnostics(
    visibility: &ResourceVisibility<'_>,
    calls: &[RCall],
    limits: &ResourceLimits,
) -> Vec<ConfigDiagnostic> {
    let index = visibility.index().rawfile();
    let module = visibility.module().map(str::to_string);
    let mut diagnostics = Vec::new();
    for call in calls {
        if call.shadowed || !call.is_rawfile {
            continue;
        }
        let value = match &call.parsed {
            ResourceRefParse::Rawfile(value) => value.clone(),
            ResourceRefParse::Empty => String::new(),
            _ => continue,
        };
        match parse_rawfile_reference(&value) {
            RawfileRefParse::Empty => {}
            RawfileRefParse::Absolute | RawfileRefParse::Escaping | RawfileRefParse::Illegal => {
                diagnostics.push(ConfigDiagnostic::new(
                    call.argument_range,
                    DiagnosticSeverity::Error,
                    "rawfile-invalid",
                    format!("$rawfile('{value}') is not a path inside the rawfile directory"),
                    "resource",
                ));
            }
            RawfileRefParse::Rel(rel) => {
                if !index.completeness().is_complete() {
                    continue;
                }
                let present = index.resolve_in(&rel, module.as_deref()).is_some();
                if !present {
                    diagnostics.push(ConfigDiagnostic::new(
                        call.argument_range,
                        DiagnosticSeverity::Error,
                        "rawfile-missing",
                        format!(
                            "rawfile '{rel}' is not present under the module's rawfile directory"
                        ),
                        "resource",
                    ));
                }
            }
        }
    }
    diagnostics.truncate(limits.max_diagnostics);
    diagnostics
}

/// Path-aware completion inside a `$rawfile` literal.
///
/// The replacement range covers only the segment being typed, mirroring
/// [`super::query::r_completion`]: completing `$rawfile('assets/lo')` replaces
/// `lo`, never `assets/`. Candidates are the next path segment of every
/// published rawfile **of the querying module** (a dependency's rawfile is not
/// merged — is a declared non-goal), with directories surfaced for
/// navigation. An absolute, escaping or illegal spelling completes nothing and
/// says why in `degraded`; an incomplete listing marks the answer incomplete
/// rather than presenting a short set as the whole truth.
pub fn rawfile_completion(
    visibility: &ResourceVisibility<'_>,
    calls: &[RCall],
    offset: TextPosition,
    limits: &ResourceLimits,
) -> RCompletionOutcome {
    let Some(call) = call_covering(calls, offset, true) else {
        return RCompletionOutcome::empty(offset);
    };
    if !call.is_rawfile || call.shadowed || matches!(call.parsed, ResourceRefParse::Dynamic) {
        return RCompletionOutcome::empty(offset);
    }
    let decoded = decode_literal(&call.raw);
    let base = call.argument_range.start();
    let caret = offset.clamp(call.argument_range.start(), call.argument_range.end());
    let decoded_caret = source_to_decoded(&decoded, base, caret);
    let before = &decoded.value[..decoded_caret];
    let current = before.rsplit('/').next().unwrap_or("");
    let segment_start = before.rfind('/').map_or(0, |position| position + 1);
    let dir_prefix = &before[..segment_start];
    let segment_end = decoded.value[decoded_caret..]
        .find('/')
        .map_or(decoded.value.len(), |position| decoded_caret + position);
    let index = visibility.index().rawfile();
    let Some(replace) = decoded
        .source_span(segment_start..segment_end)
        .map(|span| shift(base, span))
    else {
        return RCompletionOutcome {
            items: Vec::new(),
            replace: TextRange::empty(offset),
            is_incomplete: true,
            degraded: vec!["cannot map the typed segment back to source".to_string()],
        };
    };
    let mut degraded = surface_degraded(index.completeness(), "rawfile");
    // The gate is on the **typed prefix**, not the whole literal: a trailing
    // `/` is mid-navigation (`assets/` → list its children), while an absolute,
    // `..`/`.` segment or `//` is out of bounds however much has been typed.
    // A finished-but-illegal literal is the diagnostic's claim (see
    // [`rawfile_diagnostics`]); completion of an out-of-bounds prefix offers
    // nothing and says why.
    if let Some(issue) = typed_path_issue(before) {
        degraded.push(issue.to_string());
        return RCompletionOutcome {
            items: Vec::new(),
            replace,
            is_incomplete: false,
            degraded,
        };
    }

    let module = visibility.module().map(str::to_string);
    // segment -> "is a directory": one ordered pass, so a name that is a
    // directory under one entry and a file under another (impossible in a real
    // listing, possible in a corrupted one) surfaces as the directory.
    let mut candidates: BTreeMap<&str, bool> = BTreeMap::new();
    for entry in index.entries_in(module.as_deref()) {
        if !entry.rel_path.starts_with(dir_prefix) {
            continue;
        }
        let rest = &entry.rel_path[dir_prefix.len()..];
        let segment = rest.split('/').next().unwrap_or("");
        if segment.is_empty() || !segment.starts_with(current) {
            continue;
        }
        *candidates.entry(segment).or_insert(false) |= rest.contains('/');
    }
    let mut items: Vec<RCompletionItem> = candidates
        .into_iter()
        .map(|(segment, is_dir)| RCompletionItem {
            label: segment.to_string(),
            kind: None,
            detail: Some(if is_dir {
                "directory".to_string()
            } else {
                format!("rawfile · {}", module.as_deref().unwrap_or("app"))
            }),
            insert_text: escape_segment(segment, call.quote),
        })
        .collect();

    let mut is_incomplete = !index.completeness().is_complete();
    if items.len() > limits.max_completions {
        items.truncate(limits.max_completions);
        is_incomplete = true;
        degraded.push(format!(
            "stopped at the {} completion budget",
            limits.max_completions
        ));
    }
    RCompletionOutcome {
        items,
        replace,
        is_incomplete,
        degraded,
    }
}

/// Why a **typed rawfile prefix** is already out of bounds, if it is; `None`
/// when the prefix could still grow into a legal nested path (including one
/// that ends in `/` mid-navigation).
fn typed_path_issue(before: &str) -> Option<&'static str> {
    if before.starts_with('/') {
        return Some("absolute rawfile path refused");
    }
    if before
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Some("rawfile path escapes its directory");
    }
    if before.contains("//") {
        return Some("rawfile path has an illegal segment");
    }
    None
}

/// The reasons a surface is not the whole truth, spelled as degraded strings;
/// empty when complete.
fn surface_degraded(completeness: &ResourceCompleteness, surface: &str) -> Vec<String> {
    if completeness.is_complete() {
        return Vec::new();
    }
    let mut degraded = vec![format!("{surface} surface: {}", completeness.token())];
    for reason in completeness.reasons().iter().take(8) {
        degraded.push(reason.clone());
    }
    if completeness.reasons().len() > 8 {
        degraded.push("…".to_string());
    }
    degraded
}

/// The degraded note for an out-of-bounds rawfile path shape.
fn path_issue_degraded(parsed: &RawfileRefParse) -> Vec<String> {
    match parsed {
        RawfileRefParse::Absolute => vec!["absolute rawfile path refused".to_string()],
        RawfileRefParse::Escaping => vec!["rawfile path escapes its directory".to_string()],
        RawfileRefParse::Illegal => vec!["rawfile path has an illegal segment".to_string()],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prov() -> SysProvenance {
        SysProvenance {
            sdk: "HarmonyOS".to_string(),
            api: None,
        }
    }

    #[test]
    fn sys_kinds_have_stable_distinct_names() {
        let mut names: Vec<&str> = SysResourceKind::ALL
            .iter()
            .map(|kind| kind.name())
            .collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), SysResourceKind::ALL.len());
        assert_eq!(
            SysResourceKind::from_key("color"),
            Some(SysResourceKind::Color)
        );
        assert_eq!(SysResourceKind::from_key("Color"), None);
        assert_eq!(SysResourceKind::from_key("frobnicate"), None);
    }

    #[test]
    fn sys_parse_accepts_a_known_kind_and_refuses_the_rest() {
        assert_eq!(
            parse_sys_reference("sys.color.ohos_id_color_background"),
            SysResourceRefParse::Static(SysResourceId::new(
                SysResourceKind::Color,
                "ohos_id_color_background"
            ))
        );
        assert_eq!(
            parse_sys_reference("sys.color."),
            SysResourceRefParse::PartialKind {
                kind: SysResourceKind::Color
            }
        );
        assert_eq!(
            parse_sys_reference("sys.unknown.x"),
            SysResourceRefParse::NotSystemResource
        );
        assert_eq!(
            parse_sys_reference("sys.color.a.b"),
            SysResourceRefParse::NotSystemResource
        );
        assert_eq!(
            parse_sys_reference("app.string.x"),
            SysResourceRefParse::NotSystemResource
        );
    }

    #[test]
    fn rawfile_parse_normalises_nested_paths_and_refuses_escapes() {
        assert_eq!(
            parse_rawfile_reference("assets/sub/logo.png"),
            RawfileRefParse::Rel("assets/sub/logo.png".to_string())
        );
        assert_eq!(parse_rawfile_reference(""), RawfileRefParse::Empty);
        assert_eq!(
            parse_rawfile_reference("/etc/passwd"),
            RawfileRefParse::Absolute
        );
        assert_eq!(
            parse_rawfile_reference("a/../../x"),
            RawfileRefParse::Escaping
        );
        assert_eq!(
            parse_rawfile_reference("assets/"),
            RawfileRefParse::Escaping
        );
        assert_eq!(parse_rawfile_reference("a//b"), RawfileRefParse::Illegal);
    }

    #[test]
    fn rawfile_rel_reads_the_path_after_the_rawfile_dir() {
        assert_eq!(
            rawfile_rel(Path::new(
                "/p/entry/src/main/resources/rawfile/assets/a.png"
            )),
            Some("assets/a.png".to_string())
        );
        assert_eq!(
            rawfile_rel(Path::new(
                "/p/entry/src/main/resources/base/element/string.json"
            )),
            None
        );
        assert_eq!(
            rawfile_rel(Path::new("/p/entry/src/main/resources/rawfile")),
            None,
            "the directory itself is not a rawfile"
        );
    }

    #[test]
    fn a_missing_sdk_never_reports_every_system_resource_absent() {
        let index = build_sys_index(None, &ResourceLimits::default());
        assert!(!index.completeness().is_complete());
        assert_eq!(index.completeness(), &ResourceCompleteness::Missing);
    }

    #[test]
    fn provenance_records_sdk_and_api() {
        let provenance = SysProvenance {
            sdk: "HarmonyOS-NEXT-DB1".to_string(),
            api: Some(12),
        };
        assert_eq!(provenance.display(), "HarmonyOS-NEXT-DB1 (API 12)");
        assert_eq!(prov().display(), "HarmonyOS");
    }

    #[test]
    fn a_declaration_budget_truncates_the_sys_surface_observably() {
        let decl = |name: &str| SysResourceDecl {
            id: SysResourceId::new(SysResourceKind::Color, name),
            file: None,
            name_range: TextRange::empty(TextPosition::new(0)),
            value: None,
            provenance: prov(),
        };
        let inputs = SysResourceInputs {
            provenance: SysProvenance {
                sdk: "sdk".to_string(),
                api: Some(1),
            },
            declarations: vec![decl("a"), decl("b")],
            degraded: Vec::new(),
        };
        let limits = ResourceLimits {
            max_declarations: 1,
            ..ResourceLimits::default()
        };
        let index = build_sys_index(Some(&inputs), &limits);
        assert!(!index.completeness().is_complete());
        assert_eq!(index.names_of(SysResourceKind::Color).len(), 1);
    }

    #[test]
    fn a_rawfile_surface_is_complete_only_when_a_dir_was_published() {
        let mut inputs = ResourceInputs::default();
        inputs.roots.push(ResourceRoot {
            dir: PathBuf::from("/p/entry/src/main/resources"),
            scope: ResourceScope::Module("entry".to_string()),
        });
        // No rawfile directory: Missing.
        let missing = build_rawfile_index(&inputs, &ResourceLimits::default());
        assert_eq!(missing.completeness(), &ResourceCompleteness::Missing);
        assert!(!missing.has_surface());

        // One rawfile file: Complete, indexed under its module scope.
        inputs.files.insert(
            PathBuf::from("/p/entry/src/main/resources/rawfile/assets/a.png"),
            std::sync::Arc::from(""),
        );
        let built = build_rawfile_index(&inputs, &ResourceLimits::default());
        assert!(built.completeness().is_complete());
        assert!(built.has_surface());
        assert_eq!(
            built.resolve("assets/a.png").expect("entry").rel_path,
            "assets/a.png"
        );
        assert_eq!(
            built.resolve("assets/a.png").expect("entry").scope,
            ResourceScope::Module("entry".to_string())
        );
        assert!(built.directories().contains(&"assets".to_string()));
    }
}
