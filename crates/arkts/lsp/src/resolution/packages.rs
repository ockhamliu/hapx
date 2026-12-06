//! Package index over `oh_modules` roots.
//!
//! Building the index is a pure projection of directory listings: the caller
//! passes an [`InputView`] (the snapshot's frozen inputs, or a provider-backed
//! view at the loader boundary) and no filesystem call happens here.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use hapx_project::package::{
    DEFAULT_OH_MODULES_DIR, OH_MODULES_DIR, OhpmEntry, PackageEntityId, classify_entry,
    container_name, strip_version, version_in_path,
};

use crate::base_db::{DirAnswer, DirListing, FsLoaderIo, InputView, SeamView, path_key};
use crate::index::memory::DirCache;
use crate::project::model::ProjectModel;

use super::target::ModuleTarget;

/// Maps package names to their directories. Built deterministically (sorted),
/// filesystem order never affects the result.
///
/// Every value is a package **directory**: an installed package's entry still
/// has to be resolved through its manifest or index ladder.
/// [`target`](PackageIndex::target) states that as a
/// [`ModuleTarget::Directory`], so the resolver's outcome never carries a bare
/// path whose meaning a consumer has to guess
/// (`docs/arkts-lsp-design.md`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PackageIndex {
    pub roots: Vec<PathBuf>,
    entries: BTreeMap<String, PathBuf>,
}

impl PackageIndex {
    /// Scan `roots` (each an `oh_modules` dir) for packages, reading the
    /// filesystem through the production provider.
    ///
    /// This is the loader-boundary convenience: query code uses
    /// [`scan_from`](Self::scan_from) with the snapshot's inputs.
    pub fn scan(roots: &[PathBuf]) -> PackageIndex {
        PackageIndex::scan_from(&SeamView::new(&FsLoaderIo), roots)
    }

    /// [`scan`](Self::scan) through an explicit input view.
    ///
    /// Determinism: `roots` are scanned in the given order and every directory
    /// level is read sorted by name; the **first** definition of a name wins,
    /// so an earlier root shadows a later one and a later duplicate never
    /// replaces an earlier entry. Missing roots simply contribute nothing.
    pub fn scan_from(view: &dyn InputView, roots: &[PathBuf]) -> PackageIndex {
        let mut cache = DirCache::new();
        let mut entries = BTreeMap::new();
        for root in roots {
            scan_root(view, root, &mut cache, &mut entries);
        }
        PackageIndex {
            roots: roots.to_vec(),
            entries,
        }
    }

    /// Merge another single-root index into this one, keeping every name this
    /// index already resolves.
    ///
    /// This is the same first-wins rule [`scan_from`](Self::scan_from) applies
    /// while walking its roots, exposed as a value operation so a
    /// [`PackageSet`] can scan each physical root once and then compose the
    /// roots of one module in priority order. Identical scans produce identical
    /// results either way: an entry already present is never replaced.
    pub fn merge_first_wins(&mut self, other: PackageIndex) {
        for (name, dir) in other.entries {
            self.entries.entry(name).or_insert(dir);
        }
        for root in other.roots {
            if !self.roots.contains(&root) {
                self.roots.push(root);
            }
        }
    }

    /// The **directory** of an installed package, or `None` when no root
    /// declares it. The value is a package directory by construction
    /// ([`scan_root`] only inserts directories); [`target`](Self::target) is
    /// the typed spelling for resolution.
    pub fn resolve(&self, name: &str) -> Option<&PathBuf> {
        self.entries.get(name)
    }

    /// The typed target of an installed package
    /// ([`ModuleTarget::Directory`]), or `None` when no root declares it.
    pub fn target(&self, name: &str) -> Option<ModuleTarget> {
        self.entries
            .get(name)
            .map(|dir| ModuleTarget::Directory(dir.clone()))
    }

