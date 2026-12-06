//! The path/package entry inventory.
//!
//! A **module path completion** asks where a module lives and how a specifier
//! for it is spelled. Neither question needs the module's *published surface*,
//! so the feature must not build the export catalog: that build loads every
//! module into a `LoadedModule` (ItemTree, DefMap, binder, scope) and expands
//! every `export *` chain, which is work a path completion never reads.
//!
//! This module is the index that answers those two questions and nothing else:
//! one [`PathModule`] per module target — its path, its URI, its identity
//! ([`ModuleIdentity`]), its tier ([`ModuleTier`]) and the package/SDK entry
//! specifier resolution already proved for it. It reads the snapshot's
//! **published inputs** through the query-phase [`ModuleGraph`], which has no
//! provider seam, so a build performs zero provider reads, **zero module
//! loads** and **zero parses**.
//!
//! # One derivation, two indexes
//!
//! The module *list* is the same fact for this index and for the export
//! catalog, so it is derived once ([`enumerate_module_list`]) and consumed by
//! both: [`ImportCatalog::build`](crate::analysis::imports::ImportCatalog::build)
//! extends each entry with its surface, and [`ImportPathIndex::build`] keeps the
//! entry as it is. A module can therefore never be listed by one index and not
//! the other.
//!
//! The same list names every **directory's direct children**
//! ([`ImportPathIndex::children`]): a relative module-path completion reads one
//! directory's entries instead of filtering the whole module list, so a typed
//! `../viewmodel/Zo` can never answer with another directory's modules
//!
//! # Invalidation
//!
//! The list is a function of the **path inventory** (which paths the table
//! holds), the project/SDK/config identity and the installed package entries —
//! never of source bodies. [`PathInventoryKey`] names exactly those inputs, and
//! the host-level cell reuses one build while the key is unchanged, so a
//! **body-only edit reuses** the index and a new file, a package change or a
//! reload (project/SDK/config identity) invalidates it.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::analysis::imports::catalog::{
    MAX_CATALOG_MODULES, ModuleIdentity, ModuleTier, is_module_candidate, sdk_package_entries,
    sdk_package_is_importable,
};
use crate::analysis::module_graph::{LoadedModule, ModuleGraph};
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::base_db::path_key;
use crate::resolution::sdk::SdkArea;

/// One module the path/package inventory knows: what a specifier for it is made
/// of, and nothing about what it publishes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathModule {
    /// The module's target file: the file an import of it resolves to.
    pub target: PathBuf,
    /// The target's URI spelling.
    pub uri: String,
    /// The module's stable identity (SDK package, installed package, file).
    pub identity: ModuleIdentity,
    /// The module's rank tier for a path list.
    pub tier: ModuleTier,
    /// The public entry specifier, when the target is a package or SDK entry
    /// (verified by construction exactly as [`CatalogModule::entry_specifier`]
    /// is), else `None` for a workspace file whose specifier is relative.
    ///
    /// [`CatalogModule::entry_specifier`]: crate::analysis::imports::CatalogModule::entry_specifier
    pub entry_specifier: Option<String>,
}

impl PathModule {
    /// The specifiers an import in `from` could spell for this module, best
    /// first, **unverified**.
    ///
    /// The same derivation [`CatalogModule::candidate_specifiers`] uses: a
    /// package/SDK entry is its public name, a workspace file is the relative
    /// spelling. Verification through the shared resolver stays the caller's
    /// step in both indexes.
    ///
    /// [`CatalogModule::candidate_specifiers`]: crate::analysis::imports::CatalogModule::candidate_specifiers
    pub fn candidate_specifiers(&self, from: &LoadedModule) -> Vec<String> {
        crate::analysis::imports::catalog::candidate_specifiers_for(
            self.entry_specifier.as_deref(),
            &self.target,
            from,
        )
    }
}

