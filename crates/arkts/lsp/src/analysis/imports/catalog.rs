//! The import catalog: what every module a request can import from publishes.
//!
//! # What it indexes
//!
//! One [`CatalogModule`] per **importable target**:
//!
//! * every source file the snapshot's file table holds (the whole project after
//!   a preload) — identity [`ModuleIdentity::File`];
//! * every installed `oh_modules` package entry among them — identity
//!   [`ModuleIdentity::Package`], so a package's public specifier is preferred
//!   over a relative path into its internals;
//! * every SDK package target ([`SdkModel::resolve_target`]) whose entry file
//!   the snapshot answers for — identity [`ModuleIdentity::Sdk`], so a kit
//!   barrel's public specifier (`@kit.AbilityKit`) is preferred over the
//!   `@ohos.*` declaration it re-exports from and never the SDK's internal
//!   relative path.
//!
//! Each module carries its public export surface: exported name, the local name
//! a binding would spell, the declaration's kind and symbol spaces, whether the
//! entry is re-exported rather than declared here, the import
//! [`ImportForm`] a clause must use, a whitespace-collapsed signature, and the
//! **declaration site** (file, URI, name span) the name finally resolves to.
//! `export *` chains are expanded; a cycle stops expansion without inventing a
//! name.
//!
//! # Zero provider reads, and where the inputs come from
//!
//! [`ImportCatalog::build`] reads only what the snapshot already answers for:
//! the open documents and the published frozen inputs, through the query-phase
//! [`ModuleGraph`](crate::analysis::module_graph::ModuleGraph), which has no
//! provider seam at all. An SDK package entry (or a project file) the inputs do
//! not hold is **not** silently skipped: it is recorded in
//! [`ImportCoverage`] and makes [`ImportCoverage::complete`] false, which the
//! feature layer projects into `CompletionList.isIncomplete`. Publishing those
//! entries is the host's bounded, once-per-revision preparation
//! ([`AnalysisHost::prepare_import_surface`](crate::analysis::host::AnalysisHost::prepare_import_surface)).
//!
//! # One publication decision, two readers
//!
//! Two paths in this module answer "what does this module publish": the build
//! [`ImportCatalog::build`] performs (via `collect_exports`) and the targeted
//! [`find_export`] lookup `completionItem/resolve` uses. They share one
//! publication predicate (`keyed_exports` for a keyed row, `narrow_re_export`
//! for a star hop), so a row the type-only narrowing discards is invisible to
//! both and a later ordinary row with the same name publishes it to both. The
//! parity is a contract, not a coincidence: a resolve answer is re-derived from
//! a candidate the build produced, and it must agree with that candidate's
//! declaration, signature and form (see [`find_export`]).
//!
//! # What it retains
//!
//! Paths, names, ranges, kinds and short signature strings — never a CST, an
//! `ItemTree`, a `LoadedModule` or a document. The graph that produced the
//! catalog is dropped when the build returns, and
//! [`ImportCatalogStats::retained_bytes`] estimates what survives (deterministic
//! for equal content, and independent of source bodies).

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::imports::path_index::{ModuleList, PathModule, enumerate_module_list};
use crate::analysis::item_tree::{ExportSource, ItemEntry, SymbolSpaces};
use crate::analysis::module_graph::{LoadedModule, ModuleGraph, declaration_item};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::resolution::sdk::SdkArea;
use crate::syntax::ast::ItemKind;
use crate::syntax::green::{GreenElement, GreenNode};
use crate::syntax::tree::children_with_ranges;
use crate::syntax::typed_ast::declarations::{ContainerDecl, HeritageRelation, NodeRef};
use crate::text::{TextPosition, TextRange};

/// How many `export *` hops one module's surface may follow before the catalog
/// declares the surface incomplete.
pub const MAX_REEXPORT_DEPTH: usize = 16;
/// How many exported names one module may contribute to the catalog.
///
/// The budget counts published entries only: a name's length never contributes
/// to it, and a repeated name a keyed entry already published consumes none.
pub const MAX_MODULE_EXPORTS: usize = 4096;
/// How many modules one catalog may index.
pub const MAX_CATALOG_MODULES: usize = 65536;

/// The stable identity of the module a candidate comes from.
///
/// A display string is not an identity: `@kit.AbilityKit` and the
/// `@ohos.app.ability.UIAbility` file it re-exports from publish the same name
/// and are **different** modules a user imports differently, so deduplication
/// and resolve both key on this value rather than on a specifier spelling.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ModuleIdentity {
    /// An SDK package, by the package name resolution indexed
    /// (`@kit.AbilityKit`, `@ohos.hilog`).
    Sdk(String),
    /// An installed `oh_modules` package, by the installed package name.
    Package(String),
    /// A workspace source file, by its path.
    File(PathBuf),
}

impl ModuleIdentity {
    /// The identity as one stable display string (the package name for a
    /// package, the file name for a file).
    pub fn display(&self) -> String {
        match self {
            ModuleIdentity::Sdk(name) | ModuleIdentity::Package(name) => name.clone(),
            ModuleIdentity::File(path) => path.file_name().map_or_else(
                || path.display().to_string(),
                |name| name.to_string_lossy().into_owned(),
            ),
        }
    }
}

/// The import clause form a candidate needs.
///
/// Type-only is a form of its own rather than a flag, because it is part of the
/// candidate's identity: `import { A } from './m'` and
/// `import type { A } from './m'` are two different edits, and a file may
/// legitimately hold both for the same name in different clauses.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ImportForm {
    /// `import { A } from '…'`.
    Named,
    /// `import A from '…'`.
    Default,
    /// `import * as ns from '…'`.
    Namespace,
    /// `import type { A } from '…'`.
    TypeOnlyNamed,
    /// `import type A from '…'`.
    TypeOnlyDefault,
}

impl ImportForm {
    /// A stable one-byte tag for an on-disk format.
    ///
    /// Part of the persistent public-surface index's schema, so a variant's
    /// number must never change once published; the exhaustive match keeps the
    /// numbering in step with the enum.
    pub const fn tag(self) -> u8 {
        match self {
            ImportForm::Named => 1,
            ImportForm::Default => 2,
            ImportForm::Namespace => 3,
            ImportForm::TypeOnlyNamed => 4,
            ImportForm::TypeOnlyDefault => 5,
        }
    }

    /// The form a [`tag`](Self::tag) names, or `None` for a byte this schema
    /// does not define.
    pub const fn from_tag(tag: u8) -> Option<ImportForm> {
        match tag {
            1 => Some(ImportForm::Named),
            2 => Some(ImportForm::Default),
            3 => Some(ImportForm::Namespace),
            4 => Some(ImportForm::TypeOnlyNamed),
            5 => Some(ImportForm::TypeOnlyDefault),
            _ => None,
        }
    }

    /// Whether the clause carries the `type` modifier.
    pub const fn is_type_only(self) -> bool {
        matches!(
            self,
            ImportForm::TypeOnlyNamed | ImportForm::TypeOnlyDefault
        )
    }

    /// Whether the candidate is pulled with the default form.
    pub const fn is_default(self) -> bool {
        matches!(self, ImportForm::Default | ImportForm::TypeOnlyDefault)
    }

    /// Whether the candidate is pulled with the namespace form.
    pub const fn is_namespace(self) -> bool {
        matches!(self, ImportForm::Namespace)
    }
}

/// Which kind of module a catalog entry is, in the stable preference order the
/// catalogue ranks by (plan §6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ModuleTier {
    /// A workspace source file.
    Project,
    /// An installed `oh_modules` package entry.
    Package,
    /// An SDK kit barrel (`<subroot>/kits/**`).
    SdkKit,
    /// An SDK `@ohos.*`/`@arkts.*` declaration (`<subroot>/api/**`).
    SdkOhos,
}

/// Where a published name is finally declared: the file the resolver reaches
/// through every re-export hop, and the name token there.
///
/// This is the stable declaration identity completion puts in its resolve
/// envelope: re-deriving the candidate from it on a later snapshot cannot
/// describe a declaration the current snapshot would not offer.
///
/// The total order is the occurrence posting's key order:
/// the posting is a `BTreeMap<DeclarationSite, …>`, so its key really is this
/// identity type rather than a parallel name-keyed table. It is written by hand
/// because [`TextRange`] has no `Ord`; the order is `(path, start, end)`.
#[derive(Clone, Debug)]
pub struct DeclarationSite {
    pub path: PathBuf,
    pub name_range: TextRange,
}

impl PartialEq for DeclarationSite {
    fn eq(&self, other: &Self) -> bool {
        identity_path(&self.path).as_ref() == identity_path(&other.path).as_ref()
            && self.name_range == other.name_range
    }
}

impl Eq for DeclarationSite {}

impl std::hash::Hash for DeclarationSite {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        identity_path(&self.path).as_ref().hash(state);
        self.name_range.hash(state);
    }
}

impl PartialOrd for DeclarationSite {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DeclarationSite {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        identity_path(&self.path)
            .as_ref()
            .cmp(identity_path(&other.path).as_ref())
            .then_with(|| {
                u32::from(self.name_range.start()).cmp(&u32::from(other.name_range.start()))
            })
            .then_with(|| u32::from(self.name_range.end()).cmp(&u32::from(other.name_range.end())))
    }
}

fn identity_path(path: &Path) -> std::borrow::Cow<'_, Path> {
    #[cfg(windows)]
    {
        std::borrow::Cow::Owned(crate::text::normalize_path_spelling(path))
    }
    #[cfg(not(windows))]
    {
        std::borrow::Cow::Borrowed(path)
    }
}

/// One name a module publishes to importers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogExport {
    /// The name an import clause spells (the export table's key; `default` for
    /// a default export).
    pub exported_name: String,
    /// The local name a binding would default to: the exported name, or the
    /// declaration's own name for a default export.
    pub local_name: String,
    /// The declaration's kind at its declaring site.
    pub kind: ItemKind,
    /// The symbol spaces the declaration occupies (type/value/namespace), read
    /// off the declaration rather than guessed from its spelling.
    pub spaces: SymbolSpaces,
    /// The clause form a binding uses.
    pub form: ImportForm,
    /// The declaration's whitespace-collapsed signature, when its span names
    /// one.
    pub signature: Option<String>,
    /// The declaration the name resolves to.
    pub declaration: DeclarationSite,
}

/// One importable module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogModule {
    /// The module's target file: the file an import of it resolves to.
    pub target: PathBuf,
    /// The target's URI spelling.
    pub uri: String,
    pub identity: ModuleIdentity,
    pub tier: ModuleTier,
    /// The public entry specifier, when the target is a package or SDK entry.
    ///
    /// Verified **by construction** for this installation; the requesting
    /// file's context is still checked by `specifier_for`. The value is the
    /// package name whose own
    /// resolution ladder produced this target
    /// ([`SdkModel::resolve_target`](crate::resolution::sdk::SdkModel::resolve_target),
    /// [`ModuleGraph::package_name_of`]). A relative specifier is verified per
    /// request instead ([`ImportCatalog::specifier_for`]).
    pub entry_specifier: Option<String>,
    /// The module's public export surface, in export-table order.
    pub exports: Vec<CatalogExport>,
    /// Whether the surface is the whole one: every `export *` expanded within
    /// the depth budget and no export cap was reached.
    pub complete: bool,
}

/// One completeness hole in the catalog. Never silently dropped: the feature
/// layer folds the non-empty list into `CompletionList.isIncomplete`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoverageGap {
    /// The project's file table is not the whole project's check targets.
    ProjectTableIncomplete,
    /// A **module candidate** the table holds whose text the graph could not
    /// load. A published input that is not a module candidate (a manifest, a
    /// resource configuration file) is never recorded here — see the
    /// `is_module_candidate` predicate the build applies.
    ModuleUnreadable(PathBuf),
    /// An SDK package the SDK model indexes whose entry the inputs do not hold:
    /// its declarations are unknown to this catalog.
    SdkPackageUnpublished(String),
    /// The catalog's module cap was reached.
    ModuleCapReached,
    /// A module's export cap was reached.
    ExportCapReached(PathBuf),
    /// An `export *` chain exceeded [`MAX_REEXPORT_DEPTH`].
    ReExportDepth(PathBuf),
    /// A published name could not be resolved to its declaration (a re-export
    /// whose target is unpublished, or a merged declaration the export table
    /// names by a range no item owns).
    UnresolvedExport { module: PathBuf, name: String },
    /// A candidate list hit the caller's result cap.
    ResultCapReached,
    /// Candidate selection stopped at the current request's cancellation point.
    QueryCancelled,
}

