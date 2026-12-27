//! The revision-keyed, kind-sharded resource index.
//!
//! [`build_index`] is a pure function of [`ResourceInputs`]: it performs no IO,
//! opens no path, and starts no process. The state owner's loader is what walks
//! the filesystem and publishes the file texts and directory listings; this
//! module only classifies, parses and shards them.
//!
//! # Revisions
//!
//! Every [`build_index`] call returns a **new** revision from a process-global
//! monotone counter. The value is opaque: channel C must treat a changed
//! revision as "every resource answer derived from the previous index is
//! stale", and must not compare revisions across processes or infer anything
//! from arithmetic on them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, AtomicUsize, Ordering};

use super::discover::{ResourceGroup, classify, element_declarations, file_declaration};
use super::model::{
    ResourceCompleteness, ResourceDecl, ResourceId, ResourceKind, ResourceLimits, ResourceRoot,
    ResourceScope,
};
use super::sys_raw::{
    RawfileIndex, SysResourceIndex, SysResourceInputs, build_rawfile_index, build_sys_index,
};

/// The complete, IO-free input one index build reads.
#[derive(Debug, Clone, Default)]
pub struct ResourceInputs {
    /// The canonical resource roots the project model discovered.
    pub roots: Vec<ResourceRoot>,
    /// Every file under a resource root that could hold declarations, with its
    /// text. Media/profile files are present with whatever text the loader
    /// published (possibly empty for a binary file): the map's key is the
    /// existence proof an index build must not re-derive through IO.
    pub files: BTreeMap<PathBuf, Arc<str>>,
    /// Directory listings (relative to the root) so an index build never needs
    /// IO to notice a missing `base/` or `en_US/element/` directory.
    pub directories: BTreeSet<PathBuf>,
    /// Reasons the **caller** already knows this input is not the whole truth,
    /// folded into [`ResourceIndex::completeness`] beside the reasons this
    /// build discovers for itself.
    ///
    /// The product/source-set plan is the caller that needs this: a module
    /// whose served product could not be proved, or one whose target list hit
    /// its bound, contributes a short set of roots, and a consumer that turned
    /// that shortfall into "the resource is not declared" would be wrong. The
    /// reason travels with the index, so completion and hover report it in
    /// `degraded` and the missing-resource diagnostic fails closed, exactly as
    /// a file or declaration budget does.
    pub degraded: Vec<String>,
    /// The trusted SDK system-resource table, or `None` when no SDK surface was
    /// published. Kept beside the app inputs so one frozen `ResourceInputs`
    /// carries every resource family a query answers from; a `None` degrades the
    /// `sys.*` surface to `Missing`, never to "every system resource is absent".
    pub sys: Option<SysResourceInputs>,
}

/// The source text of a media/profile file's name range is empty; the name is
/// the file name and its declaration's position is the file itself.
#[derive(Debug, Clone)]
pub struct ResourceIndex {
    revision: u64,
    completeness: ResourceCompleteness,
    /// The roots this index was built from, in the order the caller gave them:
    /// the order the shard sort reads as the *definition* priority, and the set
    /// a visibility query asks "was this scope observed at all?" through.
    roots: Vec<ResourceRoot>,
    /// Kind -> name -> declarations, each vector in definition order.
    shards: BTreeMap<ResourceKind, BTreeMap<String, Vec<ResourceDecl>>>,
    /// The text of every element file that contributed a declaration, so hover
    /// can quote a declared value without touching the filesystem.
    texts: BTreeMap<PathBuf, Arc<str>>,
    /// Bounded bytes for the media declarations a loader read for preview.
    /// Keyed by the declaration file path; a declaration whose file has no
    /// entry (not an image, over the read bound, unreadable) simply has no
    /// inline preview and hover falls back to its textual metadata.
    previews: BTreeMap<PathBuf, Arc<[u8]>>,
    /// The later declaration of every same-scope, same-qualifier pair.
    duplicates: Vec<ResourceDecl>,
    /// The system (`sys.*`) surface the SDK's trusted table implied; a distinct
    /// identity family that never enters the app shards (see [`super::sys_raw`]).
    sys: SysResourceIndex,
    /// The project rawfile surface the published `rawfile/` listing implied.
    rawfiles: RawfileIndex,
    len: usize,
    /// Files this build examined (each root visit counts once, so a file two
    /// roots both cover is examined twice — that is the work the build did).
    files_examined: usize,
    /// Bytes of file text this build examined, under the same per-visit rule
    /// and the loader's existing file budget.
    scanned_bytes: usize,
    /// Cumulative `$r` completion account of this index generation. Shared
    /// through an `Arc` so every clone of one build reports the same account:
    /// `Clone` keeps the revision, while [`build_index`] always starts a fresh
    /// account for its new revision.
    completion: Arc<ResourceCompletionMetrics>,
}