/// The module **list** one derivation produces, with the surface-free coverage
/// accounting both indexes need.
///
/// Shared by the export catalog and the path index so the two can never list
/// different modules: the catalog extends each entry with a surface, the path
/// index keeps the entry as it is.
#[derive(Clone, Debug)]
pub(crate) struct ModuleList {
    /// Every module target, in the catalog's canonical order.
    pub modules: Vec<PathModule>,
    /// Module candidates the path table holds.
    pub project_files: usize,
    /// Those whose identity the snapshot answers for — a candidate whose text
    /// the graph cannot reach is not loaded, exactly as before.
    pub project_loaded: usize,
    /// Importable SDK packages the SDK model indexes.
    pub sdk_packages: usize,
    /// Those whose entry the inputs hold.
    pub sdk_loaded: usize,
    /// Installed `oh_modules` package entries recognized.
    pub package_modules: usize,
    /// Whether [`MAX_CATALOG_MODULES`] cut the list.
    pub cap_reached: bool,
    /// Module candidates the graph cannot load, in table order.
    pub module_unreadable: Vec<PathBuf>,
    /// Importable SDK packages whose entry the inputs do not hold.
    pub sdk_unpublished: Vec<String>,
}

/// Enumerate the module candidates of `snapshot`, without reading any module's
/// surface.
///
/// This is the catalogue's own module loop, minus `graph.load` and
/// `collect_exports`: every `(target, uri, identity, tier, entry_specifier)`
/// row comes from the published path table and the package/SDK indexes, which
/// are path-level facts. The loadability half is kept exact without loading: a
/// candidate is listed when the snapshot interned a file identity for it
/// ([`AnalysisSnapshot::file_id_for_path`]) and can spell its URI, which is
/// precisely [`ModuleGraph::load`]'s own precondition — the parse can then only
/// fail if the path has no language, and the candidate filter already refused
/// that case.
pub(crate) fn enumerate_module_list(
    snapshot: &AnalysisSnapshot,
    graph: &ModuleGraph<'_>,
) -> ModuleList {
    let sdk_entries = sdk_package_entries(snapshot, graph);
    let mut modules: Vec<PathModule> = Vec::new();
    let mut project_files = 0usize;
    let mut project_loaded = 0usize;
    let mut package_modules = 0usize;
    let mut cap_reached = false;
    let mut module_unreadable: Vec<PathBuf> = Vec::new();

    for path in snapshot.known_paths() {
        let path = path_key(&path);
        // The ownership question is the SDK model's, not a path prefix spelled
        // here: a platform may declare several sibling roots, and every one of
        // them is the same SDK.
        let sdk_owned = snapshot.sdk.owns_declaration_path(&path);
        let sdk_name = sdk_entries.get(&path);
        // A file inside the SDK's declaration tree is indexed only when it is a
        // package entry: every other SDK file is a re-export target reached
        // through its own package.
        if sdk_owned && sdk_name.is_none() {
            continue;
        }
        // A published input that is not a module candidate (a manifest, a
        // resource configuration file) is not a module: the language model
        // decides, exactly as the catalog's own loop does.
        if !is_module_candidate(snapshot, &path) {
            continue;
        }
        if !sdk_owned {
            project_files += 1;
        }
        // The loadability half of the catalog's accounting, read without a
        // load: an interned identity plus a URI is `ModuleGraph::load`'s whole
        // precondition once the path has a language.
        let Some(uri) = snapshot
            .file_id_for_path(&path)
            .and_then(|file_id| snapshot.uri(file_id))
            .map(str::to_string)
        else {
            module_unreadable.push(path.clone());
            continue;
        };
        if !sdk_owned {
            project_loaded += 1;
        }
        if modules.len() >= MAX_CATALOG_MODULES {
            cap_reached = true;
            break;
        }
        let (identity, tier, entry_specifier) = if let Some(name) = sdk_name {
            let tier = match snapshot.sdk.area_of(&path) {
                SdkArea::Kits => ModuleTier::SdkKit,
                _ => ModuleTier::SdkOhos,
            };
            (ModuleIdentity::Sdk(name.clone()), tier, Some(name.clone()))
        } else if let Some(name) = graph.package_name_of(&path) {
            package_modules += 1;
            (
                ModuleIdentity::Package(name.clone()),
                ModuleTier::Package,
                Some(name),
            )
        } else {
            (
                ModuleIdentity::File(path.clone()),
                ModuleTier::Project,
                None,
            )
        };
        modules.push(PathModule {
            target: path,
            uri,
            identity,
            tier,
            entry_specifier,
        });
    }

    // Every **importable** SDK package the model indexes is a target a user can
    // write a specifier for; one whose entry the inputs do not hold is a real
    // hole. An ambient declaration area's file stem is not a module specifier.
    let loaded_targets: BTreeSet<&PathBuf> = modules.iter().map(|module| &module.target).collect();
    let mut sdk_packages = 0usize;
    let mut sdk_loaded = 0usize;
    let mut sdk_unpublished: Vec<String> = Vec::new();
    for name in snapshot.sdk.packages() {
        let Some(target) = snapshot.sdk.resolve_target(name) else {
            continue;
        };
        if !sdk_package_is_importable(&snapshot.sdk, target.path()) {
            continue;
        }
        sdk_packages += 1;
        let entry = sdk_entries
            .iter()
            .find(|(_, package)| package.as_str() == name)
            .map(|(path, _)| path);
        match entry {
            Some(path) if loaded_targets.contains(path) => sdk_loaded += 1,
            _ => sdk_unpublished.push(name.to_string()),
        }
    }

    // Deterministic module order: tier, then identity, then target — the order
    // the catalog publishes, so a path list and an auto-import list agree.
    modules.sort_by(|left, right| {
        left.tier
            .cmp(&right.tier)
            .then_with(|| left.identity.cmp(&right.identity))
            .then_with(|| left.target.cmp(&right.target))
    });

    ModuleList {
        modules,
        project_files,
        project_loaded,
        sdk_packages,
        sdk_loaded,
        package_modules,
        cap_reached,
        module_unreadable,
        sdk_unpublished,
    }
}