    /// The **directory** of the indexed package that lexically contains
    /// `file`, or `None` when no indexed package does.
    ///
    /// This is the file-to-package direction of the same index
    /// ([`resolve`](Self::resolve) is the name-to-package one). It is purely
    /// lexical: `file` is matched against the package directories by path
    /// components, with no filesystem read and no symlink resolution, so a
    /// file a resolver reached through an `oh_modules` link keeps the lexical
    /// path it was resolved with and still counts as inside its package.
    ///
    /// The **deepest** containing package wins (an ohpm layout nests a package
    /// inside a `+<version>` container, and a caller asking about a file deep
    /// below a package must not get the outer container), ties broken by path.
    /// The answer is therefore always the same package for the same file.
    pub fn package_for_file(&self, file: &Path) -> Option<&Path> {
        let mut candidates: Vec<&PathBuf> = self
            .entries
            .values()
            .filter(|dir| file.starts_with(dir))
            .collect();
        candidates.sort_by(|a, b| {
            depth(b)
                .cmp(&depth(a))
                .then_with(|| a.as_path().cmp(b.as_path()))
        });
        candidates.first().map(|dir| dir.as_path())
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// All packages sorted by name.
    pub fn names(&self) -> Vec<&str> {
        self.entries.keys().map(String::as_str).collect()
    }
}

/// True for `@scope/name`-style package names.
pub fn is_scoped_package(name: &str) -> bool {
    name.starts_with('@') && name.contains('/')
}

/// The unscoped part of a package name (`@a/b` -> `b`).
pub fn unscoped(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

/// The package **name** and in-package **sub-path** of a bare specifier that
/// names a path below a package.
///
/// A scoped name owns its first two segments and an unscoped name its first —
/// the same shapes npm/ohpm use: `@scope/pkg/sub/file` splits into
/// `("@scope/pkg", "sub/file")` and `pkg/sub` into `("pkg", "sub")`. The name
/// half answers [`resolve`](PackageIndex::resolve) on the shared index; the
/// sub-path is what the resolver then walks **inside** the package directory.
///
/// A specifier without a sub-path (`pkg`, `@scope/pkg`) answers `None`: the
/// exact-name index lookup already covers it, and this split exists only to
/// separate the two halves of a specifier that names more than a package.
/// Degenerate spellings answer `None` too (empty scope, empty name segment,
/// empty or slash-prefixed sub-path): there is no package *name* to look up,
/// so the caller's ladder simply does not find one and the specifier keeps
/// reporting the real miss.
///
/// The sub-path is returned verbatim: whether it may contain `..` is the
/// resolver's containment decision, not this splitter's.
pub fn split_package_subpath(specifier: &str) -> Option<(&str, &str)> {
    let (name, sub) = match specifier.strip_prefix('@') {
        Some(rest) => {
            let (scope, rest) = rest.split_once('/')?;
            if scope.is_empty() {
                return None;
            }
            // The scoped name is a contiguous prefix of the specifier:
            // `@` + scope + `/` + name-segment.
            let slash = rest.find('/')?;
            if slash == 0 {
                return None;
            }
            (
                &specifier[..1 + scope.len() + 1 + slash],
                &rest[slash + 1..],
            )
        }
        None => {
            let (name, sub) = specifier.split_once('/')?;
            if name.is_empty() {
                return None;
            }
            (name, sub)
        }
    };
    if sub.is_empty() || sub.starts_with('/') {
        return None;
    }
    Some((name, sub))
}

/// Package names directly under one `oh_modules` root, first definition wins.
///
/// The classification is the **shared** ohpm grammar
/// ([`hapx_project::package::classify_entry`]): a plain package, a scope
/// container, or a versioned container spelled with either `+` or `@`. Keeping
/// one implementation is what makes a real install (`dayjs@1.11.13`,
/// `@ohos+hypium@1.0.25`) resolve to the same name a hand-made `+` tree does
fn scan_root(
    view: &dyn InputView,
    root: &Path,
    cache: &mut DirCache,
    out: &mut BTreeMap<String, PathBuf>,
) {
    let Some(listing) = list(view, root, cache) else {
        return;
    };
    for dir in &listing.dirs {
        let Some(name) = dir_name(dir) else {
            continue;
        };
        if name == DEFAULT_OH_MODULES_DIR {
            // The variant root is not a package, even though its name looks
            // like one: the fixed-toolchain probes never resolve it.
            continue;
        }
        let Some(entry) = classify_entry(name) else {
            // `.ohpm` is the ohpm store, not a package container; the packages
            // it holds are linked next to it.
            continue;
        };
        match entry {
            OhpmEntry::Plain(package) => {
                out.entry(package.to_string())
                    .or_insert_with(|| dir.clone());
            }
            OhpmEntry::Scope(scope) => scan_scope(view, dir, scope, cache, out),
            OhpmEntry::Container { base, .. } => {
                scan_container(view, dir, base, name, cache, out);
            }
        }
    }
}

/// `@scope` container: each child directory is the package `@scope/<child>`.
///
/// A child may itself spell a version (`name@1.0.0`, the scoped container's
/// inner container); the shared [`strip_version`] gives the package name, and a
/// child container is descended so the directory handed out is the package, not
/// its version container.
fn scan_scope(
    view: &dyn InputView,
    scope_dir: &Path,
    scope: &str,
    cache: &mut DirCache,
    out: &mut BTreeMap<String, PathBuf>,
) {
    let Some(listing) = list(view, scope_dir, cache) else {
        return;
    };
    for child in &listing.dirs {
        let Some(child_name) = dir_name(child) else {
            continue;
        };
        if child_name.starts_with('.') {
            continue;
        }
        match classify_entry(child_name) {
            Some(OhpmEntry::Container { base, .. }) if base.starts_with('@') => {
                scan_scope(view, child, base, cache, out);
            }
            Some(OhpmEntry::Container { .. }) => {
                scan_scoped_container(view, child, child_name, scope, cache, out);
            }
            _ => {
                let package = strip_version(child_name);
                if package.is_empty() {
                    continue;
                }
                out.entry(format!("{scope}/{package}"))
                    .or_insert_with(|| child.clone());
            }
        }
    }
}

/// A versioned container **inside** a scope (`@scope/name@1.0.0`): the package
/// keeps its scope prefix and the container's leaf directory is the package.
fn scan_scoped_container(
    view: &dyn InputView,
    container: &Path,
    entry_name: &str,
    scope: &str,
    cache: &mut DirCache,
    out: &mut BTreeMap<String, PathBuf>,
) {
    let package = strip_version(entry_name);
    if package.is_empty() {
        return;
    }
    let name = format!("{scope}/{package}");
    let children = container_children(view, container, cache);
    let package_dir = children
        .iter()
        .find(|child| dir_name(child) == Some(package))
        .cloned()
        .unwrap_or_else(|| container.to_path_buf());
    out.entry(name).or_insert(package_dir);
}

/// An ohpm versioned container at a module or project root
/// (`<name>+<version>`, `<name>@<version>`, `@scope+<name>@<version>`).
///
/// * plain: the container is the package directory when it holds the
///   declarations itself, otherwise its `<name>` child is (ohpm nests
///   `<pkg>+<version>/oh_modules/<pkg>`);
/// * scoped: children are packaged as `@scope/<child>`, descending the extra
///   `oh_modules` level when present.
fn scan_container(
    view: &dyn InputView,
    container: &Path,
    base: &str,
    entry_name: &str,
    cache: &mut DirCache,
    out: &mut BTreeMap<String, PathBuf>,
) {
    let children = container_children(view, container, cache);
    if base.starts_with('@') {
        for child in &children {
            let Some(name) = dir_name(child) else {
                continue;
            };
            if name.starts_with('@') {
                scan_scope(view, child, name, cache, out);
            } else {
                let package = strip_version(name);
                if package.is_empty() {
                    continue;
                }
                out.entry(format!("{base}/{package}"))
                    .or_insert_with(|| child.clone());
            }
        }
        return;
    }
    // The container names the package (`dayjs@1.11.13` -> `dayjs`).
    let name = container_name(entry_name).unwrap_or_else(|| base.to_string());
    match children.iter().find(|child| dir_name(child) == Some(base)) {
        Some(package) => {
            out.entry(name).or_insert_with(|| package.clone());
        }
        None => {
            out.entry(name).or_insert_with(|| container.to_path_buf());
        }
    }
}

/// Directories inside a versioned container, with one `oh_modules` level
/// flattened.
fn container_children(
    view: &dyn InputView,
    container: &Path,
    cache: &mut DirCache,
) -> Vec<PathBuf> {
    let Some(listing) = list(view, container, cache) else {
        return Vec::new();
    };
    let mut children = Vec::new();
    for child in &listing.dirs {
        if dir_name(child) == Some("oh_modules") {
            if let Some(nested) = list(view, child, cache) {
                children.extend(nested.dirs);
            }
        } else {
            children.push(child.clone());
        }
    }
    children
}

/// Read one directory through the view and the cache, cloned so the caller can
/// keep traversing. A directory the view does not know yields `None`.
fn list(view: &dyn InputView, dir: &Path, cache: &mut DirCache) -> Option<DirListing> {
    cache.read_from(view, dir).cloned()
}

fn dir_name(dir: &Path) -> Option<&str> {
    dir.file_name()?.to_str()
}

/// Number of path components, the tie-breaker that makes the deepest package
/// root win.
fn depth(path: &Path) -> usize {
    path.components().count()
}

/// Every installed package of one project, keyed **twice**.
///
/// # Why two keys
///
/// The pre- code built one `PackageIndex` over the union of *every*
/// module's `oh_modules` roots and keyed it by name alone, so a name installed
/// at two versions resolved to whichever module's copy happened to sort first.
/// That is the defect fixes, and it is a key error rather than a
/// selection error: the same name denotes two different installed copies.
///
/// [`PackageSet`] keeps both directions:
///
/// * [`by_module`](Self::for_module) — one module's own **single-root
///   first-wins** index, in priority order `oh_modules` -> `oh_modules/default`
///   -> the project's `oh_modules`. This is what an import *from that module*
///   resolves through, so a cross-module copy can never answer it.
/// * [`by_package`](Self::context_index) — one installed package's own nested
///   `oh_modules`, which is the context a **package-internal** import resolves
///   through (its transitive dependencies).
///
/// Both maps are built once per load from the published listings and frozen in
/// the snapshot; nothing here reads a file or a provider. The scan is a pure
/// function of the view exactly like [`PackageIndex::scan_from`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PackageSet {
    project_root: PathBuf,
    /// The project-root `oh_modules` index: the **global** namespace an
    /// ohpm-hoisted install lives in (a package's own dependency may be hoisted
    /// here). It is never merged into a module's index.
    project_index: PackageIndex,
    by_module: BTreeMap<String, ModulePackages>,
    by_package: BTreeMap<PackageEntityId, PackageIndex>,
    /// Entities the plan observed only through a package's own context (a
    /// nested dependency with no nested roots of its own). They are not a
    /// module-level install, so they live in no module index; this set is what
    /// makes the file-to-package direction answer for their files (
    /// C2) without pretending they are import candidates.
    context_entities: BTreeSet<PackageEntityId>,
    /// Source roots proven disjoint from every installation in this frozen
    /// set. The hot workspace-file lookup can return without scanning entities.
    unowned_source_roots: Vec<PathBuf>,
}

/// The package indexes one file resolves a bare specifier through.
///
/// A file **inside a module's source tree** resolves through that module's own
/// index only: the index already states the `<module>/oh_modules` ->
/// `<project>/oh_modules` priority, so a second root would be a second rule.
///
/// A file **inside an installed package** resolves through the package's own
/// nested index first and the project-root index second (ohpm hoisting) — the
/// two namespaces that package's own manifest can name. It
/// never borrows the installing module's index: a package's transitive
/// dependency is not a module-level install.
#[derive(Debug, Clone, Copy)]
pub struct ResolutionIndex<'a> {
    /// The index consulted first.
    pub primary: &'a PackageIndex,
    /// The ohpm-hoisting fallback consulted second, when there is one.
    pub hoisted: Option<&'a PackageIndex>,
    /// The installed package whose directory contains the importing file, when
    /// it is inside one. A relative specifier from such a file is bounded by
    /// this directory.
    pub owner: Option<&'a PathBuf>,
}