/// Whether the frozen table published the scope a completion starts from.
///
/// This is **coverage, not a cache result**: no request rebuilds the table.
/// [`Self::Unobserved`] also does not mean the load failed — a module that
/// legitimately declares no resources publishes no root either.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScopeCoverage {
    /// The table published a root for the query's own scope.
    Covered,
    /// The table published no root for the query's own scope. The answer still
    /// merges the scopes it does see.
    Unobserved,
}

/// The gate that stopped a `$r` completion from offering candidates.
///
/// Recorded where the request is refused, so an empty answer can be told apart
/// from a normal answer whose candidate set happened to be empty.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum CompletionSuppression {
    /// The request reached the candidate pipeline and was not suppressed.
    #[default]
    None,
    /// The caret was not inside a `$r` argument.
    NoCall,
    /// A local, parameter or import binding shadows `$r`.
    Shadowed,
    /// The call is `$rawfile` or its argument is not one static literal.
    NonResource,
    /// A closed literal's caret sits at an internal segment boundary, where
    /// typing does not continue.
    ClosedLiteral,
    /// The namespace, kind or segment depth is outside the reference grammar.
    UnsupportedContext,
    /// The typed segment could not be mapped back to source bytes.
    Unmapped,
}

impl ScopeCoverage {
    fn code(self) -> u8 {
        match self {
            ScopeCoverage::Covered => 1,
            ScopeCoverage::Unobserved => 2,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(ScopeCoverage::Covered),
            2 => Some(ScopeCoverage::Unobserved),
            _ => None,
        }
    }
}

impl CompletionSuppression {
    /// The stable trace token for this gate.
    pub(crate) fn token(self) -> &'static str {
        match self {
            CompletionSuppression::None => "none",
            CompletionSuppression::NoCall => "no_call",
            CompletionSuppression::Shadowed => "shadowed",
            CompletionSuppression::NonResource => "non_resource",
            CompletionSuppression::ClosedLiteral => "closed_literal",
            CompletionSuppression::UnsupportedContext => "unsupported_context",
            CompletionSuppression::Unmapped => "unmapped",
        }
    }

    fn code(self) -> u8 {
        match self {
            CompletionSuppression::None => 0,
            CompletionSuppression::NoCall => 1,
            CompletionSuppression::Shadowed => 2,
            CompletionSuppression::NonResource => 3,
            CompletionSuppression::ClosedLiteral => 4,
            CompletionSuppression::UnsupportedContext => 5,
            CompletionSuppression::Unmapped => 6,
        }
    }

    fn from_code(code: u8) -> Self {
        match code {
            1 => CompletionSuppression::NoCall,
            2 => CompletionSuppression::Shadowed,
            3 => CompletionSuppression::NonResource,
            4 => CompletionSuppression::ClosedLiteral,
            5 => CompletionSuppression::UnsupportedContext,
            6 => CompletionSuppression::Unmapped,
            _ => CompletionSuppression::None,
        }
    }
}

/// The cumulative `$r` completion account of one resource index.
///
/// Measurement only: recording is a few relaxed atomic adds per request, no
/// query reads a counter, and no answer depends on one. The account lives on
/// the index because the index is what consecutive requests reuse — a rebuild
/// starts a fresh account, and a trace line carrying the index revision
/// alongside these totals is what makes "a repeated request reused the table
/// instead of rebuilding it" checkable (same revision; every total moved by
/// exactly one request).
#[derive(Debug, Default)]
pub(crate) struct ResourceCompletionMetrics {
    requests: AtomicUsize,
    scopes_covered: AtomicUsize,
    scopes_unobserved: AtomicUsize,
    enumerated: AtomicUsize,
    hidden: AtomicUsize,
    offered: AtomicUsize,
    examined_bytes: AtomicUsize,
    suppressed: AtomicUsize,
    /// The last request's coverage: 0 = none, 1 = covered, 2 = unobserved.
    last_coverage: AtomicU8,
    last_enumerated: AtomicUsize,
    last_hidden: AtomicUsize,
    last_offered: AtomicUsize,
    last_examined_bytes: AtomicUsize,
    last_suppressed: AtomicU8,
}