/// One direct child of a directory, as a **relative module-path completion**
/// candidate.
///
/// The child is derived from the published project files, not from a
/// filesystem read: an entry the snapshot does not hold can never be listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PathChild {
    /// The child's path: a module file, or the directory itself.
    pub(crate) path: PathBuf,
    /// Whether the child is a directory rather than a module file.
    pub(crate) directory: bool,
    /// For a directory, one published module file below it: the witness the
    /// completion verifies the directory's own specifier against, so a listed
    /// directory is always on a path the resolver accepts.
    pub(crate) witness: Option<PathBuf>,
}

/// Group every project module file under each directory on its path, so a
/// relative completion reads one directory's children instead of filtering the
/// whole module list.
///
/// A directory is registered as a child even when no module file sits directly
/// in it: exactly the entries an editor shows while the user spells a path.
/// Package and SDK modules are not grouped here — their specifiers are package
/// names, which the package/SDK half of path completion spells.
fn directory_children(
    modules: &[PathModule],
    project_root: &Path,
) -> BTreeMap<PathBuf, Vec<PathChild>> {
    let mut grouped: BTreeMap<PathBuf, BTreeMap<String, PathChild>> = BTreeMap::new();
    for module in modules {
        if module.tier != ModuleTier::Project {
            continue;
        }
        let Ok(relative) = module.target.strip_prefix(project_root) else {
            continue;
        };
        let depth = relative.components().count();
        let mut directory = project_root.to_path_buf();
        for (index, component) in relative.components().enumerate() {
            let Some(name) = component.as_os_str().to_str() else {
                break;
            };
            let directory_child = index + 1 < depth;
            let path = directory.join(component);
            grouped
                .entry(directory.clone())
                .or_default()
                .entry(name.to_string())
                .or_insert_with(|| PathChild {
                    path: path.clone(),
                    directory: directory_child,
                    witness: directory_child.then(|| module.target.clone()),
                });
            if !directory_child {
                break;
            }
            directory = path;
        }
    }
    grouped
        .into_iter()
        .map(|(directory, children)| (directory, children.into_values().collect()))
        .collect()
}

/// The path/package entry inventory of one snapshot revision.
#[derive(Debug)]
pub struct ImportPathIndex {
    modules: Vec<PathModule>,
    /// Directory → its direct children, in name order.
    children: BTreeMap<PathBuf, Vec<PathChild>>,
    module_list_complete: bool,
    retained_bytes: usize,
}