/// What the catalog is a complete answer about.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportCoverage {
    /// Source files the snapshot's table holds (the project surface).
    pub project_files: usize,
    /// Project files the catalog loaded.
    pub project_loaded: usize,
    /// SDK packages the SDK model indexes.
    pub sdk_packages: usize,
    /// SDK packages whose entry the catalog loaded.
    pub sdk_loaded: usize,
    /// `oh_modules` package entries the catalog recognized.
    pub packages: usize,
    /// Modules whose own surface was cut (`CatalogModule::complete` false).
    pub truncated_modules: usize,
    /// Every hole, in a deterministic order.
    pub gaps: Vec<CoverageGap>,
    /// Whether the catalog's **module list** is the whole one: the project
    /// table is complete, every file it holds was loaded, and no module cap was
    /// reached.
    ///
    /// Module-path completion rests on this rather than on
    /// [`complete`](Self::complete): listing specifiers needs the *modules*, not
    /// their export surfaces, so an SDK package whose surface has not been
    /// published does not shorten a path list.
    pub module_list_complete: bool,
    /// Whether a candidate list built from this catalog may be presented as the
    /// whole one: the project table is complete, every indexed surface expanded
    /// fully, and every SDK package the model knows was loaded.
    pub complete: bool,
}

/// What one catalog build cost and holds. Measurement state: no answer depends
/// on it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportCatalogStats {
    pub modules: usize,
    pub exports: usize,
    pub sdk_kit_modules: usize,
    pub sdk_ohos_modules: usize,
    pub package_modules: usize,
    pub reexport_cycles: usize,
    /// Provider reads the build performed. Always zero: the graph has no
    /// provider seam.
    pub provider_reads: usize,
    /// Estimated bytes the catalog retains.
    pub retained_bytes: usize,
}

/// The snapshot-level import catalog (see the module docs).
#[derive(Debug)]
pub struct ImportCatalog {
    modules: Vec<CatalogModule>,
    coverage: ImportCoverage,
    stats: ImportCatalogStats,
}

/// What one catalog build produced, including the **dependency record** the
/// persistent index needs.
///
/// [`ImportCatalog::build`] drops the record (a query does not need it);
/// [`build_catalog`] with `record_consumed` keeps it, so the persistent
/// public-surface index can invalidate exactly the modules whose consumed
/// surfaces moved without a second traversal of the graph.
#[derive(Debug)]
pub(crate) struct CatalogBuild {
    pub modules: Vec<CatalogModule>,
    pub coverage: ImportCoverage,
    pub stats: ImportCatalogStats,
    /// For each module target, the files whose **own** surface was read while
    /// assembling it, in deterministic order: the module's own file, its
    /// `export *` targets and import-forwarded declarations, and every resolved
    /// import target that is itself an indexed module (the member and heritage
    /// rows resolve inherited members and annotated types through those
    /// imports).
    pub consumed: BTreeMap<PathBuf, Vec<PathBuf>>,
    /// For each module target, the digests of the surface this build published
    /// A reused row carries the previous generation's digests
    /// over unchanged.
    pub digests: BTreeMap<PathBuf, SurfaceDigests>,
    /// For each module target, the traversal holes its own surface produced
    /// ([`CoverageGap::UnresolvedExport`], [`CoverageGap::ReExportDepth`],
    /// A reused row carries the previous generation's holes over
    /// unchanged, so the coverage row this build reports is the union over
    /// **every** row, not just the ones the wave assembled. This is also why
    /// the live generation keeps the map in [`HeldSurface`]: a hole is not
    /// derivable from a row that never published the missing name.
    ///
    /// [`HeldSurface`]: crate::analysis::imports::surface::LiveSurfaceCell
    pub module_gaps: BTreeMap<PathBuf, Vec<CoverageGap>>,
}

impl ImportCatalog {
    /// Build the catalog over one frozen snapshot.
    ///
    /// One [`ModuleGraph`] serves the whole build; it is dropped when the build
    /// returns, and no `LoadedModule`, `ItemTree` or document survives.
    pub fn build(snapshot: &AnalysisSnapshot, graph: &ModuleGraph<'_>) -> ImportCatalog {
        let built = build_catalog(snapshot, graph, false, None);
        ImportCatalog {
            modules: built.modules,
            coverage: built.coverage,
            stats: built.stats,
        }
    }

    /// A catalog assembled elsewhere: the same rows, without a graph and
    /// without a build (the live generation's in-place replacement and the
    /// persistent generation both hold one).
    pub(crate) fn from_parts(
        modules: Vec<CatalogModule>,
        coverage: ImportCoverage,
        stats: ImportCatalogStats,
    ) -> ImportCatalog {
        ImportCatalog {
            modules,
            coverage,
            stats,
        }
    }

    /// Consume the catalog, returning its rows in the deterministic order.
    ///
    /// The live surface cell calls this when it is the only owner of the
    /// generation it replaces, so those rows **move** into the next generation
    /// instead of being copied.
    pub(crate) fn into_modules(self) -> Vec<CatalogModule> {
        self.modules
    }
}

/// What a **targeted rebuild** hands the assembly path: the module targets it
/// must re-assemble, the previous generation's modules keyed by target, and the
/// consumed-file record each of those modules was assembled from.
///
/// It remains a tuple of standard containers: a reuse plan is the previous
/// call's own output, fed back in, not a new fact about the catalog. Its second
/// element lends the previous rows, so a caller that keeps its map after the
/// build does not hand over ownership; [`ImportCatalog::into_modules`] is the
/// `pub(crate)` row-taking entry the live surface cell uses instead (issue
/// A `None` is a full assembly, which is what a live build and a cold
/// generation use.
/// The fourth element is the previous generation's per-module surface digests
/// when the caller keeps them: a reused row
/// carries its digest over verbatim, while `None` (the persistent index, which
/// records its own per-file digests) leaves the map absent.
///
/// The fifth is the previous generation's **per-module traversal gaps**
/// a reused row's holes are part of what the
/// catalog publishes about it, so a targeted rebuild must carry them or a
/// truncated module would be reported complete. A caller that passes `None` is
/// asserting it has already refused to reuse a generation carrying such a gap
/// (the persistent index's fail-closed guard does exactly that); this function
/// cannot reconstruct a reused module's holes from its row.
type CatalogReuse<'a> = (
    &'a BTreeSet<PathBuf>,
    &'a BTreeMap<PathBuf, CatalogModule>,
    &'a BTreeMap<PathBuf, Vec<PathBuf>>,
    Option<&'a BTreeMap<PathBuf, SurfaceDigests>>,
    Option<&'a BTreeMap<PathBuf, Vec<CoverageGap>>>,
);

/// One module's freshly assembled surface, plus the coverage holes its own
/// traversal produced and the files it was assembled from.
struct AssembledSurface {
    module: CatalogModule,
    gaps: Vec<CoverageGap>,
    consumed: Vec<PathBuf>,
    /// The module's semantic/position digests, computed from the exports this
    /// very assembly produced: no second traversal of the export
    /// table, so the digest can never describe a different surface than the row.
    digests: SurfaceDigests,
}

/// Assemble one module from source: its `export *`-expanded surface, its local
/// coverage gaps, and the files whose own surface the assembly read.
///
/// The read set is a **dependency record**, not just the export-`*` chain: the
/// member and heritage rows a module publishes resolve inherited members and
/// annotated value types through the module's own imports, so every resolved
/// import target that is itself an indexed module is recorded too. That is what
/// lets a targeted rebuild see a cross-module heritage edge (a dirty base class
/// changes its derived class's inherited members even though the derived file
/// did not move) without consulting the whole project.
fn assemble_surface(
    graph: &ModuleGraph<'_>,
    entry: PathModule,
    is_module: &dyn Fn(&Path) -> bool,
    record_consumed: bool,
    cycles: &mut usize,
) -> Option<AssembledSurface> {
    let target = entry.target;
    // The enumeration proved `ModuleGraph::load`'s precondition from the path
    // table without paying for the load; the surface half pays for it once per
    // module, exactly as before.
    let file = graph.load(&target)?;
    let mut visited = HashSet::new();
    let mut gaps = Vec::new();
    let mut read: BTreeSet<PathBuf> = BTreeSet::new();
    let (exports, complete) = collect_exports(
        graph,
        &file,
        0,
        &mut visited,
        cycles,
        &mut gaps,
        record_consumed.then_some(&mut read),
    );
    if record_consumed {
        read.insert(target.clone());
        // The module's own member surface is the projection's answer, and that
        // projection resolves a base class or an annotated type through the
        // module's imports. A dependency on a file the assembly demonstrably
        // read must be recorded, or a targeted rebuild would leave this row
        // stale. Only indexed module targets are recorded: a dependency on a
        // non-module input (an ambient declaration block, a manifest) is not a
        // surface this index can reassemble from.
        //
        // Two files can shape what an import contributes:
        //
        // * the file the **specifier** names — `import { Base } from './barrel'`
        //   reads `barrel`'s surface to learn what `Base` is, and a barrel edit
        //   can change the answer even though the declaration stays put;
        // * the file the **name resolves to** — a re-export chain ends at the
        //   declaring module, whose own surface the member projection reads.
        //
        // Both are recorded, and the specifier is recorded whether or not the
        // name resolves: `import { Base } from './b'` while `b` does not publish
        // `Base` yet resolves no binding, but `./b` is exactly the file whose
        // next edit can give this module an inherited member. Recording only
        // successfully resolved bindings would drop that edge when the
        // dependency is most likely to appear.
        for binding in &file.tree.imports {
            if let Some(path) =
                graph.resolve_specifier(&file, &binding.specifier, binding.binding_range)
                && is_module(&path)
            {
                read.insert(path);
            }
            if let Some(resolved) = graph.resolve_binding(&file, binding)
                && is_module(&resolved.path)
            {
                read.insert(resolved.path);
            }
        }
    }
    let digests = surface_digests(graph, &file, &exports, complete, &gaps);
    Some(AssembledSurface {
        module: CatalogModule {
            target,
            uri: entry.uri,
            identity: entry.identity,
            tier: entry.tier,
            entry_specifier: entry.entry_specifier,
            exports,
            complete,
        },
        gaps,
        consumed: read.into_iter().collect(),
        digests,
    })
}

/// Whether a previous module row still describes the module list entry: the
/// target is the same by construction, so the path-level facts must agree too.
/// A disagreement means package/SDK resolution moved without a file surface
/// moving, and the module has to be re-assembled.
fn same_module_metadata(previous: &CatalogModule, entry: &PathModule) -> bool {
    previous.uri == entry.uri
        && previous.identity == entry.identity
        && previous.tier == entry.tier
        && previous.entry_specifier == entry.entry_specifier
}

/// The catalog's coverage from the **module list** and the assembled module
/// rows — the accounting split out of the assembly loop so a targeted rebuild
/// can compute the same coverage from rows it reused and rows it assembled.
///
/// Every field is a function of the enumeration, the rows' `complete` flags and
/// the traversal gaps the fresh assemblies produced. Nothing here reads a
/// previous generation's coverage: the same function runs for a cold build, a
/// full rebuild and a targeted rebuild, which is what makes the three agree
/// field for field.
fn coverage_from(
    snapshot: &AnalysisSnapshot,
    list: &ModuleList,
    modules: &[CatalogModule],
    traversal_gaps: Vec<CoverageGap>,
) -> ImportCoverage {
    // Every module whose surface is cut is a gap, whether its row was just
    // assembled or reused: `complete` is persisted with the row, so the flag is
    // the same fact in both cases.
    let truncated = modules
        .iter()
        .filter(|module| !module.complete)
        .map(|module| module.target.clone())
        .collect();
    coverage_from_truncated(snapshot, list, &truncated, traversal_gaps)
}