impl<'a> ResolutionIndex<'a> {
    /// One index, no fallback.
    pub fn single(index: &'a PackageIndex) -> ResolutionIndex<'a> {
        ResolutionIndex {
            primary: index,
            hoisted: None,
            owner: None,
        }
    }

    /// The directory `name` resolves to, primary first, then the hoisted
    /// namespace. Purely lexical.
    pub fn resolve(&self, name: &str) -> Option<&'a PathBuf> {
        self.primary
            .resolve(name)
            .or_else(|| self.hoisted.and_then(|hoisted| hoisted.resolve(name)))
    }
}

/// One module's installed packages: its priority-ordered index plus the entity
/// (name + version + directory) each name resolved to.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModulePackages {
    index: PackageIndex,
    entities: BTreeMap<String, PackageEntityId>,
    roots: Vec<PathBuf>,
}

impl ModulePackages {
    /// The module's name -> directory index (first-wins across its roots).
    pub fn index(&self) -> &PackageIndex {
        &self.index
    }

    /// The installed entity `name` resolves to, when the module has it.
    pub fn entity(&self, name: &str) -> Option<&PackageEntityId> {
        self.entities.get(name)
    }

    /// Every installed entity of this module, in name order.
    pub fn entities(&self) -> impl Iterator<Item = &PackageEntityId> {
        self.entities.values()
    }