/// One request's own accounting, as [`ResourceCompletionMetrics::reading`]
/// reports it beside the cumulative totals.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ResourceCompletionRequest {
    /// The scope coverage this request claimed, if it asked the app table for
    /// scoped names.
    pub coverage: Option<ScopeCoverage>,
    /// Candidates the answering level enumerated before the prefix filter.
    pub enumerated: usize,
    /// Declarations of the requested kind withheld by
    /// [`ResourceVisibility::names_of`](super::ResourceVisibility::names_of)'s
    /// scope gate. This is the visibility gate's own rejection count, not a
    /// re-count of the candidate list.
    pub hidden: usize,
    /// Items the request offered after the prefix filter and the budget.
    pub offered: usize,
    /// Bytes of candidate names examined before the prefix filter.
    pub examined_bytes: usize,
    /// The gate that stopped this request, if any.
    pub suppressed: CompletionSuppression,
}

/// One point-in-time reading of [`ResourceCompletionMetrics`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ResourceCompletionReading {
    /// `$r` completion requests that reached this index (every call counts
    /// once, including the ones that answer empty before consulting a name).
    pub requests: usize,
    /// Requests whose own scope the table covered.
    pub scopes_covered: usize,
    /// Requests whose own scope the table never observed.
    pub scopes_unobserved: usize,
    /// Candidates the answering levels enumerated before the prefix filter.
    pub enumerated: usize,
    /// Declarations the visibility scope gate withheld.
    pub hidden: usize,
    /// Items the requests offered after the prefix filter and the budget.
    pub offered: usize,
    /// Bytes of candidate names examined before the prefix filter.
    pub examined_bytes: usize,
    /// Requests stopped at a gate before offering candidates.
    pub suppressed: usize,
    /// The most recent request's own accounting.
    pub last: ResourceCompletionRequest,
}

impl ResourceCompletionMetrics {
    /// This account's current totals.
    pub(crate) fn reading(&self) -> ResourceCompletionReading {
        ResourceCompletionReading {
            requests: self.requests.load(Ordering::Relaxed),
            scopes_covered: self.scopes_covered.load(Ordering::Relaxed),
            scopes_unobserved: self.scopes_unobserved.load(Ordering::Relaxed),
            enumerated: self.enumerated.load(Ordering::Relaxed),
            hidden: self.hidden.load(Ordering::Relaxed),
            offered: self.offered.load(Ordering::Relaxed),
            examined_bytes: self.examined_bytes.load(Ordering::Relaxed),
            suppressed: self.suppressed.load(Ordering::Relaxed),
            last: ResourceCompletionRequest {
                coverage: ScopeCoverage::from_code(self.last_coverage.load(Ordering::Relaxed)),
                enumerated: self.last_enumerated.load(Ordering::Relaxed),
                hidden: self.last_hidden.load(Ordering::Relaxed),
                offered: self.last_offered.load(Ordering::Relaxed),
                examined_bytes: self.last_examined_bytes.load(Ordering::Relaxed),
                suppressed: CompletionSuppression::from_code(
                    self.last_suppressed.load(Ordering::Relaxed),
                ),
            },
        }
    }

    /// Record one `$r` completion request.
    ///
    /// `coverage` is `None` when the request answered without asking the app
    /// table for scoped names (a namespace/kind level, or a suppressed
    /// request), so coverage is only claimed where the table was actually
    /// asked. `enumerated` is the pre-filter candidate count, `hidden` the
    /// declarations the visibility scope gate withheld, `offered` the
    /// post-filter item count and `examined_bytes` the bytes of the names the
    /// filter looked at.
    pub(crate) fn record(&self, request: ResourceCompletionRequest) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        self.last_coverage.store(
            request.coverage.map_or(0, ScopeCoverage::code),
            Ordering::Relaxed,
        );
        match request.coverage {
            Some(ScopeCoverage::Covered) => {
                self.scopes_covered.fetch_add(1, Ordering::Relaxed);
            }
            Some(ScopeCoverage::Unobserved) => {
                self.scopes_unobserved.fetch_add(1, Ordering::Relaxed);
            }
            None => {}
        }
        if request.suppressed != CompletionSuppression::None {
            self.suppressed.fetch_add(1, Ordering::Relaxed);
        }
        self.enumerated
            .fetch_add(request.enumerated, Ordering::Relaxed);
        self.hidden.fetch_add(request.hidden, Ordering::Relaxed);
        self.offered.fetch_add(request.offered, Ordering::Relaxed);
        self.examined_bytes
            .fetch_add(request.examined_bytes, Ordering::Relaxed);
        self.last_enumerated
            .store(request.enumerated, Ordering::Relaxed);
        self.last_hidden.store(request.hidden, Ordering::Relaxed);
        self.last_offered.store(request.offered, Ordering::Relaxed);
        self.last_examined_bytes
            .store(request.examined_bytes, Ordering::Relaxed);
        self.last_suppressed
            .store(request.suppressed.code(), Ordering::Relaxed);
    }
}