/// [`coverage_from`] for a caller that already keeps the set of modules whose
/// surface is cut.
///
/// The live generation carries that set, so a targeted publish rebuilds the
/// coverage from the holes it already holds instead of walking every row. The
/// accounting is the same function a full build uses — this is the one place
/// that turns the row facts into coverage — so the two paths cannot disagree.
pub(crate) fn coverage_from_truncated(
    snapshot: &AnalysisSnapshot,
    list: &ModuleList,
    truncated: &BTreeSet<PathBuf>,
    traversal_gaps: Vec<CoverageGap>,
) -> ImportCoverage {
    let mut gaps: Vec<CoverageGap> = Vec::new();
    if !snapshot.project_inputs_complete() {
        gaps.push(CoverageGap::ProjectTableIncomplete);
    }
    for path in &list.module_unreadable {
        gaps.push(CoverageGap::ModuleUnreadable(path.clone()));
    }
    if list.cap_reached {
        gaps.push(CoverageGap::ModuleCapReached);
    }
    for name in &list.sdk_unpublished {
        gaps.push(CoverageGap::SdkPackageUnpublished(name.clone()));
    }
    for target in truncated {
        gaps.push(CoverageGap::ExportCapReached(target.clone()));
    }
    gaps.extend(traversal_gaps);
    gaps.sort_by_key(|gap| format!("{gap:?}"));
    gaps.dedup();

    let truncated_modules = truncated.len();
    let complete = gaps.is_empty() && truncated_modules == 0;
    let module_list_complete = snapshot.project_inputs_complete()
        && list.project_loaded == list.project_files
        && !list.cap_reached;
    ImportCoverage {
        project_files: list.project_files,
        project_loaded: list.project_loaded,
        sdk_packages: list.sdk_packages,
        sdk_loaded: list.sdk_loaded,
        packages: list.package_modules,
        truncated_modules,
        gaps,
        module_list_complete,
        complete,
    }
}

/// What the assembled rows cost and hold.
fn stats_from(
    list: &ModuleList,
    modules: &[CatalogModule],
    reexport_cycles: usize,
) -> ImportCatalogStats {
    let exports = modules.iter().map(|module| module.exports.len()).sum();
    let sdk_kit_modules = modules
        .iter()
        .filter(|module| module.tier == ModuleTier::SdkKit)
        .count();
    let sdk_ohos_modules = modules
        .iter()
        .filter(|module| module.tier == ModuleTier::SdkOhos)
        .count();
    ImportCatalogStats {
        modules: modules.len(),
        exports,
        sdk_kit_modules,
        sdk_ohos_modules,
        package_modules: list.package_modules,
        reexport_cycles,
        provider_reads: 0,
        retained_bytes: retained_bytes(modules),
    }
}

/// Build the catalog over one frozen snapshot, optionally recording each
/// module's consumed-file set.
///
/// This is the **single** assembly path: the persistent index rebuilds through
/// it, so a generation can never describe a surface the live build would not.
///
/// `reuse` is the targeted-rebuild plan (see [`CatalogReuse`]): every module
/// whose target is not in the plan's reassemble set and whose previous row still
/// matches the module list is carried over instead of being assembled, while
/// the coverage is computed from the union of reused and assembled rows by the
/// same [`coverage_from`] a full build uses. A `None` assembles every module.
pub(crate) fn build_catalog(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    record_consumed: bool,
    reuse: Option<CatalogReuse<'_>>,
) -> CatalogBuild {
    // The module list is derived once for both indexes: this
    // function extends each entry with its surface, the path/package index
    // keeps the entry as it is, so the two can never list different modules.
    let list = enumerate_module_list(snapshot, graph);
    build_catalog_with_list(snapshot, graph, record_consumed, reuse, &list)
}

/// [`build_catalog`] over a module list the caller already derived (issue
///
/// The live public-surface generation enumerates the list once per semantic
/// generation and re-assembles against it, so an edit never re-enumerates the
/// project's path table. A full generation uses this function; a targeted
/// publish applies the same [`assemble_surface`] projection to the wave alone
/// ([`assemble_wave`]). The list is a **path-level** fact
/// ([`enumerate_module_list`] reads no surface), so passing the same list a
/// full build would derive is exactly equivalent — both paths keep that
/// equivalence because coverage and metadata comparison read this list, not a
/// re-derived one.
pub(crate) fn build_catalog_with_list(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
    record_consumed: bool,
    reuse: Option<CatalogReuse<'_>>,
    list: &ModuleList,
) -> CatalogBuild {
    let module_targets: BTreeSet<PathBuf> = list
        .modules
        .iter()
        .map(|module| module.target.clone())
        .collect();
    let is_module = |path: &Path| module_targets.contains(path);
    let mut modules: Vec<CatalogModule> = Vec::with_capacity(list.modules.len());
    let mut cycles = 0usize;
    let mut traversal_gaps: Vec<CoverageGap> = Vec::new();
    let mut consumed: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    let mut digests: BTreeMap<PathBuf, SurfaceDigests> = BTreeMap::new();
    let mut module_gaps: BTreeMap<PathBuf, Vec<CoverageGap>> = BTreeMap::new();

    let (reassemble, previous, previous_consumed, previous_digests, previous_gaps) = match reuse {
        Some((reassemble, previous, consumed, digests, gaps)) => (
            Some(reassemble),
            Some(previous),
            Some(consumed),
            digests,
            gaps,
        ),
        None => (None, None, None, None, None),
    };

    for entry in &list.modules {
        let target = entry.target.clone();
        let reusable = reassemble.is_some_and(|set| !set.contains(&target))
            && previous
                .as_ref()
                .and_then(|rows| rows.get(&target))
                .is_some_and(|module| same_module_metadata(module, entry));
        if reusable {
            // The row and the files it was assembled from are carried over
            // verbatim: a targeted rebuild changes the work, never the row. An
            // owned plan moves the row instead of copying it.
            let row = previous
                .and_then(|rows| rows.get(&target))
                .cloned()
                .expect("the reusable row was just looked up");
            if record_consumed {
                consumed.insert(
                    target.clone(),
                    previous_consumed
                        .and_then(|previous| previous.get(&target).cloned())
                        .unwrap_or_default(),
                );
            }
            if let Some(previous_digests) = previous_digests
                && let Some(digest) = previous_digests.get(&target)
            {
                digests.insert(target.clone(), digest.clone());
            }
            // The row's holes travel with the row: a reused truncated module
            // must keep its `UnresolvedExport`/`ReExportDepth`, or the coverage
            // row would lose the very evidence that makes the answer incomplete.
            if let Some(previous_gaps) = previous_gaps
                && let Some(gaps) = previous_gaps.get(&target)
            {
                module_gaps.insert(target.clone(), gaps.clone());
            }
            modules.push(row);
            continue;
        }
        match assemble_surface(
            graph,
            entry.clone(),
            &is_module,
            record_consumed,
            &mut cycles,
        ) {
            Some(assembled) => {
                if record_consumed {
                    consumed.insert(assembled.module.target.clone(), assembled.consumed);
                }
                digests.insert(assembled.module.target.clone(), assembled.digests);
                if !assembled.gaps.is_empty() {
                    module_gaps.insert(assembled.module.target.clone(), assembled.gaps);
                }
                modules.push(assembled.module);
            }
            // The enumeration proved the path table can spell this module, so a
            // failed load is a real hole, exactly as before.
            None => traversal_gaps.push(CoverageGap::ModuleUnreadable(target)),
        }
    }

    // Every row's holes, in the list's own order, plus the modules the
    // enumeration could not load at all. `coverage_from` sorts and dedups, so
    // the union is the same value a full build computes from one assembly pass.
    let mut all_gaps: Vec<CoverageGap> = Vec::new();
    for entry in &list.modules {
        if let Some(gaps) = module_gaps.get(&entry.target) {
            all_gaps.extend(gaps.iter().cloned());
        }
    }
    all_gaps.extend(traversal_gaps);
    let coverage = coverage_from(snapshot, list, &modules, all_gaps);
    let stats = stats_from(list, &modules, cycles);
    CatalogBuild {
        modules,
        coverage,
        stats,
        consumed,
        digests,
        module_gaps,
    }
}

/// One wave's freshly assembled row, plus the facts its assembly produced.
///
/// This is the targeted-publish input: the live surface cell keeps
/// the generation's row table and replaces only these rows in place, so a fixed
/// local edit assembles the fanout instead of re-deriving the whole table.
pub(crate) struct WaveRow {
    pub module: CatalogModule,
    /// The files whose own surface this assembly read (`CatalogBuild::consumed`'s
    /// per-module record).
    pub consumed: Vec<PathBuf>,
    /// The module's own traversal holes (`CatalogBuild::module_gaps`'s
    /// per-module record).
    pub gaps: Vec<CoverageGap>,
    /// The semantic/position digests of the row this assembly produced.
    pub digests: SurfaceDigests,
}

/// Assemble only `wave`, against a module list and row table the caller
/// already holds.
///
/// This is the one assembly path ([`assemble_surface`]) applied to the wave
/// alone, not a second way to derive a surface: the caller compares each
/// returned row with the previous one and carries the comparison's result into
/// its generation. `index` maps every listed target to its row position;
/// `previous` is the row table the caller is about to replace in place.
///
/// `None` means the caller must rebuild from source: a wave target is missing
/// from the list or the index, its path-level metadata moved (a package/SDK
/// resolution change), or it no longer loads. Every one of those makes "replace
/// this row in place" unprovable, and a full build is the conservative answer.
pub(crate) fn assemble_wave(
    graph: &ModuleGraph<'_>,
    list: &ModuleList,
    index: &BTreeMap<PathBuf, usize>,
    previous: &[CatalogModule],
    wave: &BTreeSet<PathBuf>,
) -> Option<(Vec<WaveRow>, usize)> {
    if previous.len() != list.modules.len() || index.len() != list.modules.len() {
        return None;
    }
    let is_module = |path: &Path| index.contains_key(path);
    let mut rows = Vec::with_capacity(wave.len());
    let mut cycles = 0usize;
    for target in wave {
        let position = *index.get(target)?;
        let entry = list.modules.get(position)?;
        if entry.target != *target || !same_module_metadata(&previous[position], entry) {
            return None;
        }
        let assembled = assemble_surface(graph, entry.clone(), &is_module, true, &mut cycles)?;
        rows.push(WaveRow {
            module: assembled.module,
            consumed: assembled.consumed,
            gaps: assembled.gaps,
            digests: assembled.digests,
        });
    }
    Some((rows, cycles))
}

impl ImportCatalog {
    /// Every indexed module, in the deterministic tier/identity order.
    pub fn modules(&self) -> &[CatalogModule] {
        &self.modules
    }

    pub fn coverage(&self) -> &ImportCoverage {
        &self.coverage
    }

    pub fn stats(&self) -> &ImportCatalogStats {
        &self.stats
    }

    /// Whether the catalog may be presented as the whole answer (see
    /// [`ImportCoverage::complete`]).
    pub fn is_complete(&self) -> bool {
        self.coverage.complete
    }

    /// The verified module specifier an import in `from` uses for `module`:
    /// the public package/SDK entry specifier when the module has one (verified
    /// by construction, see [`CatalogModule::entry_specifier`]), else the best
    /// relative specifier **the shared resolver resolves back to the target**.
    ///
    /// `None` means no specifier would reach the target from this file, so no
    /// edit is offered — a wrong guess never reaches the user.
    pub fn specifier_for(
        &self,
        graph: &ModuleGraph<'_>,
        from: &LoadedModule,
        module: &CatalogModule,
    ) -> Option<String> {
        if let Some(entry) = &module.entry_specifier {
            // A name-keyed package row may belong to another module's or a
            // nested package's installation. The requesting file's resolver
            // must select this exact entry before an import edit is offered.
            if matches!(module.identity, ModuleIdentity::Package(_))
                && graph
                    .resolve_specifier(from, entry, TextRange::empty(0u32.into()))
                    .as_ref()
                    != Some(&module.target)
            {
                return None;
            }
            return Some(entry.clone());
        }
        if let Some(owner) = graph.package_owner(&module.target)
            && graph
                .package_owner(&from.path)
                .is_none_or(|from_owner| from_owner.install_dir != owner.install_dir)
        {
            // Reuse the source suffix/index spelling ladder relative to the
            // package root, then prove the package subpath in the caller's own
            // resolution context. The anchor is only a lexical base; no file
            // named index.ets is read or required here.
            let anchor = owner.install_dir.join("index.ets");
            return relative_specifiers(&anchor, &module.target)
                .into_iter()
                .filter_map(|relative| {
                    relative
                        .strip_prefix("./")
                        .map(|tail| format!("{}/{tail}", owner.name))
                })
                .find(|specifier| {
                    graph
                        .resolve_specifier(from, specifier, TextRange::empty(0u32.into()))
                        .as_ref()
                        == Some(&module.target)
                });
        }
        relative_specifiers(&from.path, &module.target)
            .into_iter()
            .find(|specifier| {
                graph
                    .resolve_specifier(from, specifier, TextRange::empty(0u32.into()))
                    .is_some_and(|resolved| resolved == module.target)
            })
    }
}