    /// The roots the index was built from, in priority order.
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }
}

impl PackageSet {
    /// Build the set from `project` through `view`.
    ///
    /// The roots are **derived here, per load**, not read from the discovered
    /// model: an `oh_modules` directory that appeared (or vanished) after
    /// discovery is observed the next time a load publishes its parent listing.
    /// That is -G's chosen mechanism — re-derive at the load boundary
    /// instead of teaching the watcher about a second trigger family.
    ///
    /// An unobservable root (a budget stop, a denied directory) still counts as
    /// a root: its packages are *unknown*, not absent, which is why
    /// [`PackageIndex::scan_from`] contributes nothing for it while the root
    /// stays listed in [`ModulePackages::roots`].
    pub fn of(project: &ProjectModel, view: &dyn InputView) -> PackageSet {
        PackageSet::build(project, view, true)
    }

    /// The same set **without** the per-package contexts.
    ///
    /// A resolver needs name -> directory; only the dependency plan needs each
    /// package's own nested roots. Building contexts costs one root probe per
    /// installed package, and a query stage that only resolves specifiers must
    /// not pay it (nor read a nested root the load never published): the
    /// contexts are a load fact the plan freezes.
    pub fn for_resolution(project: &ProjectModel, view: &dyn InputView) -> PackageSet {
        PackageSet::build(project, view, false)
    }