static REVISION: AtomicU64 = AtomicU64::new(0);

impl ResourceIndex {
    /// The opaque revision this index was built at.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn completeness(&self) -> &ResourceCompleteness {
        &self.completeness
    }

    /// The loader-published preview bytes for a media declaration's file, when
    /// the loader read them under its preview bound.
    ///
    /// This is read-only state frozen at build time: a hover can embed the
    /// image without touching the filesystem.
    pub fn preview_bytes(&self, file: &Path) -> Option<&Arc<[u8]>> {
        self.previews.get(file)
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Files this build examined.
    pub fn files_examined(&self) -> usize {
        self.files_examined
    }

    /// Bytes of file text this build examined, bounded by the loader's file
    /// budget ([`ResourceLimits::max_files`]) and the per-file string budget.
    pub fn scanned_bytes(&self) -> usize {
        self.scanned_bytes
    }

    /// Bytes of element text the index kept for hover.
    pub fn text_bytes(&self) -> usize {
        self.texts.values().map(|text| text.len()).sum()
    }

    /// This index generation's cumulative `$r` completion account.
    pub(crate) fn completion_metrics(&self) -> &ResourceCompletionMetrics {
        &self.completion
    }

    /// Whether a resource root for `scope` was published to this index.
    ///
    /// This is the difference between "this scope contributes nothing" and "the
    /// load never observed this scope", and only the index knows which: a
    /// visibility query compares its declared dependency scopes against it and
    /// reports the ones it does not find.
    pub fn has_root(&self, scope: &ResourceScope) -> bool {
        self.roots.iter().any(|root| root.scope == *scope)
    }

    /// The module-agnostic declaration for this identity: the `base` variant
    /// when one exists, otherwise the first declaration in stable order.
    ///
    /// This is the raw index view and deliberately ignores module visibility; a
    /// *query* must use [`ResourceIndex::resolve_in`] with the referencing
    /// document's module, or [`ResourceVisibility`](super::ResourceVisibility)
    /// for the dependency-merged answer. An unscoped answer can therefore leak
    /// another module's declaration.
    pub fn resolve(&self, id: &ResourceId) -> Option<&ResourceDecl> {
        let declarations = self.shards.get(&id.kind)?.get(&id.name)?;
        declarations
            .iter()
            .find(|declaration| declaration.is_base())
            .or_else(|| declarations.first())
    }

    /// Every declaration of this identity, `base` first, then qualifiers, in a
    /// stable order. A `$r` definition returns all of them.
    ///
    /// Module-agnostic by design: a protocol query answers through
    /// [`ResourceVisibility::variants`](super::ResourceVisibility::variants),
    /// which reorders these declarations by the merge priority, while
    /// [`ResourceIndex::variants_in`] is the pre-dependency scoped view.
    pub fn variants(&self, id: &ResourceId) -> Vec<&ResourceDecl> {
        match self
            .shards
            .get(&id.kind)
            .and_then(|shard| shard.get(&id.name))
        {
            Some(declarations) => declarations.iter().collect(),
            None => Vec::new(),
        }
    }

    /// The declarations of this identity visible from `module`, `base` first.
    ///
    /// Visibility is [`ResourceScope::visible_from`]'s single rule: the
    /// referencing document's own module plus `AppScope`, and nothing else —
    /// `module = None` means "`AppScope` / no module context", so it sees
    /// `AppScope` only, never every module. This accessor is the pre-dependency
    /// shape; the dependency-merged answer is
    /// [`ResourceVisibility`](super::ResourceVisibility), which ranks the
    /// current module, its HSP/HAR/package dependencies and `AppScope` in one
    /// order. Both read the same rule, so they cannot disagree about which
    /// scope owns a declaration.
    pub fn variants_in(&self, id: &ResourceId, module: Option<&str>) -> Vec<&ResourceDecl> {
        match self
            .shards
            .get(&id.kind)
            .and_then(|shard| shard.get(&id.name))
        {
            Some(declarations) => declarations
                .iter()
                .filter(|declaration| visible(declaration, module))
                .collect(),
            None => Vec::new(),
        }
    }

    /// The declaration visible from `module` this identity resolves to: the
    /// visible `base` variant when one exists, otherwise the first visible
    /// declaration in stable order.
    pub fn resolve_in(&self, id: &ResourceId, module: Option<&str>) -> Option<&ResourceDecl> {
        let visible = self.variants_in(id, module);
        visible
            .iter()
            .find(|declaration| declaration.is_base())
            .copied()
            .or_else(|| visible.first().copied())
    }

    /// Every declaration, in kind order, then name, then definition order.
    pub fn declarations(&self) -> impl Iterator<Item = &ResourceDecl> {
        self.shards
            .values()
            .flat_map(|shard| shard.values())
            .flatten()
    }

    /// Every media declaration with `name`, stable order. A name declared with
    /// several extensions keeps every declaration: the reader does not pick one.
    ///
    /// Module-agnostic; a protocol query answers through
    /// [`ResourceVisibility::variants`](super::ResourceVisibility::variants),
    /// and [`ResourceIndex::resolve_media_in`] is this kind's pre-dependency
    /// scoped view.
    pub fn resolve_media(&self, name: &str) -> Vec<&ResourceDecl> {
        self.variants(&ResourceId::new(ResourceKind::Media, name))
    }

    /// The profile declaration with `name`, `base` first.
    ///
    /// Module-agnostic; a protocol query answers through
    /// [`ResourceVisibility::resolve`](super::ResourceVisibility::resolve),
    /// and [`ResourceIndex::resolve_profile_in`] is this kind's pre-dependency
    /// scoped view.
    pub fn resolve_profile(&self, name: &str) -> Option<&ResourceDecl> {
        self.resolve(&ResourceId::new(ResourceKind::Profile, name))
    }

    /// The visible media declarations with `name`, stable order.
    pub fn resolve_media_in(&self, name: &str, module: Option<&str>) -> Vec<&ResourceDecl> {
        self.variants_in(&ResourceId::new(ResourceKind::Media, name), module)
    }

    /// The visible profile declaration with `name`, `base` first.
    pub fn resolve_profile_in(&self, name: &str, module: Option<&str>) -> Option<&ResourceDecl> {
        self.resolve_in(&ResourceId::new(ResourceKind::Profile, name), module)
    }

    /// The distinct names of `kind` with their declaration counts, in stable
    /// name order.
    ///
    /// Module-agnostic; a protocol query answers through
    /// [`ResourceVisibility::names_of`](super::ResourceVisibility::names_of),
    /// and [`ResourceIndex::names_of_in`] is this kind's pre-dependency scoped
    /// view.
    pub fn names_of(&self, kind: ResourceKind) -> Vec<(&str, usize)> {
        match self.shards.get(&kind) {
            Some(shard) => shard
                .iter()
                .map(|(name, declarations)| (name.as_str(), declarations.len()))
                .collect(),
            None => Vec::new(),
        }
    }

    /// The names of `kind` visible from `module`, with their visible
    /// declaration counts. A name only another module declares is absent, so
    /// completion cannot offer it.
    pub fn names_of_in(&self, kind: ResourceKind, module: Option<&str>) -> Vec<(&str, usize)> {
        match self.shards.get(&kind) {
            Some(shard) => shard
                .iter()
                .filter_map(|(name, declarations)| {
                    let count = declarations
                        .iter()
                        .filter(|declaration| visible(declaration, module))
                        .count();
                    (count > 0).then_some((name.as_str(), count))
                })
                .collect(),
            None => Vec::new(),
        }
    }

    /// The published text of `file`, when the index holds it.
    pub fn text_of(&self, file: &Path) -> Option<&str> {
        self.texts.get(file).map(|text| &**text)
    }

    /// The later declaration of every duplicate of one root, scope and
    /// qualifier, in stable order. A same-named declaration in another root of
    /// the same scope is a layered override, not a duplicate (see
    /// [`find_duplicates`]).
    ///
    /// Module-agnostic, like every other raw accessor here: a protocol report
    /// answers through
    /// [`ResourceVisibility::duplicate_declarations`](super::ResourceVisibility::duplicate_declarations),
    /// which keeps only the duplicates of the scopes the referencing document
    /// can see. Publishing this whole-index list as one file's
    /// resource half would report another module's duplicate in a file that
    /// cannot see that module.
    pub fn duplicate_declarations(&self) -> &[ResourceDecl] {
        &self.duplicates
    }

    /// The system (`sys.*`) surface, a distinct identity family with its own
    /// SDK/API provenance and completeness. It never participates in the app
    /// dependency-merged visibility (see [`super::sys_raw`]).
    pub fn sys(&self) -> &SysResourceIndex {
        &self.sys
    }

    /// The project rawfile surface, keyed by nested relative path. It has no
    /// dependency merge; a `$rawfile` query resolves it against the querying
    /// module alone (see [`super::sys_raw`]).
    pub fn rawfile(&self) -> &RawfileIndex {
        &self.rawfiles
    }
}