impl CatalogModule {
    /// The specifiers an import in `from` could spell for this module, best
    /// first, **unverified**.
    ///
    /// Module-path completion filters candidates on this without paying a
    /// resolver round trip per module, and verifies only the survivors;
    /// [`ImportCatalog::specifier_for`] is the verified single answer.
    pub fn candidate_specifiers(&self, from: &LoadedModule) -> Vec<String> {
        candidate_specifiers_for(self.entry_specifier.as_deref(), &self.target, from)
    }
}

/// The specifiers an import in `from` could spell for a module whose
/// package/SDK entry name is `entry_specifier` and whose target is `target`,
/// best first, **unverified**.
///
/// The one derivation behind [`CatalogModule::candidate_specifiers`] and
/// [`PathModule::candidate_specifiers`](crate::analysis::imports::PathModule::candidate_specifiers),
/// so the export catalog and the path/package index offer the same spellings.
pub(crate) fn candidate_specifiers_for(
    entry_specifier: Option<&str>,
    target: &Path,
    from: &LoadedModule,
) -> Vec<String> {
    match entry_specifier {
        Some(entry) => vec![entry.to_owned()],
        None => relative_specifiers(&from.path, target),
    }
}

/// Whether a published input is a **module candidate** the catalog indexes and
/// may report [`CoverageGap::ModuleUnreadable`] for.
///
/// The one discriminator is the **language model**: a path the snapshot's
/// language derivation answers for is source text, and only source text is a
/// module. [`AnalysisSnapshot::language_for_path`] — itself the shared
/// [`Inputs::language_of`](crate::base_db::Inputs::language_of) derivation the
/// parse configuration, the loader's import planning and every other reader
/// consult — answers `None` for a project manifest (`oh-package.json5`,
/// `build-profile.json5`) or a resource configuration file the preload
/// publishes for the resolution ladder, and `Some(LanguageKind::…)` for
/// `ets`/`ts`/`.d.ets`/`.d.ts`. Those inputs are therefore not modules: they
/// are not counted as project surface, and they cannot be unreadable modules
///
/// Extension membership is deliberately **not** the rule: the project's file
/// walker ([`crate::project::discover::is_source_file`]) lists `json5`/`json`
/// among the files it collects and would answer `true` for exactly the
/// manifests this predicate excludes.
pub(crate) fn is_module_candidate(snapshot: &AnalysisSnapshot, path: &Path) -> bool {
    snapshot.language_for_path(path).is_some()
}

/// The export `name` the module at `file` publishes, following its keyed export
/// table and then its `export *` chains exactly as [`ImportCatalog::build`]
/// does.
///
/// This is the targeted lookup `completionItem/resolve` re-derives a candidate
/// from: it reaches the same [`CatalogExport`] the catalog build produced (same
/// declaration site, same signature, same form) without re-indexing the
/// project, so resolve can never describe a candidate the catalog would not
/// offer and never needs the whole catalog in memory.
///
/// # Contract: parity with the built catalog
///
/// For every module and name, this lookup and the surface
/// [`ImportCatalog::build`] publishes for that module agree: the same
/// declaration site, signature and form, and `None` exactly when the name is
/// unpublished. Both paths share one publication predicate — `keyed_exports`
/// for the keyed rows, `narrow_re_export` for a star hop — so a row the
/// `type` modifier emptied is invisible to both and a **later ordinary row**
/// publishes the name to both. In particular this lookup must keep scanning
/// past a narrowed-away row instead of concluding from the first row spelling
/// the name that the name is unpublished.
///
/// [`ModuleGraph::resolve_export`] answers the same declaration identity for
/// the same name: it selects the first **publishing** site on the same
/// [`published_spaces`](crate::analysis::item_tree::published_spaces) rule, so
/// the namespace member surface built on it and this catalog cannot name two
/// different declarations for one name. The one deliberate
/// difference is the name **no** row publishes: the catalog offers no clause
/// (fail closed), while the resolver still answers the first row that resolves
/// at all, because a written import binding must keep resolving through a
/// `type`-modified row.
pub fn find_export(
    graph: &ModuleGraph<'_>,
    file: &Arc<LoadedModule>,
    name: &str,
) -> Option<CatalogExport> {
    find_export_at(graph, file, name, 0, &mut HashSet::new())
}

fn find_export_at(
    graph: &ModuleGraph<'_>,
    file: &Arc<LoadedModule>,
    name: &str,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> Option<CatalogExport> {
    if depth > MAX_REEXPORT_DEPTH || !visited.insert(file.path.clone()) {
        return None;
    }
    let mut gaps = Vec::new();
    if let Some(export) =
        keyed_exports(graph, file, &mut gaps).find(|export| export.exported_name == name)
    {
        visited.remove(&file.path);
        return Some(export);
    }
    if name != "default" {
        for star in &file.tree.stars {
            let Some(target) =
                graph.resolve_specifier(file, &star.specifier, TextRange::empty(0u32.into()))
            else {
                continue;
            };
            let Some(target_file) = graph.load(&target) else {
                continue;
            };
            if let Some(export) = find_export_at(graph, &target_file, name, depth + 1, visited) {
                visited.remove(&file.path);
                // A name the star's `type` modifier emptied is exactly as
                // unpublished as one the module never had; the next star may
                // still publish it.
                if let Some(export) = narrow_re_export(export, star.type_only) {
                    return Some(export);
                }
            }
        }
    }
    visited.remove(&file.path);
    None
}

/// The exports this file's **own keyed export table** publishes, in table
/// order.
///
/// This is the one publication predicate the two catalog paths share:
/// [`collect_exports`] folds the whole sequence into a module's surface (adding
/// its dedup and cap), and [`find_export_at`] takes the first element spelling
/// the name it asks for. A row the clause's `type` modifier emptied — or whose
/// declaration cannot be reached — never appears in the sequence, so it can
/// take no name's slot in either path; a scan for one name must therefore keep
/// looking past it. Selecting the first row *by name* instead is exactly the
/// divergence records, where the build published a name through a
/// later row while the targeted lookup answered `None`.
///
/// A row that does not publish is recorded in `gaps` (an
/// [`CoverageGap::UnresolvedExport`] for a row whose declaration is
/// unreachable, nothing for one the narrowing emptied). [`find_export_at`]
/// discards those gaps on purpose: a resolve answer never claims the whole
/// surface, so a hole in it changes nothing there.
///
/// # The resolver's own selection
///
/// [`ModuleGraph::resolve_export`] — the third reader of the same table, and
/// the one the namespace member surface answers `ns.name` through — selects
/// rows by the same rule (first publishing site wins, a `type`-emptied row
/// skipped; see `module_graph::entry_publishes`). It does not call this
/// iterator, because the declaration identity it must answer with has to be
/// resolved *inside* its own export chain: the catalog reaches a row's target
/// through [`ModuleGraph::forward_target`], which starts a **fresh** chain per
/// hop, so routing the resolver through it would restart the path guard at
/// every hop and could not terminate a re-export cycle. The two readers
/// therefore share the rule (`published_spaces`, on the declaration's own
/// item), not one iterator call —.
fn keyed_exports<'a>(
    graph: &'a ModuleGraph<'_>,
    file: &'a Arc<LoadedModule>,
    gaps: &'a mut Vec<CoverageGap>,
) -> impl Iterator<Item = CatalogExport> + 'a {
    file.tree
        .exports
        .iter()
        .filter_map(move |entry| catalog_export(graph, file, entry, gaps))
}

/// The SDK package names whose entry file each resolves to, keyed by entry
/// path. Built from the SDK model's own package index (no file is read here):
/// a package is listed exactly when [`SdkModel::resolve_target`] names it.
///
/// [`SdkModel::resolve_target`]: crate::resolution::sdk::SdkModel::resolve_target
pub(crate) fn sdk_package_entries(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
) -> BTreeMap<PathBuf, String> {
    let view = graph.view();
    let mut entries = BTreeMap::new();
    for name in snapshot.sdk.packages() {
        let Some(target) = snapshot.sdk.resolve_target(name) else {
            continue;
        };
        if !sdk_package_is_importable(&snapshot.sdk, target.path()) {
            continue;
        }
        let Some(entry) = target.resolve_entry(&view) else {
            continue;
        };
        // `packages()` is sorted, so the first name for one entry wins
        // deterministically (an SDK that indexes two names for one file, such
        // as a kit with both spellings, keeps the lexicographically first).
        entries
            .entry(crate::base_db::path_key(&entry))
            .or_insert_with(|| name.to_string());
    }
    entries
}

/// Whether an SDK package is an **importable module** rather than an ambient
/// declaration area.
///
/// The resolution layer classifies the layout ([`SdkArea`]): a declaration
/// under `api/**` (outside `api/global/**`) or `kits/**` is reachable only
/// through an import, so its package name is a specifier a user can write. A
/// `component/**`, `api/global/**` or top-level declaration is an ambient
/// global (`Text`, `Resource`) — its file stem is not a module specifier, and a
/// package entry that does not answer for it is not an import-surface gap.
pub fn sdk_package_is_importable(sdk: &crate::resolution::sdk::SdkModel, path: &Path) -> bool {
    matches!(sdk.area_of(path), SdkArea::Api | SdkArea::Kits)
}

/// The public export surface of `file`, expanded through `export *` chains.
///
/// The keyed half of the surface is exactly the sequence [`keyed_exports`]
/// publishes, folded through the dedup and cap below; the star half narrows
/// each expanded name through the same [`narrow_re_export`] the targeted lookup
/// uses. Sharing those two predicates with [`find_export_at`] is what keeps the
/// catalog and `completionItem/resolve` in agreement (see [`find_export`]).
///
/// `complete` is false exactly when a **distinct** exported name was dropped by
/// [`MAX_MODULE_EXPORTS`] or an `export *` chain exceeded
/// [`MAX_REEXPORT_DEPTH`]; a **cycle** stops expansion without making the
/// surface incomplete (the names already seen are the correct surface — a cycle
/// contributes nothing new). The cap is a count of collected entries: neither a
/// name's length nor a duplicate consumes it, so a surface at exactly the cap is
/// whole while the first dropped entry past it is not.
fn collect_exports(
    graph: &ModuleGraph<'_>,
    file: &Arc<LoadedModule>,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
    cycles: &mut usize,
    gaps: &mut Vec<CoverageGap>,
    mut read: Option<&mut BTreeSet<PathBuf>>,
) -> (Vec<CatalogExport>, bool) {
    if depth > MAX_REEXPORT_DEPTH {
        gaps.push(CoverageGap::ReExportDepth(file.path.clone()));
        return (Vec::new(), false);
    }
    if !visited.insert(file.path.clone()) {
        *cycles += 1;
        return (Vec::new(), true);
    }
    if let Some(read) = read.as_deref_mut() {
        read.insert(file.path.clone());
        // A **keyed re-export** (`export { X } from './y'`, and the
        // `export * as ns from './y'` alias) is not a `tree.imports` clause and
        // is not a fallthrough star: its specifier target is read while the
        // export table is followed, so it would otherwise be missing from the
        // dependency record. Record it at every file the `export *` recursion
        // reaches, so an intermediate re-export hop can invalidate its
        // importers when the hop's target changes.
        for entry in &file.tree.exports {
            let (specifier, at) = match &entry.source {
                ExportSource::ReExport {
                    specifier,
                    imported_range,
                    ..
                } => (specifier, *imported_range),
                ExportSource::Star {
                    specifier,
                    alias_range,
                } => (specifier, *alias_range),
                _ => continue,
            };
            if let Some(target) = graph.resolve_specifier(file, specifier, at) {
                read.insert(target);
            }
        }
    }
    let mut exports: Vec<CatalogExport> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut complete = true;
    for export in keyed_exports(graph, file, gaps) {
        // The cap counts the entries the surface **publishes**: a repeated name
        // is no entry at all, so a duplicate exactly at the cap is not a
        // truncation. The check sits after the dedup for that reason, and never
        // reads the name's length.
        if !seen.insert(export.exported_name.clone()) {
            continue;
        }
        if exports.len() >= MAX_MODULE_EXPORTS {
            complete = false;
            break;
        }
        exports.push(export);
    }
    // Fallthrough star re-exports: they never publish a default, and a name a
    // keyed entry already published wins over the star.
    for star in &file.tree.stars {
        // Once the cap has already cost this surface a name, no further star
        // can add one: stop before resolving them.
        if exports.len() >= MAX_MODULE_EXPORTS && !complete {
            break;
        }
        let Some(target) =
            graph.resolve_specifier(file, &star.specifier, TextRange::empty(0u32.into()))
        else {
            continue;
        };
        let Some(target_file) = graph.load(&target) else {
            continue;
        };
        let (star_exports, star_complete) = collect_exports(
            graph,
            &target_file,
            depth + 1,
            visited,
            cycles,
            gaps,
            read.as_deref_mut(),
        );
        complete &= star_complete;
        for export in star_exports {
            if export.exported_name == "default" {
                continue;
            }
            // A name the type-only narrowing emptied carries no meaning at all,
            // exactly as a keyed `export type` entry that cannot be narrowed
            // publishes nothing: it must not consume the cap or take the slot
            // of a later star's surviving name.
            let Some(export) = narrow_re_export(export, star.type_only) else {
                continue;
            };
            if !seen.insert(export.exported_name.clone()) {
                continue;
            }
            if exports.len() >= MAX_MODULE_EXPORTS {
                complete = false;
                break;
            }
            exports.push(export);
        }
    }
    visited.remove(&file.path);
    (exports, complete)
}