    fn build(project: &ProjectModel, view: &dyn InputView, with_contexts: bool) -> PackageSet {
        let project_root = path_key(&project.root);
        let project_oh_modules = project_root.join(OH_MODULES_DIR);
        // Scan each physical root once. Modules typically share the project
        // root, so this keeps the per-load scan proportional to the roots, not
        // to modules x roots.
        let mut scanned: BTreeMap<PathBuf, PackageIndex> = BTreeMap::new();
        let mut scan = |root: &Path| -> Option<PackageIndex> {
            if view.answer_dir(root) == DirAnswer::Missing {
                return None;
            }
            Some(
                scanned
                    .entry(root.to_path_buf())
                    .or_insert_with(|| PackageIndex::scan_from(view, &[root.to_path_buf()]))
                    .clone(),
            )
        };

        let mut by_module: BTreeMap<String, ModulePackages> = BTreeMap::new();
        for module in &project.modules {
            let mut roots: Vec<PathBuf> = Vec::new();
            let mut index = PackageIndex::default();
            // Evidence (DevEco 26.0.0.851 probes): a module's own `oh_modules`
            // wins over the project's, and `oh_modules/default` is **never**
            // consulted — it is not a root here. The discovered model may still
            // list it (its own historical probe); the dependency facts do not.
            let candidates: [PathBuf; 2] =
                [module.root.join(OH_MODULES_DIR), project_oh_modules.clone()];
            for root in candidates {
                // The project root is shared; a module root is its own. Both are
                // deduplicated by the scan cache, and priority is the loop
                // order: the module's own roots shadow the project's.
                let Some(scanned_root) = scan(&root) else {
                    continue;
                };
                roots.push(root);
                index.merge_first_wins(scanned_root);
            }
            index.roots = roots.clone();
            let mut entities = BTreeMap::new();
            for name in index.names() {
                let Some(dir) = index.resolve(name) else {
                    continue;
                };
                entities.insert(name.to_string(), package_entity(name, dir, view));
            }
            by_module.insert(
                module.name.clone(),
                ModulePackages {
                    index,
                    entities,
                    roots,
                },
            );
        }

        // Package contexts: each installed package's own nested roots. This is
        // where a package's *own* dependencies live when ohpm did not hoist
        // them, and it is deliberately not merged into any module's index — a
        // transitive package must not become a module-level import candidate.
        let mut by_package: BTreeMap<PackageEntityId, PackageIndex> = BTreeMap::new();
        let mut context_entities: BTreeSet<PackageEntityId> = BTreeSet::new();
        for module in by_module.values().filter(|_| with_contexts) {
            for entity in module.entities.values() {
                let mut index = PackageIndex::default();
                // A package's own roots are probed, not scanned when absent: a
                // package with no nested `oh_modules` is the common case, and a
                // query must not read a root it can prove missing.
                for root in [entity.install_dir.join(OH_MODULES_DIR)] {
                    if view.answer_dir(&root) == DirAnswer::Missing {
                        continue;
                    }
                    index.merge_first_wins(
                        scanned
                            .entry(root.clone())
                            .or_insert_with(|| {
                                PackageIndex::scan_from(view, std::slice::from_ref(&root))
                            })
                            .clone(),
                    );
                }
                if !index.is_empty() {
                    // A nested package is a file-ownership fact even when it
                    // has no nested roots of its own.
                    for name in index.names() {
                        if let Some(dir) = index.resolve(name) {
                            context_entities.insert(package_entity(name, dir, view));
                        }
                    }
                    by_package.insert(entity.clone(), index);
                }
            }
        }

        let project_index = scanned
            .entry(project_oh_modules.clone())
            .or_insert_with(|| {
                PackageIndex::scan_from(view, std::slice::from_ref(&project_oh_modules))
            })
            .clone();

        let unowned_source_roots = {
            // Modules often share hoisted installs. Deduplicate paths once
            // before proving each source root, not once per query or export.
            let installs: BTreeSet<&Path> = by_module
                .values()
                .flat_map(|module| module.entities.values())
                .chain(by_package.keys())
                .chain(context_entities.iter())
                .map(|entity| entity.install_dir.as_path())
                .collect();
            project
                .modules
                .iter()
                .map(|module| path_key(&module.source_root))
                .filter(|root| {
                    installs.iter().all(|installed| {
                        !root.starts_with(installed) && !installed.starts_with(root)
                    })
                })
                .collect()
        };
        PackageSet {
            project_root,
            project_index,
            by_module,
            by_package,
            context_entities,
            unowned_source_roots,
        }
    }

    /// Record an entity the plan resolved through a package's own context.
    pub fn register_context_entity(&mut self, entity: &PackageEntityId) {
        self.unowned_source_roots.retain(|root| {
            !root.starts_with(&entity.install_dir) && !entity.install_dir.starts_with(root)
        });
        self.context_entities.insert(entity.clone());
    }

    /// The project root the set was built for.
    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    /// The project-root install index (the global hoisting namespace).
    pub fn project_index(&self) -> &PackageIndex {
        &self.project_index
    }

    /// One module's installed packages.
    pub fn for_module(&self, module: &str) -> Option<&ModulePackages> {
        self.by_module.get(module)
    }

    /// The module's index, or an empty one for an unknown module: a graph
    /// cannot invent packages for a module it was not given.
    pub fn index_of(&self, module: &str) -> &PackageIndex {
        static EMPTY: std::sync::OnceLock<PackageIndex> = std::sync::OnceLock::new();
        self.by_module
            .get(module)
            .map(ModulePackages::index)
            .unwrap_or_else(|| EMPTY.get_or_init(PackageIndex::default))
    }

    /// The entity `name` resolves to **for `module`**, never another module's
    /// copy.
    pub fn resolve(&self, module: &str, name: &str) -> Option<&PackageEntityId> {
        self.by_module.get(module)?.entity(name)
    }

    /// Record a version for one installed entity when the scan could not state
    /// one (a plain directory whose manifest no load had published).
    ///
    /// The dependency plan owns this: it reads the lock and the installed
    /// manifests itself, so the scan stays a listing-only pass and an entity's
    /// version is filled from the facts the plan actually holds.
    pub fn apply_version(&mut self, module: &str, name: &str, version: String) {
        let Some(module_packages) = self.by_module.get_mut(module) else {
            return;
        };
        let Some(entity) = module_packages.entities.get_mut(name) else {
            return;
        };
        if entity.version.is_some() {
            return;
        }
        // The entity is a map key in `by_package` (its own nested context), so
        // a version filled in later must move the key with it; otherwise the
        // context stays attached to an entity value nothing can name.
        let previous = entity.clone();
        entity.version = Some(version);
        let updated = entity.clone();
        if let Some(context) = self.by_package.remove(&previous) {
            self.by_package.insert(updated, context);
        }
    }

    /// The module index that owns the package containing `file`, when `file`
    /// is inside an installed package.
    ///
    /// A file under `oh_modules` is below no module's source root, so a
    /// relative import from it has no module context; resolution still needs
    /// the package index that contains it (a package-relative target may leave
    /// the package's entry directory but not the package). The first module (in
    /// name order) whose index owns the file answers, so one file has one
    /// answer.
    pub fn index_for_file(&self, file: &Path) -> Option<&PackageIndex> {
        self.by_module
            .values()
            .map(ModulePackages::index)
            .find(|index| index.package_for_file(file).is_some())
    }