impl ImportPathIndex {
    /// Build the index over one frozen snapshot.
    ///
    /// One [`ModuleGraph`] serves the enumeration; it is dropped when the build
    /// returns, and no `LoadedModule`, `ItemTree` or document is ever created.
    pub fn build(snapshot: &AnalysisSnapshot) -> ImportPathIndex {
        let graph = ModuleGraph::new(snapshot);
        let list = enumerate_module_list(snapshot, &graph);
        // The module list is the whole one exactly when the table is and no cap
        // was reached: every listed candidate's identity was answered for
        // without a load, and a candidate the table could not answer for is
        // already excluded from both counts above.
        let module_list_complete = snapshot.project_inputs_complete()
            && list.project_loaded == list.project_files
            && !list.cap_reached;
        let children = directory_children(&list.modules, &snapshot.project.root);
        let mut retained_bytes: usize = list
            .modules
            .iter()
            .map(|module| module.target.as_os_str().len() + module.uri.len())
            .sum();
        retained_bytes += children
            .iter()
            .map(|(directory, entries)| {
                directory.as_os_str().len()
                    + entries
                        .iter()
                        .map(|entry| {
                            entry.path.as_os_str().len()
                                + entry
                                    .witness
                                    .as_ref()
                                    .map_or(0, |witness| witness.as_os_str().len())
                                + 1
                        })
                        .sum::<usize>()
            })
            .sum::<usize>();
        ImportPathIndex {
            modules: list.modules,
            children,
            module_list_complete,
            retained_bytes,
        }
    }

    /// Every indexed module, in the deterministic tier/identity order.
    pub fn modules(&self) -> &[PathModule] {
        &self.modules
    }

    /// The direct children of `directory`, in name order; empty when the
    /// directory holds no project module.
    ///
    /// A **relative module-path completion** reads exactly this slice: the
    /// typed directory's entries, never the whole module list.
    pub(crate) fn children(&self, directory: &Path) -> &[PathChild] {
        self.children
            .get(directory)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    /// Whether this module list is the whole one: the project's file table is
    /// complete, every candidate's identity was answered for, and no module cap
    /// was reached.
    ///
    /// A path completion rests on this rather than on any surface's
    /// completeness: listing specifiers needs the *modules*, not their exports,
    /// so an SDK package whose surface has not been published does not shorten
    /// a path list (the catalog's own
    /// [`ImportCoverage::module_list_complete`] states the same rule).
    ///
    /// [`ImportCoverage::module_list_complete`]: crate::analysis::imports::ImportCoverage::module_list_complete
    pub fn module_list_complete(&self) -> bool {
        self.module_list_complete
    }

    /// Estimated bytes the index retains. Measurement state: no answer reads
    /// it.
    pub fn retained_bytes(&self) -> usize {
        self.retained_bytes
    }
}

/// The inputs the path/package inventory is a function of.
///
/// A body-only edit moves none of them, so the two clients that share one host
/// keep one index across an ordinary typing burst; a new or removed path, a
/// changed package entry, or a reload that replaces the project, SDK or config
/// surface moves at least one, and the next ask rebuilds.
///
/// The three arena identities are pointer identities on purpose: they are
/// replaced (never mutated) by a load or a rediscovery, so comparing them is
/// exact and O(1), while content comparison would rebuild on every edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathInventoryKey {
    /// The published path table, sorted.
    paths: Vec<PathBuf>,
    /// Whether the table claims to be the whole project.
    complete: bool,
    /// `Arc<SdkModel>` identity.
    sdk: usize,
    /// `Arc<ConfigInputs>` identity.
    config: usize,
    /// `Arc<ProjectModel>` identity.
    project: usize,
    /// The installed package entries `(name, entry path)`, sorted by name —
    /// what a package specifier is spelled from.
    packages: Vec<(String, PathBuf)>,
}

impl PathInventoryKey {
    /// The key `snapshot` describes.
    pub fn of(snapshot: &AnalysisSnapshot) -> PathInventoryKey {
        let graph = ModuleGraph::new(snapshot);
        PathInventoryKey {
            paths: snapshot.known_paths(),
            complete: snapshot.project_inputs_complete(),
            sdk: Arc::as_ptr(&snapshot.sdk) as usize,
            config: Arc::as_ptr(snapshot.config()) as usize,
            project: Arc::as_ptr(&snapshot.project) as usize,
            packages: graph.package_entries(),
        }
    }
}