/// One **public member** a declaration publishes, tied to its owner's
/// declaration identity.
///
/// The owner is identified exactly as a declaration site is (`path` plus the
/// name token's range), so a member row and the export row that publishes its
/// owner agree on identity, and a consumer can walk from a candidate to its
/// members without loading a CST or a `LoadedModule`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct MemberRow {
    pub owner_path: PathBuf,
    pub owner_start: u32,
    pub owner_end: u32,
    pub name: String,
    /// The member's own declaration kind (`Field`, `Function`, `EnumMember`, a
    /// nested `Class`/`Interface`, a namespace's declarations, ...), exactly as
    /// the member surface classifies it.
    pub kind: ItemKind,
}

/// One **heritage relation** a declaration spells (`extends`/`implements`).
///
/// It records the clause's own spelling — `name` is the leading dotted
/// identifier, `target` the whole entry including generic arguments — because
/// resolving a base to a declaration is the resolver's job; an index that
/// guessed one would be a second resolution truth. `owner_*` is the declaring
/// identity, the same one a [`MemberRow`] uses.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct HeritageRow {
    pub owner_path: PathBuf,
    pub owner_start: u32,
    pub owner_end: u32,
    pub relation: HeritageRelation,
    pub name: String,
    pub target: String,
}

/// The top-level class/struct/interface declarations of `root`, keyed by the
/// name token the outline records for them.
///
/// The catalog publishes rows for a file's own exports, whose declarations are
/// direct children of the source file; the key is the export's declaration
/// identity, not a name search.
fn container_declarations(root: &GreenNode) -> BTreeMap<(u32, u32), ContainerDecl> {
    children_with_ranges(root, TextPosition::new(0))
        .into_iter()
        .filter_map(|(element, range)| match element {
            GreenElement::Node(node) => ContainerDecl::cast(NodeRef::new(&node, range.start())),
            GreenElement::Token(_) => None,
        })
        .filter_map(|decl| {
            decl.name().map(|name| {
                (
                    (
                        u32::from(name.range().start()),
                        u32::from(name.range().end()),
                    ),
                    decl,
                )
            })
        })
        .collect()
}

/// The heritage rows one declaration publishes, read through the typed view.
///
/// An empty clause (`class A extends {}`) and an entry whose spelling has no
/// leading name are dropped: the view keeps them as fail-closed entries a
/// resolver can see, while the published surface has no target to key a row
/// on.
fn heritage_spelling(decl: &ContainerDecl) -> Vec<(HeritageRelation, String, String)> {
    decl.heritage()
        .into_iter()
        .filter_map(|entry| {
            let name = entry.target_name();
            (!name.is_empty()).then(|| (entry.relation(), name, entry.target_text()))
        })
        .collect()
}

/// The public members and heritage relations `exports` publish for
/// declarations that live in `path`.
///
/// Members are the **projection's own answer**: the export's declaration site
/// is resolved to its declaration ([`SdkSurface::declaration_at`], by identity)
/// and its member surface read
/// ([`SdkSurface::members_of`]), so every branch the live member builder has is
/// shared — an enum publishes its `EnumMember`s, a class its fields, methods,
/// nested types and inherited members, a namespace its declarations *and* the
/// names its `export { … }` rows synthesize, and an annotated variable the
/// members of the type its annotation names. Re-walking an item here would be a
/// narrower second implementation; this is deliberately the projection's own
/// walk.
///
/// A declaration published under several names contributes one row per member
/// (the set deduplicates), and the owner identity stays the **export's**
/// declaration site, so a consumer reaches the rows from the candidate it
/// already holds.
pub(crate) fn own_members_and_heritage(
    snapshot: &AnalysisSnapshot,
    semantics: &crate::analysis::semantics::Semantics<'_, '_>,
    path: &Path,
    exports: &[CatalogExport],
) -> OwnSurfaceRows {
    let mut rows = OwnSurfaceRows::default();
    let Some(parsed) = snapshot.parse_file(path) else {
        return rows;
    };
    // The own-surface projection only exists for a file the module graph can
    // load; a path it cannot load publishes no rows at all (the same gate the
    // pre-facade implementation applied before asking the surface).
    if semantics.graph().load(path).is_none() {
        return rows;
    }
    let containers = container_declarations(&parsed.output.green);
    let mut members: BTreeSet<MemberRow> = BTreeSet::new();
    let mut heritage: BTreeSet<HeritageRow> = BTreeSet::new();
    for export in exports {
        if export.declaration.path != path {
            continue;
        }
        let owner_start = u32::from(export.declaration.name_range.start());
        let owner_end = u32::from(export.declaration.name_range.end());
        // The declarations this row publishes members for, resolved the way the
        // live member surface resolves them:
        //
        // * the row's **own declaration identity** decides when it names a
        //   declaration — a nested declaration that shares a name with a later
        //   top-level one must not shadow it;
        // * a row that names no declaration item — the `export * as ns from '…'`
        //   row, whose site is its alias token — resolves through the graph's
        //   export ladder, which is the same ladder the live path walks, and
        //   whose module-target answer is the forwarded module's public surface.
        //
        // An **ambient-only** declaration file is deliberately not a case here:
        // ambient areas are disjoint from the importable package areas, so such
        // a file is never an indexed module (see the architecture note's limit);
        // a name only it declares therefore publishes no rows at all, and this
        // resolution never sees one.
        let members_of_owner = |file, name_range| {
            let set =
                semantics.members_of_site(crate::analysis::semantics::DefSite { file, name_range });
            match set {
                crate::analysis::semantics::Members::Set(set) => Some(set),
                crate::analysis::semantics::Members::Absent(_) => None,
            }
        };
        let mut answered = None;
        if let Some(file) = snapshot.file_id_for_path(&export.declaration.path) {
            answered = members_of_owner(file, export.declaration.name_range);
        }
        if answered.is_none()
            && let Some(resolved) = semantics.resolve_export(path, &export.exported_name)
            && let Some(file) = snapshot.file_id_for_path(&resolved.path)
        {
            answered = if resolved.module_target {
                match semantics.module_members(file) {
                    crate::analysis::semantics::Members::Set(set) => Some(set),
                    crate::analysis::semantics::Members::Absent(_) => None,
                }
            } else {
                members_of_owner(file, resolved.name_range)
            };
        }
        match answered {
            Some(set) => {
                for member in set.members() {
                    members.insert(MemberRow {
                        owner_path: path.to_path_buf(),
                        owner_start,
                        owner_end,
                        name: member.name().to_string(),
                        kind: member.kind(),
                    });
                }
            }
            None => {
                // The row could not be resolved to anything: recorded as a gap
                // in the generation's stats rather than silently answering no
                // members, so an unresolved forwarded module is visible instead
                // of looking like an empty surface.
                rows.unresolved_owners += 1;
            }
        }
        let owner_key = (
            u32::from(export.declaration.name_range.start()),
            u32::from(export.declaration.name_range.end()),
        );
        let Some(decl) = containers.get(&owner_key) else {
            continue;
        };
        for (relation, name, target) in heritage_spelling(decl) {
            heritage.insert(HeritageRow {
                owner_path: path.to_path_buf(),
                owner_start,
                owner_end,
                relation,
                name,
                target,
            });
        }
    }
    rows.members = members.into_iter().collect();
    rows.heritage = heritage.into_iter().collect();
    rows
}

/// What one file's own export rows publish: its member and heritage rows, and
/// how many of its rows could not be resolved to a declaration at all.
#[derive(Debug, Clone, Default)]
pub(crate) struct OwnSurfaceRows {
    pub members: Vec<MemberRow>,
    pub heritage: Vec<HeritageRow>,
    /// Export rows whose declaration could not be resolved — a forwarded
    /// module that is missing or unparsable, for instance. The rows are empty
    /// for such a name, and this count is what keeps that from being
    /// indistinguishable from a genuinely empty surface.
    pub unresolved_owners: usize,
}