/// Whether `declaration` is visible from a referencing document in `module`.
///
/// The rule is **not** spelled here: it is
/// [`ResourceScope::visible_from`], the one predicate
/// [`ResourceVisibility`](super::ResourceVisibility) ranks scopes with, so a
/// scoped index answer and a merged visibility answer can never disagree about
/// which scope owns a declaration.
fn visible(declaration: &ResourceDecl, module: Option<&str>) -> bool {
    declaration.scope.visible_from(module)
}

/// Build a fresh index from `inputs` under `limits`.
///
/// The function is pure and total: no input panics it, every skipped file and
/// every reached budget appears in [`ResourceIndex::completeness`]'s reasons,
/// and a reason the caller already knew ([`ResourceInputs::degraded`]) is
/// carried into the same list rather than dropped.
///
/// A repeated root — the same directory under the same scope, which a caller
/// that names an HSP dependency *and* its module produces — is read once: one
/// declaration is a fact about one file, and the index's per-identity counts are
/// what the visibility query reports, so a double-read root would double them.
pub fn build_index(inputs: &ResourceInputs, limits: &ResourceLimits) -> ResourceIndex {
    build_index_with_previews(inputs, &BTreeMap::new(), limits)
}

/// [`build_index`] with the media-preview bytes the loader published beside
/// its text inputs.
///
/// The preview map is a pure input, like `inputs` itself: this build never
/// opens a file. Only an entry whose path a **media** declaration in this
/// index names is retained, so a preview can never outlive the declaration
/// that gives it an identity.
pub fn build_index_with_previews(
    inputs: &ResourceInputs,
    previews: &BTreeMap<PathBuf, Arc<[u8]>>,
    limits: &ResourceLimits,
) -> ResourceIndex {
    let revision = REVISION.fetch_add(1, Ordering::Relaxed) + 1;
    let mut declarations: Vec<ResourceDecl> = Vec::new();
    let mut texts: BTreeMap<PathBuf, Arc<str>> = BTreeMap::new();
    let mut reasons: Vec<String> = inputs.degraded.clone();
    let mut files_examined = 0usize;
    let mut scanned_bytes = 0usize;
    let mut visited: BTreeSet<(&Path, &ResourceScope)> = BTreeSet::new();

    for root in &inputs.roots {
        if !visited.insert((root.dir.as_path(), &root.scope)) {
            continue;
        }
        let mut root_files = 0usize;
        for (path, text) in &inputs.files {
            if !super::discover::is_under(&root.dir, path) {
                continue;
            }
            if files_examined >= limits.max_files {
                reasons.push(format!("stopped at the {} file budget", limits.max_files));
                break;
            }
            let Ok(relative) = path.strip_prefix(&root.dir) else {
                continue;
            };
            let Some(classified) = classify(relative) else {
                continue;
            };
            files_examined += 1;
            scanned_bytes = scanned_bytes.saturating_add(text.len());
            root_files += 1;
            let variant = classified.variant.as_deref();
            let scope = &root.scope;
            match classified.group {
                ResourceGroup::Element => {
                    let outcome = element_declarations(text, path, variant, scope, limits);
                    if let Some(error) = outcome.error {
                        reasons.push(format!(
                            "element file {} skipped: {error}",
                            relative.display()
                        ));
                        continue;
                    }
                    if outcome.truncated {
                        reasons.push(format!(
                            "element file {} hit the declaration/string budget",
                            relative.display()
                        ));
                    }
                    if !outcome.declarations.is_empty() {
                        texts.insert(path.clone(), Arc::clone(text));
                    }
                    declarations.extend(outcome.declarations);
                }
                ResourceGroup::Media => declarations.push(file_declaration(
                    path,
                    ResourceKind::Media,
                    &classified.stem,
                    variant,
                    scope,
                )),
                ResourceGroup::Profile => declarations.push(file_declaration(
                    path,
                    ResourceKind::Profile,
                    &classified.stem,
                    variant,
                    scope,
                )),
            }
        }
        if declarations.len() > limits.max_declarations {
            declarations.truncate(limits.max_declarations);
            reasons.push(format!(
                "stopped at the {} declaration budget",
                limits.max_declarations
            ));
        }
        if root_files == 0 && !root_listed(inputs, &root.dir) {
            reasons.push(format!(
                "resource root {} has no files and no directory listing",
                root.dir.display()
            ));
        }
    }

    if declarations.len() > limits.max_declarations {
        declarations.truncate(limits.max_declarations);
        reasons.push(format!(
            "stopped at the {} declaration budget",
            limits.max_declarations
        ));
    }
    let len = declarations.len();
    let media_files: BTreeSet<&Path> = declarations
        .iter()
        .filter(|declaration| declaration.id.kind == ResourceKind::Media)
        .map(|declaration| declaration.file.as_path())
        .collect();
    let previews = previews
        .iter()
        .filter(|(path, _)| media_files.contains(path.as_path()))
        .map(|(path, bytes)| (path.clone(), Arc::clone(bytes)))
        .collect();
    let root_rank = root_ranks(inputs);
    let shards = shard(declarations, &root_rank);
    let duplicates = find_duplicates(&shards, &root_rank);
    // `Missing` claims "no root contributed anything and nothing is known to be
    // absent"; a caller that already named a degradation knows more than that,
    // so the reason wins and the answer is `Partial`.
    let completeness = if reasons.is_empty() {
        if inputs.roots.is_empty() {
            ResourceCompleteness::Missing
        } else {
            ResourceCompleteness::Complete
        }
    } else {
        ResourceCompleteness::Partial { reasons }
    };
    ResourceIndex {
        revision,
        completeness,
        roots: inputs.roots.clone(),
        shards,
        texts,
        previews,
        duplicates,
        sys: build_sys_index(inputs.sys.as_ref(), limits),
        rawfiles: build_rawfile_index(inputs, limits),
        len,
        files_examined,
        scanned_bytes,
        completion: Arc::new(ResourceCompletionMetrics::default()),
    }
}