    /// A package's own nested roots, when it has any.
    pub fn context_index(&self, entity: &PackageEntityId) -> Option<&PackageIndex> {
        self.by_package.get(entity)
    }

    /// The module that installs `entity` (the entity -> module direction the
    /// pre- set was missing).
    ///
    /// A project-root entity is installed for every module; the first module in
    /// name order answers, which is deterministic and only used for ownership
    /// questions the module's own index already disambiguates.
    pub fn module_of_entity(&self, entity: &PackageEntityId) -> Option<&str> {
        self.by_module
            .iter()
            .find(|(_, module)| {
                module
                    .entities
                    .values()
                    .any(|candidate| candidate == entity)
            })
            .map(|(name, _)| name.as_str())
    }

    /// The indexes a specifier written in `file` resolves through (
    /// C2). Purely lexical: no listing and no file is read.
    pub fn resolution_index_for(&self, project: &ProjectModel, file: &Path) -> ResolutionIndex<'_> {
        if let Some(module) = project.module_for_file(file) {
            return ResolutionIndex::single(self.index_of(&module.name));
        }
        if let Some(entity) = self.package_for_file(file) {
            return ResolutionIndex {
                primary: self
                    .context_index(entity)
                    .unwrap_or_else(|| self.index_of("")),
                hoisted: Some(self.project_index()),
                owner: Some(&entity.install_dir),
            };
        }
        // Project-level sources (including src/test) can use the project's
        // installation namespace without borrowing any module-private copy.
        // A detached file outside the workspace still has no package context.
        if file.starts_with(&project.root) {
            return ResolutionIndex::single(self.project_index());
        }
        ResolutionIndex::single(self.index_of(""))
    }

    /// The entity whose install directory lexically contains `file`, from any
    /// module or package context — the file-to-package direction.
    ///
    /// The **deepest** directory wins (a nested package shadows its host), ties
    /// broken by path, so one file has one owner. Lexical only: a package
    /// reached through an `oh_modules` link keeps the spelling it was resolved
    /// with.
    pub fn package_for_file(&self, file: &Path) -> Option<&PackageEntityId> {
        if self
            .unowned_source_roots
            .iter()
            .any(|root| file.starts_with(root))
        {
            return None;
        }
        // Only the best containing entity is needed. Repeated references to
        // the same entity cannot change it, so avoid allocating, deduplicating
        // and sorting the entire candidate list on each ownership query.
        self.by_module
            .values()
            .flat_map(|module| module.entities.values())
            .chain(self.by_package.keys())
            .chain(self.context_entities.iter())
            .filter(|entity| file.starts_with(&entity.install_dir))
            .min_by(|left, right| {
                depth(&right.install_dir)
                    .cmp(&depth(&left.install_dir))
                    .then_with(|| left.install_dir.cmp(&right.install_dir))
            })
    }

    /// Every installed entity in the project, deduplicated by entity, in
    /// (module, name) order.
    pub fn entities(&self) -> Vec<&PackageEntityId> {
        let mut seen: std::collections::BTreeSet<&PackageEntityId> =
            std::collections::BTreeSet::new();
        for module in self.by_module.values() {
            seen.extend(module.entities.values());
        }
        seen.into_iter().collect()
    }

    /// Whether no module has an installed package.
    pub fn is_empty(&self) -> bool {
        self.by_module
            .values()
            .all(|module| module.entities.is_empty())
    }

    /// The module a file belongs to, by the project's source roots.
    pub fn module_of<'a>(&'a self, project: &'a ProjectModel, file: &Path) -> Option<&'a str> {
        project
            .module_for_file(file)
            .map(|module| module.name.as_str())
    }
}