/// The digest of one file's **own** public surface.
///
/// It is what the persistent index keys invalidation on: the file's keyed
/// exports (name, local name, kind, spaces, form, signature and the declaration
/// site they resolve to) and its `export *` edges (specifier and `type`
/// modifier), in source order and without following a single edge. A body edit
/// leaves every one of those bytes alone, so a body-only edit cannot invalidate
/// a shard; a surface edit changes the digest and invalidates exactly the
/// modules whose consumed set names the file.
pub(crate) fn own_surface_digest(
    snapshot: &AnalysisSnapshot,
    semantics: &crate::analysis::semantics::Semantics<'_, '_>,
    file: &Arc<LoadedModule>,
) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    let mut gaps = Vec::new();
    let exports: Vec<CatalogExport> = keyed_exports(semantics.graph(), file, &mut gaps).collect();
    for export in &exports {
        hasher.update(export.exported_name.as_bytes());
        hasher.update([0]);
        hasher.update(export.local_name.as_bytes());
        hasher.update([0]);
        hasher.update([export.kind.tag()]);
        hasher.update([export.spaces.bits()]);
        hasher.update([export.form.tag()]);
        hasher.update(export.signature.as_deref().unwrap_or("").as_bytes());
        hasher.update([0]);
        hasher.update(export.declaration.path.display().to_string().as_bytes());
        hasher.update([0]);
        hasher.update(u32::from(export.declaration.name_range.start()).to_le_bytes());
        hasher.update(u32::from(export.declaration.name_range.end()).to_le_bytes());
        hasher.update([0xff]);
    }
    for star in &file.tree.stars {
        hasher.update(star.specifier.as_bytes());
        hasher.update([0]);
        hasher.update([u8::from(star.type_only)]);
        hasher.update([0xfe]);
    }
    // Members and heritage are part of the surface: an edit that adds, removes
    // or renames a member (or changes a base) must invalidate the file, or the
    // generation would keep answering a member list the live outline no longer
    // produces.
    let rows = own_members_and_heritage(snapshot, semantics, &file.path, &exports);
    let (members, heritage) = (rows.members, rows.heritage);
    for member in &members {
        hasher.update(member.name.as_bytes());
        hasher.update([0]);
        hasher.update([member.kind.tag()]);
        hasher.update(member.owner_start.to_le_bytes());
        hasher.update(member.owner_end.to_le_bytes());
        hasher.update([0xfd]);
    }
    for row in &heritage {
        hasher.update(row.name.as_bytes());
        hasher.update([0]);
        hasher.update(row.target.as_bytes());
        hasher.update([0]);
        hasher.update([row.relation.tag()]);
        hasher.update(row.owner_start.to_le_bytes());
        hasher.update(row.owner_end.to_le_bytes());
        hasher.update([0xfc]);
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// The two digests of one module's **published catalog surface**.
///
/// The live public-surface generation separates *semantic* identity from
/// *position* mapping. A module's catalog row carries both, but only the
/// semantic half decides whether an edit invalidates anything downstream:
///
/// * [`semantic`](Self::semantic) hashes every fact a candidate reads — the
///   published names, their local names, kinds, symbol spaces, clause forms,
///   signatures and the declaration **file** each name resolves to, plus the
///   `export *` edges and every import binding's specifier and resolved target.
///   It deliberately excludes declaration ranges, so inserting a comment above
///   a file shifts what a navigation answer points at without changing what
///   any name means. Rows that copy the declaration site (a re-exported row
///   carries the origin's ranges) are still reassembled to refresh those
///   copies: a stale range would make the same declaration look like two
///   candidates, because the dedup key includes the declaration site. What a
///   position-only move never does is claim the *semantics* moved.
/// * [`positions`](Self::positions) hashes only those ranges. The live
///   generation classifies a moved file with it and counts a module whose own
///   move was position-only apart from a semantic rebuild.
///
/// Both digests come from the **same** `collect_exports` call the assembly uses
/// (never a second traversal of the export table), so "semantic digest
/// unchanged" means exactly "the row `assemble_surface` would build differs at
/// most in ranges".
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SurfaceDigests {
    pub semantic: String,
    pub positions: String,
}

/// [`SurfaceDigests`] of `file`'s own catalog surface, derived from a fresh
/// publication traversal (the edit-classification entry point).
pub(crate) fn own_catalog_digests(
    graph: &ModuleGraph<'_>,
    file: &Arc<LoadedModule>,
) -> SurfaceDigests {
    let mut visited = HashSet::new();
    let mut cycles = 0usize;
    // A traversal hole is part of the published surface: a module that cannot
    // resolve one re-export publishes exactly the same *rows* as one that never
    // spelled the clause, so the hole must be in the digest or adding it would
    // be invisible to the live generation (and the coverage row would keep
    // claiming completeness).
    let mut gaps = Vec::new();
    let (exports, complete) =
        collect_exports(graph, file, 0, &mut visited, &mut cycles, &mut gaps, None);
    surface_digests(graph, file, &exports, complete, &gaps)
}

/// The digests of the surface `exports` (and `complete`) describe.
///
/// The assembly hands it the rows it just produced, so the digest is a function
/// of the row rather than a second reading of the export table.
fn surface_digests(
    graph: &ModuleGraph<'_>,
    file: &Arc<LoadedModule>,
    exports: &[CatalogExport],
    complete: bool,
    gaps: &[CoverageGap],
) -> SurfaceDigests {
    use sha2::{Digest, Sha256};

    let mut semantic = Sha256::new();
    semantic.update([u8::from(complete)]);
    // The traversal holes are part of the meaning: a module that dropped an
    // `UnresolvedExport`/`ReExportDepth` hole publishes the same rows as one
    // that never had it, so without this the live generation would not notice
    // the change.
    for gap in gaps {
        semantic.update(format!("{gap:?}").as_bytes());
        semantic.update([0xfb]);
    }
    for export in exports {
        semantic.update(export.exported_name.as_bytes());
        semantic.update([0]);
        semantic.update(export.local_name.as_bytes());
        semantic.update([0]);
        semantic.update([export.kind.tag()]);
        semantic.update([export.spaces.bits()]);
        semantic.update([export.form.tag()]);
        semantic.update(export.signature.as_deref().unwrap_or("").as_bytes());
        semantic.update([0]);
        // The declaring **file** is identity; its ranges are position.
        semantic.update(export.declaration.path.display().to_string().as_bytes());
        semantic.update([0xff]);
    }
    for star in &file.tree.stars {
        semantic.update(star.specifier.as_bytes());
        semantic.update([0]);
        semantic.update([u8::from(star.type_only)]);
        semantic.update([0xfe]);
    }
    // Import bindings shape the member/heritage projection and are the edges a
    // targeted rebuild records as `consumed`. A clause edit that adds or
    // removes one can change what the module publishes (an inherited member, an
    // annotated value type), so it is semantic, not position.
    for binding in &file.tree.imports {
        semantic.update(binding.binding.as_bytes());
        semantic.update([0]);
        match &binding.imported {
            crate::analysis::item_tree::ImportedName::Default => semantic.update([1]),
            crate::analysis::item_tree::ImportedName::Named { name, .. } => {
                semantic.update([2]);
                semantic.update(name.as_bytes());
            }
            crate::analysis::item_tree::ImportedName::Namespace => semantic.update([3]),
        }
        semantic.update([0]);
        semantic.update(binding.specifier.as_bytes());
        semantic.update([0]);
        semantic.update([binding.space.bits()]);
        if let Some(target) =
            graph.resolve_specifier(file, &binding.specifier, binding.binding_range)
        {
            semantic.update(target.display().to_string().as_bytes());
        }
        semantic.update([0xfd]);
    }

    let mut positions = Sha256::new();
    for export in exports {
        positions.update(export.declaration.path.display().to_string().as_bytes());
        positions.update([0]);
        positions.update(u32::from(export.declaration.name_range.start()).to_le_bytes());
        positions.update(u32::from(export.declaration.name_range.end()).to_le_bytes());
        positions.update([0xff]);
    }

    SurfaceDigests {
        semantic: hex_digest(semantic.finalize()),
        positions: hex_digest(positions.finalize()),
    }
}

fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// A re-export narrowed by the `type` modifier of the clause that published it:
/// the one rule the whole type-only re-export rests on, applied to both a keyed
/// entry and a star-expanded name.
///
/// It is **idempotent**: a name the target already published as type-only stays
/// type-only, so a chain of `export type` hops (and an `export type *` over a
/// target that itself spells one) narrows exactly once. The catalog owns the
/// rule's *entry projection* rather than the projection layer because only here
/// is the target's declaration still in hand — a consumer downstream would have
/// to guess which names a `Class` may be imported as, and guessing is what this
/// layer exists to prevent. The bit arithmetic itself lives once, on the item
/// tree ([`crate::analysis::item_tree::published_spaces`]), so a reader that
/// only needs "did the row leave any meaning" shares this exact decision.
///
/// A declaration with no type meaning at all (a `const`) narrows to the empty
/// space set and answers `None`: the entry publishes nothing rather than a name
/// no clause could legally import.
fn narrow_re_export(mut export: CatalogExport, type_only: bool) -> Option<CatalogExport> {
    export.spaces = crate::analysis::item_tree::published_spaces(export.spaces, type_only);
    if !type_only {
        return Some(export);
    }
    if export.spaces.is_empty() {
        return None;
    }
    // The clause's own shape decides between a named and a default *type-only*
    // form; a name already published as type-only keeps the form it had.
    if !export.form.is_type_only() {
        export.form = if export.form.is_default() {
            ImportForm::TypeOnlyDefault
        } else {
            ImportForm::TypeOnlyNamed
        };
    }
    Some(export)
}

/// One export-table entry as a catalog export, following the entry to the
/// declaration it names.
///
/// A `type`-modified entry (`entry.type_only`) is narrowed to the declaration's
/// **type** meaning before it is published: a class loses its value half, a
/// `const` keeps nothing and contributes no export at all. That is what makes
/// `export type { C } from './leaf'` offer a legal `import type { C }` to an
/// importer of this module and no value clause at all.
///
/// A name whose declaration cannot be reached (an unpublished re-export target,
/// a declaration range no item owns) contributes no export and is recorded as a
/// [`CoverageGap::UnresolvedExport`]: dropping it silently would present a
/// short list as the whole surface.
fn catalog_export(
    graph: &ModuleGraph<'_>,
    file: &Arc<LoadedModule>,
    entry: &crate::analysis::item_tree::ExportEntry,
    gaps: &mut Vec<CoverageGap>,
) -> Option<CatalogExport> {
    let mut unresolved = || {
        gaps.push(CoverageGap::UnresolvedExport {
            module: file.path.clone(),
            name: entry.exported.clone(),
        });
    };
    let export = match &entry.source {
        // A declaration this file names, directly (`export const x`) or as the
        // default's reference (`export default x;`).
        ExportSource::Local(id) | ExportSource::DefaultReference(id) => {
            let item = file.tree.get(*id)?;
            let declared = item.name.as_deref()?;
            let default = entry.exported == "default";
            CatalogExport {
                exported_name: entry.exported.clone(),
                local_name: if default {
                    declared.to_string()
                } else {
                    entry.exported.clone()
                },
                kind: item.kind,
                spaces: item.spaces,
                form: if default {
                    ImportForm::Default
                } else {
                    ImportForm::Named
                },
                signature: signature_of(file, item),
                declaration: DeclarationSite {
                    path: file.path.clone(),
                    name_range: item.name_range,
                },
            }
        }
        // A named re-export or an import-forwarded export: the declaration the
        // entry resolves to, in whatever file declares it.
        ExportSource::ReExport { .. } | ExportSource::Import(_) => {
            let Some(declaration) = graph.forward_target(file, entry) else {
                unresolved();
                return None;
            };
            if declaration.module_target {
                unresolved();
                return None;
            }
            let item = declaration_item(&declaration)?;
            let declared = item.name.as_deref()?;
            let default = entry.exported == "default";
            CatalogExport {
                exported_name: entry.exported.clone(),
                local_name: if default {
                    declared.to_string()
                } else {
                    entry.exported.clone()
                },
                kind: item.kind,
                spaces: item.spaces,
                form: if default {
                    ImportForm::Default
                } else {
                    ImportForm::Named
                },
                signature: signature_of(&declaration.file, item),
                declaration: DeclarationSite {
                    path: declaration.path.clone(),
                    name_range: declaration.name_range,
                },
            }
        }
        // `export * as ns from '…'`: the whole target module under one name.
        ExportSource::Star { .. } => {
            // `export type * as ns from '…'` would need a type-only namespace
            // form, which no clause can spell (`import type * as ns` binds the
            // module object's *members*, not a name the module publishes). The
            // shape fails closed: the entry publishes nothing rather than a
            // namespace a consumer would treat as a value.
            if entry.type_only {
                return None;
            }
            CatalogExport {
                exported_name: entry.exported.clone(),
                local_name: entry.exported.clone(),
                kind: ItemKind::Namespace,
                spaces: SymbolSpaces::VALUE | SymbolSpaces::NAMESPACE,
                form: ImportForm::Named,
                signature: None,
                // The row's declaration site is its **alias token**: the alias
                // is what this file declares (the module object under that
                // name), and it is the only span that distinguishes two
                // `export * as ns from '…'` rows of one file from each other.
                // A shared synthetic range would make every alias one owner
                // identity, and the member rows published under it would be the
                // union of the forwarded modules' surfaces.
                declaration: DeclarationSite {
                    path: file.path.clone(),
                    name_range: entry.exported_range,
                },
            }
        }
    };
    narrow_re_export(export, entry.type_only)
}

/// The declaration's source signature: the text of its signature span with
/// whitespace runs collapsed, so a multi-line parameter list still renders on
/// one line and a body edit never reaches it. `None` when the span names no
/// text (recovery ranges) or carries none.
fn signature_of(file: &LoadedModule, item: &ItemEntry) -> Option<String> {
    let range = item.signature_range();
    let start = u32::from(range.start()) as usize;
    let end = u32::from(range.end()) as usize;
    let slice = file.document.text().get(start..end)?;
    let collapsed = slice.split_whitespace().collect::<Vec<_>>().join(" ");
    (!collapsed.is_empty()).then_some(collapsed)
}

/// The relative specifiers from `from` to `target`, best first: a directory
/// entry file (`index.ets`) is spelled by its directory first, then by its path
/// with the source extension stripped. Empty when the two paths share no prefix
/// or carry non-UTF-8 components.
///
/// This is the same ladder the automatic-import quickfix used before the
/// planner moved into this module; the caller verifies every candidate through
/// the shared resolver, so a wrong guess can never reach the user.
pub(crate) fn relative_specifiers(from: &Path, target: &Path) -> Vec<String> {
    let Some(base) = from.parent() else {
        return Vec::new();
    };
    let Some(base_parts) = path_parts(base) else {
        return Vec::new();
    };
    let Some(target_parts) = path_parts(target) else {
        return Vec::new();
    };
    let common = base_parts
        .iter()
        .zip(target_parts.iter())
        .take_while(|(base, target)| base == target)
        .count();
    if common == 0 {
        return Vec::new();
    }
    let ups = base_parts.len() - common;
    let downs = &target_parts[common..];
    let Some((file_name, dirs)) = downs.split_last() else {
        return Vec::new();
    };
    let mut specifiers = Vec::new();
    if is_index_name(file_name) && !dirs.is_empty() {
        specifiers.push(relative_specifier(ups, dirs));
    }
    specifiers.push(strip_source_suffix(&relative_specifier(ups, downs)));
    specifiers.dedup();
    specifiers
}

/// `./` or `../`-prefixed POSIX specifier for `segments`, `ups` directories
/// above the importing file's directory.
fn relative_specifier(ups: usize, segments: &[&str]) -> String {
    let mut out = String::new();
    for _ in 0..ups {
        out.push_str("../");
    }
    if ups == 0 {
        out.push_str("./");
    }
    out.push_str(&segments.join("/"));
    out
}

/// Whether a file name is a directory entry (`index.ets` &c.).
pub(crate) fn is_index_name(name: &str) -> bool {
    matches!(
        name,
        "index.ets" | "index.ts" | "index.d.ets" | "index.d.ts"
    )
}

/// The specifier with a resolvable source extension stripped from its last
/// segment (`./helpers.ets` spells `./helpers`; the resolver probes the
/// suffixes). Files with any other extension keep it.
pub(crate) fn strip_source_suffix(specifier: &str) -> String {
    for suffix in [".d.ets", ".d.ts", ".ets", ".ts"] {
        if let Some(stem) = specifier.strip_suffix(suffix) {
            return stem.to_string();
        }
    }
    specifier.to_string()
}

/// The UTF-8 components of a path; `None` when a component is not UTF-8, in
/// which case no specifier can be spelled.
fn path_parts(path: &Path) -> Option<Vec<&str>> {
    path.components()
        .map(|component| component.as_os_str().to_str())
        .collect()
}

/// Fixed bytes the retained-bytes estimate charges per module entry.
const MODULE_ENTRY_OVERHEAD: usize =
    std::mem::size_of::<CatalogModule>() + 4 * std::mem::size_of::<usize>();
/// Fixed bytes the estimate charges per export entry.
const EXPORT_ENTRY_OVERHEAD: usize =
    std::mem::size_of::<CatalogExport>() + 2 * std::mem::size_of::<usize>();

/// The retained-bytes estimate: every owned path, name and signature the
/// catalog can name, plus a fixed per-entry overhead. Deterministic for equal
/// content and independent of source bodies.
fn retained_bytes(modules: &[CatalogModule]) -> usize {
    modules.iter().map(row_retained_bytes).sum()
}

/// The retained-bytes estimate one row contributes.
///
/// A targeted publish updates the generation's total by subtracting the old
/// row's cost and adding the new one, so it must charge exactly what
/// [`retained_bytes`] charges.
pub(crate) fn row_retained_bytes(module: &CatalogModule) -> usize {
    let mut total = module.target.as_os_str().len() + MODULE_ENTRY_OVERHEAD;
    total += module.uri.len();
    if let ModuleIdentity::Sdk(name) | ModuleIdentity::Package(name) = &module.identity {
        total += name.len();
    }
    if let Some(entry) = &module.entry_specifier {
        total += entry.len();
    }
    for export in &module.exports {
        total += EXPORT_ENTRY_OVERHEAD
            + export.exported_name.len()
            + export.local_name.len()
            + export.signature.as_deref().map_or(0, str::len)
            + export.declaration.path.as_os_str().len();
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::host::AnalysisHost;
    use crate::analysis::module_graph::ModuleGraph;
    use crate::analysis::semantics::Semantics;
    use crate::analysis::snapshot::AnalysisSnapshot;
    use crate::project::SdkVersions;
    use crate::project::model::ProjectModel;
    use crate::resolution::sdk::SdkModel;
    use crate::syntax::ast::Item;
    use crate::syntax::{ParseConfig, parse_with_config};
    use crate::text::{Document, uri_to_path};
    use std::sync::Arc;

    const ALIAS_URI: &str = "file:///catalog-alias/entry/src/main/ets/pages/Index.ets";

    /// A hermetic in-memory snapshot for one open fixture document, built from
    /// this crate's own host so the unit test does not cross a second
    /// `arkts-lsp` crate copy (the shared harness is a dev-dependency against
    /// this crate, not part of its own types).
    fn alias_snapshot(source: &str) -> (AnalysisSnapshot, PathBuf) {
        let project = Arc::new(ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/catalog-alias"),
            workspace_uri: "file:///catalog-alias".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "import-catalog-alias".to_string(),
        });
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.open(Document::new(ALIAS_URI, 1, source));
        let path = uri_to_path(ALIAS_URI).expect("the fixture URI is a path");
        (host.snapshot(), path)
    }

    /// The published member rows and the own-surface digest of one open
    /// fixture file, read through the facade over one shared graph.
    fn fixture_surface(source: &str) -> (Vec<MemberRow>, String) {
        let (snapshot, path) = alias_snapshot(source);
        let graph = ModuleGraph::new(&snapshot);
        let module = graph.load(&path).expect("the fixture module loads");
        let semantics = Semantics::with_graph(&snapshot, &graph);
        let mut gaps = Vec::new();
        let exports: Vec<CatalogExport> =
            keyed_exports(semantics.graph(), &module, &mut gaps).collect();
        let rows = own_members_and_heritage(&snapshot, &semantics, &path, &exports).members;
        let digest = own_surface_digest(&snapshot, &semantics, &module);
        (rows, digest)
    }

    /// The namespace alias row carries the **target declaration's** kind (the
    /// alias fix), and that kind is part of the own-surface digest: two files
    /// that differ only in the aliased target's kind must hash differently,
    /// while a non-exported target's spelling (same kind) is not surface at all.
    #[test]
    fn a_namespace_alias_member_row_carries_the_target_kind_and_the_digest_sees_it() {
        let class_target = "class ClassTarget {\n  a: number;\n}\ninterface IfaceTarget {\n  b: number;\n}\nexport namespace N {\n  export { ClassTarget as Alias };\n}\n";
        let other_class_target = "class OtherTarget {\n  a: number;\n}\ninterface IfaceTarget {\n  b: number;\n}\nexport namespace N {\n  export { OtherTarget as Alias };\n}\n";
        let interface_target = "class ClassTarget {\n  a: number;\n}\ninterface IfaceTarget {\n  b: number;\n}\nexport namespace N {\n  export { IfaceTarget as Alias };\n}\n";

        let (class_rows, class_digest) = fixture_surface(class_target);
        let (interface_rows, interface_digest) = fixture_surface(interface_target);
        let class_alias = class_rows
            .iter()
            .find(|row| row.name == "Alias")
            .expect("the class alias is a published member row");
        let interface_alias = interface_rows
            .iter()
            .find(|row| row.name == "Alias")
            .expect("the interface alias is a published member row");
        assert_eq!(
            class_alias.kind,
            ItemKind::Class,
            "the alias carries the class kind"
        );
        assert_eq!(
            interface_alias.kind,
            ItemKind::Interface,
            "the alias carries the interface kind"
        );
        assert_eq!(
            (class_alias.owner_start, class_alias.owner_end),
            (interface_alias.owner_start, interface_alias.owner_end),
            "both rows belong to the same namespace declaration"
        );
        assert_eq!(
            class_digest,
            fixture_surface(other_class_target).1,
            "a non-exported target's spelling is not part of the surface"
        );
        assert_ne!(
            class_digest, interface_digest,
            "the alias member kind is part of the own-surface digest"
        );
    }

    #[test]
    fn relative_specifiers_prefer_a_directory_entry_then_strip_the_suffix() {
        assert_eq!(
            relative_specifiers(
                Path::new("/p/src/pages/main.ets"),
                Path::new("/p/src/utils.ets")
            ),
            vec!["../utils".to_string()]
        );
        assert_eq!(
            relative_specifiers(
                Path::new("/p/src/pages/main.ets"),
                Path::new("/p/src/model/index.ets")
            ),
            vec!["../model".to_string(), "../model/index".to_string()]
        );
        assert_eq!(
            relative_specifiers(Path::new("/p/src/main.ets"), Path::new("/p/src/card.d.ets")),
            vec!["./card".to_string()]
        );
        assert_eq!(
            relative_specifiers(Path::new("/p/src/main.ets"), Path::new("/other/x.ets")),
            vec!["../../other/x".to_string()],
            "the helper spells an escaping path; the resolver verification the caller runs \
             is what refuses it"
        );
    }

    #[test]
    fn import_forms_expose_their_clause_shape() {
        assert!(!ImportForm::Named.is_type_only());
        assert!(ImportForm::TypeOnlyNamed.is_type_only());
        assert!(ImportForm::Default.is_default());
        assert!(ImportForm::TypeOnlyDefault.is_default());
        assert!(ImportForm::TypeOnlyDefault.is_type_only());
        assert!(ImportForm::Namespace.is_namespace());
    }

    #[test]
    fn module_identities_display_a_stable_name() {
        assert_eq!(
            ModuleIdentity::Sdk("@kit.AbilityKit".to_string()).display(),
            "@kit.AbilityKit"
        );
        assert_eq!(
            ModuleIdentity::Package("simple".to_string()).display(),
            "simple"
        );
        assert_eq!(
            ModuleIdentity::File(PathBuf::from("/p/src/lib.ets")).display(),
            "lib.ets"
        );
        assert!(matches!(
            ModuleIdentity::Sdk("@ohos.hilog".to_string()),
            ModuleIdentity::Sdk(_)
        ));
        assert!(matches!(
            ModuleIdentity::File(PathBuf::from("/p/a.ets")),
            ModuleIdentity::File(_)
        ));
    }

    // ------------------------------------------------ heritage equivalence

    /// The project-surface heritage reader this slice replaced, frozen as the
    /// equivalence oracle: it is the text scan over the outline item that
    /// answered before the typed view, kept here so the published rows cannot
    /// silently move on a shape it already handled.
    mod frozen_main {
        use crate::syntax::ast::Item;

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Relation {
            Extends,
            Implements,
        }

        pub fn tag(relation: Relation) -> u8 {
            match relation {
                Relation::Extends => 1,
                Relation::Implements => 2,
            }
        }

        pub fn heritage_of(text: &str, item: &Item) -> Vec<(Relation, String, String)> {
            let Some(name_range) = item.name_range else {
                return Vec::new();
            };
            let end = item
                .body_range
                .map_or(item.range.end(), |body| body.start());
            let Some(head) =
                text.get(u32::from(name_range.end()) as usize..u32::from(end) as usize)
            else {
                return Vec::new();
            };
            let head = skip_type_parameters(head);
            let mut targets = Vec::new();
            let mut relation: Option<Relation> = None;
            let mut entry = String::new();
            let mut word = String::new();
            let mut depth = 0i32;
            for character in head.chars() {
                match character {
                    '{' | '}' | ';' => {
                        flush(&mut word, &mut entry, &mut relation, &mut targets, depth);
                        break;
                    }
                    ',' => {
                        flush(&mut word, &mut entry, &mut relation, &mut targets, depth);
                        if depth == 0 {
                            push(&mut targets, relation, &mut entry);
                        } else {
                            if !entry.is_empty() {
                                entry.push(' ');
                            }
                            entry.push(',');
                        }
                    }
                    character if character.is_whitespace() => {
                        flush(&mut word, &mut entry, &mut relation, &mut targets, depth);
                    }
                    '<' | '(' | '[' => {
                        depth += 1;
                        word.push(character);
                    }
                    '>' | ')' | ']' => {
                        depth -= 1;
                        word.push(character);
                    }
                    _ => word.push(character),
                }
            }
            flush(&mut word, &mut entry, &mut relation, &mut targets, depth);
            push(&mut targets, relation, &mut entry);
            targets
        }

        fn flush(
            word: &mut String,
            entry: &mut String,
            relation: &mut Option<Relation>,
            targets: &mut Vec<(Relation, String, String)>,
            depth: i32,
        ) {
            if word.is_empty() {
                return;
            }
            if depth == 0 && matches!(word.as_str(), "extends" | "implements") {
                push(targets, *relation, entry);
                *relation = Some(if word == "extends" {
                    Relation::Extends
                } else {
                    Relation::Implements
                });
                word.clear();
                return;
            }
            if !entry.is_empty() {
                entry.push(' ');
            }
            entry.push_str(word);
            word.clear();
        }

        fn skip_type_parameters(head: &str) -> &str {
            let trimmed = head.trim_start();
            if !trimmed.starts_with('<') {
                return trimmed;
            }
            let mut depth = 0i32;
            for (index, character) in trimmed.char_indices() {
                match character {
                    '<' => depth += 1,
                    '>' => {
                        depth -= 1;
                        if depth == 0 {
                            return &trimmed[index + character.len_utf8()..];
                        }
                    }
                    _ => {}
                }
            }
            trimmed
        }

        fn push(
            targets: &mut Vec<(Relation, String, String)>,
            relation: Option<Relation>,
            entry: &mut String,
        ) {
            let target = entry.trim().to_owned();
            entry.clear();
            let (Some(relation), false) = (relation, target.is_empty()) else {
                return;
            };
            let name = target
                .split(['<', '.'])
                .next()
                .unwrap_or(target.as_str())
                .trim()
                .to_owned();
            if !name.is_empty() {
                targets.push((relation, name, target));
            }
        }
    }

    /// Class/struct/interface heads the two readers must answer identically.
    ///
    /// The recovered shapes are the ones the old scan already read correctly:
    /// an empty clause, an empty `implements`, a comma-separated list, a
    /// parenthesised or mixin-shaped base, and a bodyless head.
    const HERITAGE_SHAPES: &[(&str, &str, ItemKind)] = &[
        ("class C extends Base {}", "C", ItemKind::Class),
        ("interface I extends Base {}", "I", ItemKind::Interface),
        ("struct S extends Base {}", "S", ItemKind::Struct),
        ("class C extends Base implements A {}", "C", ItemKind::Class),
        (
            "class C extends Base implements A, B<string> {}",
            "C",
            ItemKind::Class,
        ),
        ("interface I extends A, B {}", "I", ItemKind::Interface),
        ("struct S implements I, J {}", "S", ItemKind::Struct),
        ("class C<T> extends Base<T> {}", "C", ItemKind::Class),
        (
            "interface I<T> extends J<T>, K {}",
            "I",
            ItemKind::Interface,
        ),
        ("class C extends Base<string> {}", "C", ItemKind::Class),
        ("class C extends Base<A, B> {}", "C", ItemKind::Class),
        ("class C extends Base<A,B> {}", "C", ItemKind::Class),
        ("class C extends Base < A , B > {}", "C", ItemKind::Class),
        ("class C extends Base<A<B, C>, D> {}", "C", ItemKind::Class),
        ("class C extends ns.Base {}", "C", ItemKind::Class),
        ("class C extends ns.Base<T> {}", "C", ItemKind::Class),
        ("class C extends A.B.C {}", "C", ItemKind::Class),
        ("class C extends (Base) {}", "C", ItemKind::Class),
        ("class C extends mixin(Base) {}", "C", ItemKind::Class),
        ("class C extends {}", "C", ItemKind::Class),
        ("class C extends implements I {}", "C", ItemKind::Class),
        ("class C extends B, C {}", "C", ItemKind::Class),
        ("class C extends B, implements I {}", "C", ItemKind::Class),
        ("class C extends A implements {}", "C", ItemKind::Class),
        ("class C extends Base", "C", ItemKind::Class),
        ("class C extends Base implements I, J", "C", ItemKind::Class),
        ("@Component class C extends Base {}", "C", ItemKind::Class),
        (
            "@Component\r\nexport default class C<T> extends Base<T> implements I {}",
            "C",
            ItemKind::Class,
        ),
        ("class 页面 extends 基类 {}", "页面", ItemKind::Class),
        ("class C extends Base<A,\r\n B> {}", "C", ItemKind::Class),
        (
            "class C extends Base<参数> implements 接口 {}",
            "C",
            ItemKind::Class,
        ),
        (
            "class C<T extends Base> extends Base {}",
            "C",
            ItemKind::Class,
        ),
        (
            "class C<T, U> extends Base<U, T> implements I<T> {}",
            "C",
            ItemKind::Class,
        ),
        (
            "interface I extends Base<string>, Other {}",
            "I",
            ItemKind::Interface,
        ),
        (
            "class C extends Base<T> implements I<J, K> {}",
            "C",
            ItemKind::Class,
        ),
        (
            "class C extends A, B implements C, D {}",
            "C",
            ItemKind::Class,
        ),
        (
            "class C extends A<B> implements C<D, E>, F<G> {}",
            "C",
            ItemKind::Class,
        ),
        ("class C extends A<> {}", "C", ItemKind::Class),
        ("class C extends A<,> {}", "C", ItemKind::Class),
        ("class C extends A<B<C>> {}", "C", ItemKind::Class),
        ("class C extends A.B<C, D> {}", "C", ItemKind::Class),
        ("class C extends A.B.C<D> {}", "C", ItemKind::Class),
        ("class C extends A<B, C, D> {}", "C", ItemKind::Class),
        ("class C extends A< B , C > {}", "C", ItemKind::Class),
        ("class C extends A<B ,C> {}", "C", ItemKind::Class),
        ("class C extends A<B extends C, D> {}", "C", ItemKind::Class),
        ("class C extends A<B = C> {}", "C", ItemKind::Class),
    ];

    fn name_key(range: TextRange) -> (u32, u32) {
        (u32::from(range.start()), u32::from(range.end()))
    }

    fn collect_decls(root: &GreenNode, start: TextPosition, out: &mut Vec<ContainerDecl>) {
        if let Some(decl) = ContainerDecl::cast(NodeRef::new(root, start)) {
            out.push(decl);
        }
        let mut offset = start;
        for child in root.children() {
            let length = child.text_len();
            if let GreenElement::Node(node) = child {
                collect_decls(&node, offset, out);
            }
            offset += length;
        }
    }

    fn find_decl(root: &GreenNode, name: &str) -> Option<ContainerDecl> {
        let mut decls = Vec::new();
        collect_decls(root, TextPosition::new(0), &mut decls);
        decls
            .into_iter()
            .find(|decl| decl.name().is_some_and(|token| token.text() == name))
    }

    fn find_item<'a>(items: &'a [Item], name: &str, kind: ItemKind) -> Option<&'a Item> {
        for item in items {
            if item.kind == kind && item.name.as_deref() == Some(name) {
                return Some(item);
            }
            if let Some(found) = find_item(&item.members, name, kind) {
                return Some(found);
            }
        }
        None
    }

    fn index_items<'a>(items: &'a [Item], out: &mut BTreeMap<(u32, u32), &'a Item>) {
        for item in items {
            if let Some(range) = item.name_range {
                out.insert(name_key(range), item);
            }
            index_items(&item.members, out);
        }
    }

    fn view_rows(decl: &ContainerDecl) -> Vec<(u8, String, String)> {
        heritage_spelling(decl)
            .into_iter()
            .map(|(relation, name, target)| (relation.tag(), name, target))
            .collect()
    }

    fn main_rows(source: &str, item: &Item) -> Vec<(u8, String, String)> {
        frozen_main::heritage_of(source, item)
            .into_iter()
            .map(|(relation, name, target)| (frozen_main::tag(relation), name, target))
            .collect()
    }

    #[test]
    fn the_heritage_view_matches_frozen_main() {
        let mut rows = 0;
        for (source, name, kind) in HERITAGE_SHAPES {
            let parsed = parse_with_config(source, ParseConfig::arkts());
            let item = find_item(&parsed.module.items, name, *kind)
                .unwrap_or_else(|| panic!("{source:?} declares {name}"));
            let decl = find_decl(&parsed.green, name)
                .unwrap_or_else(|| panic!("{source:?} has a {kind:?} named {name}"));
            let main = main_rows(source, item);
            let view = view_rows(&decl);
            assert_eq!(view, main, "{source:?} heritage rows");
            rows += view.len();
        }
        assert_eq!(rows, 66, "measured heritage rows");
    }

    #[test]
    fn the_heritage_corpus_agrees_with_frozen_main() {
        let spec_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/reference/syntax");
        let mut sources = 0;
        let mut containers = 0;
        let mut rows = 0;
        for (manifest, label) in [
            (
                arkts_lsp_test_support::legacy_corpus::POSITIVE_MANIFEST,
                "positive",
            ),
            (
                arkts_lsp_test_support::legacy_corpus::RECOVERY_MANIFEST,
                "recovery",
            ),
        ] {
            let cases = arkts_lsp_test_support::legacy_corpus::load(&spec_root, manifest)
                .expect("migrated corpus");
            sources += cases.len();
            for case in &cases {
                let parsed = parse_with_config(&case.source, ParseConfig::arkts());
                let mut items = BTreeMap::new();
                index_items(&parsed.module.items, &mut items);
                let mut decls = Vec::new();
                collect_decls(&parsed.green, TextPosition::new(0), &mut decls);
                for decl in &decls {
                    let Some(name) = decl.name() else {
                        continue;
                    };
                    let Some(item) = items.get(&name_key(name.range())) else {
                        continue;
                    };
                    assert_eq!(
                        view_rows(decl),
                        main_rows(&case.source, item),
                        "{label} corpus, {:?}",
                        name.text()
                    );
                    containers += 1;
                    rows += decl.heritage().len();
                }
            }
        }
        assert_eq!(sources, 220, "measured corpus sources");
        assert_eq!(containers, 74, "measured corpus containers");
        assert_eq!(rows, 3, "measured corpus heritage entries");
    }

    /// The shapes where the text scan and the token view genuinely differ.
    ///
    /// A comment's text is not part of a clause entry, a `{`/`}`/`;` inside a
    /// type argument is part of the target rather than a body boundary, and an
    /// unmatched closing delimiter drives the old scan's `depth` negative, so
    /// it misreads the rest of the clause. The catalog now publishes the view's
    /// answer; this test pins both sides so the correction cannot be mistaken
    /// for a silent behaviour change.
    #[test]
    fn the_heritage_correction_shapes_are_the_documented_differences() {
        fn expected(rows: &[(u8, &str, &str)]) -> Vec<(u8, String, String)> {
            rows.iter()
                .map(|(tag, name, target)| (*tag, (*name).to_owned(), (*target).to_owned()))
                .collect()
        }

        fn assert_shape(source: &str, main: &[(u8, &str, &str)], view: &[(u8, &str, &str)]) {
            let parsed = parse_with_config(source, ParseConfig::arkts());
            let item = find_item(&parsed.module.items, "C", ItemKind::Class).expect("C");
            let decl = find_decl(&parsed.green, "C").expect("C");
            assert_eq!(
                main_rows(source, item),
                expected(main),
                "{source:?}: the old text scan"
            );
            assert_eq!(
                view_rows(&decl),
                expected(view),
                "{source:?}: the typed view"
            );
        }

        // A relation keyword spelled inside a comment becomes clause syntax for
        // the character scan; the view reads only the clause's tokens.
        assert_shape(
            "class C extends Base /* implements Ignores */ {}",
            &[(1, "Base /*", "Base /*"), (2, "Ignores */", "Ignores */")],
            &[(1, "Base", "Base")],
        );
        // A plain comment still changes the published target spelling.
        assert_shape(
            "class C extends A /* c */ implements B {}",
            &[(1, "A /* c */", "A /* c */"), (2, "B", "B")],
            &[(1, "A", "A"), (2, "B", "B")],
        );
        // `{` and `;` inside an argument list are not the declaration body.
        assert_shape(
            "class C extends Base<{ x: number }> {}",
            &[(1, "Base", "Base<")],
            &[(1, "Base", "Base<{ x: number }>")],
        );
        assert_shape(
            "class C extends A<{ a: number; b: string }> {}",
            &[(1, "A", "A<")],
            &[(1, "A", "A<{ a: number; b: string }>")],
        );
        // Unmatched closing delimiters leave the old scan at negative depth, so
        // it drops the following `implements` or folds the rest of the list into
        // one entry; the view counts at top level with `saturating_sub` and
        // splits by token.
        assert_shape(
            "class C extends A<B>> implements I {}",
            &[(1, "A", "A<B>> implements I")],
            &[(1, "A", "A<B>>"), (2, "I", "I")],
        );
        assert_shape(
            "class C extends A<B>>, D {}",
            &[(1, "A", "A<B>> , D")],
            &[(1, "A", "A<B>>"), (1, "D", "D")],
        );
        assert_shape(
            "class C extends A, B >, D {}",
            &[(1, "A", "A"), (1, "B > , D", "B > , D")],
            &[(1, "A", "A"), (1, "B >", "B >"), (1, "D", "D")],
        );
    }
}