/// Whether any published directory sits under `root`.
fn root_listed(inputs: &ResourceInputs, root: &Path) -> bool {
    inputs
        .directories
        .iter()
        .any(|directory| super::discover::is_under(root, directory))
}

fn shard(
    mut declarations: Vec<ResourceDecl>,
    root_rank: &BTreeMap<PathBuf, usize>,
) -> BTreeMap<ResourceKind, BTreeMap<String, Vec<ResourceDecl>>> {
    let mut shards: BTreeMap<ResourceKind, BTreeMap<String, Vec<ResourceDecl>>> = BTreeMap::new();
    // Definition order is `base` first, then the scope the roots were given in
    // (the module before `AppScope`), then the qualifier, file and position.
    // Putting `base` first is a contract: `resolve` must see every base before
    // any qualifier.
    let rank = |declaration: &ResourceDecl| {
        root_rank
            .get(&declaration.file)
            .copied()
            .unwrap_or(usize::MAX)
    };
    declarations.sort_by(|left, right| {
        (
            left.variant.is_some(),
            rank(left),
            left.variant.as_deref().unwrap_or(""),
            &left.file,
            left.name_range.start(),
        )
            .cmp(&(
                right.variant.is_some(),
                rank(right),
                right.variant.as_deref().unwrap_or(""),
                &right.file,
                right.name_range.start(),
            ))
    });
    for declaration in declarations.drain(..) {
        shards
            .entry(declaration.id.kind)
            .or_default()
            .entry(declaration.id.name.clone())
            .or_default()
            .push(declaration);
    }
    shards
}