/// The entity of one installed directory from what the **scan** observed: the
/// version a `+`/`@` container spells, else the version the package's own
/// manifest states *when a load already published it*.
///
/// The lock is deliberately not read here: the scan runs at the loader
/// boundary for every module and must not add a read per module for a fact
/// only the dependency plan needs. [`PackageSet::apply_version`] lets the plan
/// fill a missing version from the lock (or from a manifest the plan itself
/// reads) after the scan.
fn package_entity(name: &str, dir: &Path, view: &dyn InputView) -> PackageEntityId {
    if let Some(version) = version_in_path(dir, name) {
        return PackageEntityId::new(name, Some(version), dir.to_path_buf());
    }
    let manifest_version = view
        .held_text(&dir.join("oh-package.json5"))
        .and_then(|text| {
            crate::project::manifest::parse_oh_package(&text, &dir.join("oh-package.json5")).ok()
        })
        .map(|package| package.version)
        .filter(|version| !version.trim().is_empty());
    PackageEntityId::new(name, manifest_version, dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_db::MemLoaderIo;

    #[test]
    fn scanning_a_view_finds_scoped_direct_and_ohpm_layouts() {
        let io = MemLoaderIo::new();
        io.add_file("/p/oh_modules/plain+1.0.0/index.ets", "")
            .add_file("/p/oh_modules/plain+1.0.0/plain/lib.ets", "")
            .add_file("/p/oh_modules/@scope/pkg/index.ets", "")
            .add_file("/p/oh_modules/direct/index.ets", "");
        let view = crate::base_db::SeamView::new(&io);
        let index = PackageIndex::scan_from(&view, &[PathBuf::from("/p/oh_modules")]);
        assert_eq!(index.names(), vec!["@scope/pkg", "direct", "plain"]);
        assert_eq!(
            index.resolve("plain"),
            Some(&PathBuf::from("/p/oh_modules/plain+1.0.0/plain"))
        );
        assert_eq!(
            index.resolve("direct"),
            Some(&PathBuf::from("/p/oh_modules/direct"))
        );
    }

    #[test]
    fn a_view_without_listings_yields_an_empty_index() {
        let inputs = crate::base_db::Inputs::new();
        let index = PackageIndex::scan_from(&inputs, &[PathBuf::from("/p/oh_modules")]);
        assert!(index.is_empty());
        assert_eq!(index.roots, vec![PathBuf::from("/p/oh_modules")]);
    }

    /// The splitter's table: exactly the shapes an installed-package import
    /// can spell, including the spelling and the degenerate ones
    /// it must decline (the name half is then absent from the index and the
    /// specifier keeps its honest miss).
    #[test]
    fn splitting_separates_the_package_name_from_the_sub_path() {
        for (specifier, expected) in [
            // The sample shape from.
            (
                "@ohos/pulltorefresh/index",
                Some(("@ohos/pulltorefresh", "index")),
            ),
            (
                "@ohos/pulltorefresh/src/main/ets/Refresh",
                Some(("@ohos/pulltorefresh", "src/main/ets/Refresh")),
            ),
            ("pkg/sub", Some(("pkg", "sub"))),
            ("pkg/a/b/c", Some(("pkg", "a/b/c"))),
            // Traversal is the resolver's containment decision, so the
            // splitter keeps handing it over verbatim rather than eating it.
            ("@scope/pkg/../escape", Some(("@scope/pkg", "../escape"))),
            // No sub-path: the exact-name index lookup covers these.
            ("@ohos/pulltorefresh", None),
            ("pkg", None),
            ("@scope", None),
            // Degenerate spellings name no package.
            ("", None),
            ("@scope/", None),
            ("@scope//x", None),
            ("pkg/", None),
            ("pkg//x", None),
            ("@", None),
            ("@/", None),
            ("/x", None),
        ] {
            assert_eq!(
                split_package_subpath(specifier),
                expected,
                "split {specifier:?}"
            );
        }
    }

    /// The file-to-package direction is lexical, picks the **deepest** indexed
    /// package, and answers `None` outside every package.
    #[test]
    fn the_deepest_indexed_package_owns_a_file() {
        let mut entries = BTreeMap::new();
        entries.insert("outer".to_string(), PathBuf::from("/p/oh_modules/outer"));
        entries.insert(
            "inner".to_string(),
            PathBuf::from("/p/oh_modules/outer/inner"),
        );
        let index = PackageIndex {
            roots: vec![PathBuf::from("/p/oh_modules")],
            entries,
        };

        assert_eq!(
            index.package_for_file(Path::new("/p/oh_modules/outer/inner/src/a.ets")),
            Some(Path::new("/p/oh_modules/outer/inner")),
            "the deepest package owns a file below both roots"
        );
        assert_eq!(
            index.package_for_file(Path::new("/p/oh_modules/outer/src/a.ets")),
            Some(Path::new("/p/oh_modules/outer")),
            "a file below only the outer package is owned by it"
        );
        assert_eq!(
            index.package_for_file(Path::new("/p/elsewhere/a.ets")),
            None,
            "a file outside every indexed package has no owner"
        );
    }

    /// Streaming ownership must preserve the old stable ordering across
    /// module installs, context owners and nested/versioned duplicate facts.
    #[test]
    fn streamed_package_owner_matches_the_sorted_oracle() {
        let mut packages = PackageSet::default();
        let outer = PackageEntityId::new(
            "outer",
            Some("1".into()),
            PathBuf::from("/p/oh_modules/outer"),
        );
        let inner = PackageEntityId::new(
            "inner",
            Some("2".into()),
            PathBuf::from("/p/oh_modules/outer/oh_modules/inner"),
        );
        let alternate = PackageEntityId::new("outer", Some("3".into()), outer.install_dir.clone());
        let mut module = ModulePackages::default();
        module.entities.insert(outer.name.clone(), outer.clone());
        packages.by_module.insert("entry".into(), module);
        packages
            .by_package
            .insert(outer.clone(), PackageIndex::default());
        packages
            .by_package
            .insert(inner.clone(), PackageIndex::default());
        packages.context_entities.extend([outer, inner, alternate]);
        for path in [
            "/p/oh_modules/outer/index.d.ts",
            "/p/oh_modules/outer/oh_modules/inner/src/a.ets",
            "/p/oh_modules/outermost/a.ets",
            "/p/unowned/a.ets",
        ] {
            let file = Path::new(path);
            let mut old: Vec<_> = packages
                .by_module
                .values()
                .flat_map(|m| m.entities.values())
                .filter(|entity| file.starts_with(&entity.install_dir))
                .collect();
            old.extend(
                packages
                    .by_package
                    .keys()
                    .filter(|entity| file.starts_with(&entity.install_dir)),
            );
            for entity in &packages.context_entities {
                if file.starts_with(&entity.install_dir) && !old.contains(&entity) {
                    old.push(entity);
                }
            }
            old.sort_by(|left, right| {
                depth(&right.install_dir)
                    .cmp(&depth(&left.install_dir))
                    .then_with(|| left.install_dir.cmp(&right.install_dir))
            });
            assert_eq!(
                packages.package_for_file(file),
                old.first().copied(),
                "{path}"
            );
        }
    }

    fn ownership_fixture(source_root: &str) -> (ProjectModel, crate::base_db::MemLoaderIo) {
        let project = ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/p"),
            workspace_uri: "file:///p".into(),
            modules: vec![crate::project::model::ModuleModel {
                name: "entry".into(),
                root: PathBuf::from("/p/entry"),
                source_root: PathBuf::from(source_root),
                language: crate::text::LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }],
            products: Vec::new(),
            sdk: crate::project::SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "ownership-proof".into(),
        };
        let io = crate::base_db::MemLoaderIo::new();
        io.add_file(
            "/p/entry/oh_modules/pkg/oh-package.json5",
            "{ name: 'pkg', types: 'index.d.ts' }",
        )
        .add_file(
            "/p/entry/oh_modules/pkg/index.d.ts",
            "export declare const value: number;",
        );
        (project, io)
    }

    #[test]
    fn unowned_source_roots_require_component_disjointness_in_both_directions() {
        for (root, disjoint) in [
            ("/p/entry/src/main/ets", true),
            ("/p/entry", false),
            ("/p/entry/oh_modules/pkg", false),
            ("/p/entry/oh_modules/pkg/src", false),
            ("/p/entry/oh_modules/pkg-extra", true),
        ] {
            let (project, io) = ownership_fixture(root);
            let packages = PackageSet::of(&project, &SeamView::new(&io));
            assert_eq!(
                packages.unowned_source_roots.contains(&PathBuf::from(root)),
                disjoint,
                "{root}"
            );
            assert!(
                packages
                    .package_for_file(Path::new("/p/entry/oh_modules/pkg/index.d.ts"))
                    .is_some()
            );
        }
    }

    #[test]
    fn project_sources_use_only_root_installs_and_detached_files_use_none() {
        let (project, io) = ownership_fixture("/p/entry/src/main/ets");
        io.add_file(
            "/p/oh_modules/pkg/index.d.ts",
            "export declare const root: number;",
        );
        let packages = PackageSet::of(&project, &SeamView::new(&io));
        for file in ["/p/entry/src/test/a.ets", "/p/tools/a.ets"] {
            let index = packages.resolution_index_for(&project, Path::new(file));
            assert_eq!(
                index.primary.resolve("pkg"),
                Some(&PathBuf::from("/p/oh_modules/pkg"))
            );
        }
        let main =
            packages.resolution_index_for(&project, Path::new("/p/entry/src/main/ets/a.ets"));
        assert_eq!(
            main.primary.resolve("pkg"),
            Some(&PathBuf::from("/p/entry/oh_modules/pkg"))
        );
        let detached = packages.resolution_index_for(&project, Path::new("/p-other/a.ets"));
        assert!(detached.primary.is_empty());
        let nested =
            packages.resolution_index_for(&project, Path::new("/p/entry/oh_modules/pkg/a.ets"));
        assert!(nested.primary.is_empty());
        assert_eq!(
            nested.hoisted.and_then(|index| index.resolve("pkg")),
            Some(&PathBuf::from("/p/oh_modules/pkg"))
        );
    }

    #[test]
    fn registering_context_entities_revokes_overlapping_negative_roots_only_in_the_new_set() {
        let source = "/p/entry/src/main/ets";
        for installed in [
            source.to_string(),
            format!("{source}/vendor"),
            "/p/entry/src".to_string(),
        ] {
            let (project, io) = ownership_fixture(source);
            let mut current = PackageSet::of(&project, &SeamView::new(&io));
            let previous = current.clone();
            assert_eq!(current.unowned_source_roots, [PathBuf::from(source)]);
            let entity = PackageEntityId::new("context", None, PathBuf::from(&installed));
            current.register_context_entity(&entity);
            assert!(current.unowned_source_roots.is_empty());
            assert_eq!(
                current.package_for_file(&PathBuf::from(&installed).join("file.ets")),
                Some(&entity)
            );
            assert_eq!(previous.unowned_source_roots, [PathBuf::from(source)]);
            assert_eq!(
                previous.package_for_file(&PathBuf::from(source).join("vendor/file.ets")),
                None
            );
        }
    }

    #[test]
    fn observing_a_version_preserves_path_disjointness_and_old_snapshots() {
        let (project, io) = ownership_fixture("/p/entry/src/main/ets");
        let mut current = PackageSet::of(&project, &SeamView::new(&io));
        let previous = current.clone();
        current.apply_version("entry", "pkg", "2.0.0".into());
        assert_eq!(current.unowned_source_roots, previous.unowned_source_roots);
        let file = Path::new("/p/entry/oh_modules/pkg/index.d.ts");
        assert_eq!(
            current
                .package_for_file(file)
                .and_then(|owner| owner.version.as_deref()),
            Some("2.0.0")
        );
        assert_eq!(
            previous
                .package_for_file(file)
                .and_then(|owner| owner.version.as_deref()),
            None
        );
    }
}