/// The priority of every input file's owning root: lower is more visible.
fn root_ranks(inputs: &ResourceInputs) -> BTreeMap<PathBuf, usize> {
    let mut ranks = BTreeMap::new();
    for (index, root) in inputs.roots.iter().enumerate() {
        for path in inputs.files.keys() {
            if super::discover::is_under(&root.dir, path) {
                ranks.entry(path.clone()).or_insert(index);
            }
        }
    }
    ranks
}

/// The later declaration of every same-root, same-scope, same-qualifier pair.
///
/// Two **scopes** declaring the same identity are *variants of a merge*, not a
/// duplicate: the visibility query decides between them by priority, and
/// reports a shadow rather than an error. The same holds for two **roots of one
/// scope** — a module's `src/main` and one of its product source sets, or two of
/// its source sets: the root the caller listed first overlays the ones after it
/// so their same-named declarations are a layered override, not a
/// conflict. Only two declarations of one identity that the same root, the same
/// scope *and* the same qualifier contribute are a duplicate, because nothing
/// orders them against each other and one of them is certainly lost.
fn find_duplicates(
    shards: &BTreeMap<ResourceKind, BTreeMap<String, Vec<ResourceDecl>>>,
    root_rank: &BTreeMap<PathBuf, usize>,
) -> Vec<ResourceDecl> {
    let mut duplicates = Vec::new();
    let rank = |declaration: &ResourceDecl| {
        root_rank
            .get(&declaration.file)
            .copied()
            .unwrap_or(usize::MAX)
    };
    for shard in shards.values() {
        for declarations in shard.values() {
            let mut seen: Vec<(ResourceScope, Option<String>, usize)> = Vec::new();
            for declaration in declarations {
                let key = (
                    declaration.scope.clone(),
                    declaration.variant.clone(),
                    rank(declaration),
                );
                if seen.contains(&key) {
                    duplicates.push(declaration.clone());
                } else {
                    seen.push(key);
                }
            }
        }
    }
    duplicates
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root(dir: &str, module: Option<&str>) -> ResourceRoot {
        ResourceRoot {
            dir: PathBuf::from(dir),
            scope: match module {
                Some(name) => ResourceScope::Module(name.to_string()),
                None => ResourceScope::AppScope,
            },
        }
    }

    fn inputs(
        files: &[(&str, &str)],
        directories: &[&str],
        roots: Vec<ResourceRoot>,
    ) -> ResourceInputs {
        ResourceInputs {
            roots,
            files: files
                .iter()
                .map(|(path, text)| (PathBuf::from(path), Arc::from(*text)))
                .collect(),
            directories: directories.iter().map(PathBuf::from).collect(),
            degraded: Vec::new(),
            sys: None,
        }
    }

    #[test]
    fn an_index_shards_by_kind_and_prefers_base() {
        let inputs = inputs(
            &[
                (
                    "r/base/element/string.json",
                    "{ \"string\": [ { \"name\": \"a\", \"value\": \"base\" } ] }",
                ),
                (
                    "r/en_US/element/string.json",
                    "{ \"string\": [ { \"name\": \"a\", \"value\": \"qualified\" } ] }",
                ),
            ],
            &["r/base/element", "r/en_US/element"],
            vec![root("r", Some("entry"))],
        );
        let index = build_index(&inputs, &ResourceLimits::default());
        assert!(index.completeness().is_complete());
        let id = ResourceId::new(ResourceKind::String, "a");
        assert_eq!(index.variants(&id).len(), 2);
        assert!(index.resolve(&id).expect("base").is_base());
    }

    #[test]
    fn an_empty_root_is_partial_with_a_reason() {
        let inputs = inputs(&[], &[], vec![root("missing", None)]);
        let index = build_index(&inputs, &ResourceLimits::default());
        assert!(!index.completeness().is_complete());
        assert!(!index.completeness().reasons().is_empty());
    }

    #[test]
    fn no_roots_is_missing() {
        let index = build_index(&ResourceInputs::default(), &ResourceLimits::default());
        assert_eq!(index.completeness(), &ResourceCompleteness::Missing);
    }

    #[test]
    fn a_file_budget_truncates_observably() {
        let inputs = inputs(
            &[
                (
                    "r/base/element/string.json",
                    "{ \"string\": [ { \"name\": \"a\", \"value\": \"x\" } ] }",
                ),
                (
                    "r/base/element/color.json",
                    "{ \"color\": [ { \"name\": \"c\", \"value\": \"#fff\" } ] }",
                ),
            ],
            &["r/base/element"],
            vec![root("r", None)],
        );
        let limits = ResourceLimits {
            max_files: 1,
            ..ResourceLimits::default()
        };
        let index = build_index(&inputs, &limits);
        assert!(!index.completeness().is_complete());
        assert_eq!(index.len(), 1);
    }

    #[test]
    fn a_revision_is_new_on_every_build() {
        let inputs = ResourceInputs::default();
        let first = build_index(&inputs, &ResourceLimits::default()).revision();
        let second = build_index(&inputs, &ResourceLimits::default()).revision();
        assert_ne!(first, second);
    }

    #[test]
    fn the_published_roots_are_the_ones_the_caller_declared() {
        let inputs = inputs(
            &[],
            &[],
            vec![
                root("entry", Some("entry")),
                root("app", None),
                ResourceRoot {
                    dir: PathBuf::from("oh_modules/@ohos/library"),
                    scope: ResourceScope::Dependency {
                        kind: crate::resources::model::ResourceDependencyKind::Package,
                        name: "@ohos/library".to_string(),
                    },
                },
            ],
        );
        let index = build_index(&inputs, &ResourceLimits::default());
        assert!(index.has_root(&ResourceScope::Module("entry".to_string())));
        assert!(index.has_root(&ResourceScope::AppScope));
        assert!(index.has_root(&ResourceScope::Dependency {
            kind: crate::resources::model::ResourceDependencyKind::Package,
            name: "@ohos/library".to_string(),
        }));
        assert!(!index.has_root(&ResourceScope::Module("library".to_string())));
    }
}
