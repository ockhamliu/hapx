//! Declared dependency facts and the pure dependency graph over them.
//!
//! # One declaration, one record
//!
//! A manifest edge is kept exactly as the document wrote it: the spelling, the
//! canonical name it names, the constraint, the **category** (`dependencies` vs
//! `devDependencies` vs `optionalDependencies`) and the site (manifest path and
//! the field that carried it). Merging `devDependencies` into `dependencies` at
//! parse time would destroy the category before a consumer could retain it;
//! [`DeclaredDependency`] is what keeps the fact.
//!
//! # What is verified and what is not
//!
//! [`Evidence`] is part of the fact, not a comment. The fixed-toolchain oracle
//! (DevEco 26.0.0.851) verified that a package's `types` entry wins over a
//! usable `main`, that a `devDependency` is importable, that the project-root
//! `oh_modules` participates after the module's own roots, and that
//! `oh_modules/default` does not shadow a module's own root. It did **not**
//! settle a `file:` sibling or alias precedence: that rule keeps today's
//! behaviour and is recorded [`Evidence::Unverified`] rather than guessed.
//!
//! # The graph
//!
//! [`DependencyGraph`] is a pure value: configs, their direct edges, and each
//! installed package's own declared edges. It answers the four questions a
//! visibility plan needs — `direct`, `visible_packages`, `package_for`,
//! `package_context` — plus the [`ConfigGeneration`] every answer belongs to.
//! It performs no IO and knows no diagnostic code; both stay with the consumer.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::config::{ConfigGeneration, ModuleConfig, ModuleConfigId};
use crate::package::PackageEntityId;

/// Whether a declared dependency names a project module or an installed
/// package.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DependencyKind {
    /// A project module (`module.json5` `moduleName` / `build-profile.json5`
    /// `srcPath`): a workspace sibling, HSP/HAR source in this project.
    Module,
    /// An installed package (`oh-package.json5` `dependencies`).
    Package,
}

impl DependencyKind {
    pub const fn name(self) -> &'static str {
        match self {
            DependencyKind::Module => "module",
            DependencyKind::Package => "package",
        }
    }
}

/// Which `oh-package.json5` list declared an edge.
///
/// The category is retained because a consumer may one day have to *report* it
/// (a dev-only import in production code), and because dropping it at parse
/// time — what found — makes that question unanswerable. It is
/// deliberately **not** a visibility gate: the oracle resolves an undeclared
/// installed package as readily as a declared one, so filtering by category
/// would be a behaviour change with no evidence behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DependencyCategory {
    Dependency,
    DevDependency,
    Optional,
    /// A declaration from a manifest shape this build does not model.
    Unknown,
}

impl DependencyCategory {
    pub const fn name(self) -> &'static str {
        match self {
            DependencyCategory::Dependency => "dependencies",
            DependencyCategory::DevDependency => "devDependencies",
            DependencyCategory::Optional => "optionalDependencies",
            DependencyCategory::Unknown => "unknown",
        }
    }
}

/// A half-open UTF-16 range in one manifest, when the parser could prove one.
///
/// The `json5` crate does not expose spans, so a parsed declaration today
/// carries `None` here and the [`ManifestSite`] still names the file and the
/// field. The type exists because the contract is "path + value range where
/// available", and a future span-aware parse must not need a model change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ValueRange {
    pub start: u32,
    pub end: u32,
}

/// Where a declaration was written.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ManifestSite {
    /// The manifest file (module `oh-package.json5`, or an installed package's
    /// own manifest for a package-context edge).
    pub path: PathBuf,
    /// The list that carried the edge (`dependencies`, `devDependencies`, ...).
    pub field: Option<String>,
    /// The value's range, when available.
    pub value_range: Option<ValueRange>,
}

impl ManifestSite {
    pub fn new(path: PathBuf, field: Option<String>) -> ManifestSite {
        ManifestSite {
            path,
            field,
            value_range: None,
        }
    }
}

/// How much this fact is backed by the fixed toolchain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Evidence {
    /// Confirmed by a DevEco 26.0.0.851 oracle probe (or by a manifest schema
    /// the toolchain ships).
    Verified,
    /// Not settled by the toolchain; the behaviour is today's and is not
    /// claimed to be the reference's.
    Unverified,
}

/// One declared dependency edge, exactly as a manifest spells it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DeclaredDependency {
    /// The manifest key or path as written (`dayjs`, `@scope/pkg`,
    /// `./har/image_operation.har`).
    pub spelling: String,
    /// The canonical dependency name: the key itself for a package edge, the
    /// resolved module name for a module edge.
    pub name: String,
    /// `^1.11.11`, `file:./har/x.har`, or the declared `srcPath`.
    pub constraint: Option<String>,
    pub kind: DependencyKind,
    pub category: DependencyCategory,
    pub site: ManifestSite,
    pub evidence: Evidence,
}

impl DeclaredDependency {
    /// A package declaration from one `oh-package.json5` list.
    pub fn package(
        name: impl Into<String>,
        constraint: impl Into<String>,
        category: DependencyCategory,
        manifest: PathBuf,
    ) -> DeclaredDependency {
        let name = name.into();
        DeclaredDependency {
            spelling: name.clone(),
            name,
            constraint: Some(constraint.into()),
            kind: DependencyKind::Package,
            category,
            site: ManifestSite::new(manifest, Some(category.name().to_string())),
            // Package discovery in the reference is directory-based and does
            // not gate on the declaration, so the *edge* is observed but its
            // category's effect is not claimed.
            evidence: Evidence::Verified,
        }
    }

    /// A declaration whose behaviour the fixed toolchain did not settle
    /// (`file:` sibling and alias precedence).
    pub fn unverified(mut self) -> DeclaredDependency {
        self.evidence = Evidence::Unverified;
        self
    }
}

/// Where a declared edge landed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DependencyTarget {
    /// An installed package entity (its own directory, name and version).
    Package(PackageEntityId),
    /// A project module of this workspace.
    Module { name: String, root: PathBuf },
    /// A declaration this project cannot place (no module owns the `srcPath`,
    /// or the package is not installed). It stays an edge: dropping it would
    /// make a complete answer claim more than it knows.
    Unplaced,
}

/// One declared edge with its resolved target.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DependencyEdge {
    pub declared: DeclaredDependency,
    pub target: DependencyTarget,
}

impl DependencyEdge {
    pub fn into_package(&self) -> Option<&PackageEntityId> {
        match &self.target {
            DependencyTarget::Package(entity) => Some(entity),
            _ => None,
        }
    }
}

/// One configuration's frozen facts, as a caller states them.
///
/// `direct` is the **declared** edge list (an HSP `srcPath`/`moduleName` edge,
/// a package's `oh-package.json5` entry). `packages` is the **installed**
/// entity set that configuration can import — an observation, not a
/// declaration: the fixed-toolchain oracle resolves an installed package whose
/// name no manifest declares, so visibility is keyed on installation while the
/// declared edges keep the category, constraint and site facts. When a caller
/// does not state a set, the declared package targets are used, which is the
/// honest default for a consumer that only knows declarations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigEntry {
    pub config: ModuleConfig,
    pub direct: Vec<DependencyEdge>,
    pub packages: BTreeSet<PackageEntityId>,
}

impl ConfigEntry {
    pub fn new(config: ModuleConfig, direct: Vec<DependencyEdge>) -> ConfigEntry {
        let packages = direct
            .iter()
            .filter_map(|edge| edge.into_package().cloned())
            .collect();
        ConfigEntry {
            config,
            direct,
            packages,
        }
    }

    /// State the installed set explicitly (the loader's observation).
    pub fn with_packages(mut self, packages: BTreeSet<PackageEntityId>) -> ConfigEntry {
        self.packages = packages;
        self
    }
}

/// One module configuration's frozen facts.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfigFacts {
    config: ModuleConfig,
    direct: Vec<DependencyEdge>,
    visible: BTreeSet<PackageEntityId>,
}

/// The immutable dependency graph of one load.
///
/// Built once by [`DependencyGraph::new`] from values a load already observed
/// (the loader is the only reader), then frozen into the snapshot. Every
/// accessor is a pure read; no consumer re-derives an edge or re-reads a
/// manifest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DependencyGraph {
    generation: ConfigGeneration,
    configs: Vec<ConfigFacts>,
    index: BTreeMap<ModuleConfigId, usize>,
    /// Each installed package's own declared edges (its package context).
    /// A package absent from the map has no observed declaration; that is not
    /// the same as "declares nothing", which is why the map is not consulted
    /// as a negative.
    package_contexts: BTreeMap<PackageEntityId, Vec<DependencyEdge>>,
}

impl DependencyGraph {
    /// Assemble a graph.
    ///
    /// The input order does not matter: configs sort by `(module, product,
    /// target)`, their edges by their declared identity and their package sets
    /// by entity, so two loads that observed the same facts produce
    /// byte-identical accessor sequences.
    pub fn new(
        generation: ConfigGeneration,
        entries: impl IntoIterator<Item = ConfigEntry>,
        package_contexts: impl IntoIterator<Item = (PackageEntityId, Vec<DependencyEdge>)>,
    ) -> DependencyGraph {
        let mut facts: Vec<ConfigFacts> = entries
            .into_iter()
            .map(|entry| {
                let mut direct = entry.direct;
                direct.sort();
                direct.dedup();
                // A declared-but-uninstalled package has an `Unplaced` target
                // and contributes no entity; an installed package the caller
                // stated stays even when nothing declares it.
                ConfigFacts {
                    config: entry.config,
                    direct,
                    visible: entry.packages,
                }
            })
            .collect();
        facts.sort_by(|left, right| {
            left.config
                .module
                .cmp(&right.config.module)
                .then_with(|| left.config.product.cmp(&right.config.product))
                .then_with(|| left.config.target.cmp(&right.config.target))
                .then_with(|| left.config.id.cmp(&right.config.id))
        });
        let index = facts
            .iter()
            .enumerate()
            .map(|(position, facts)| (facts.config.id.clone(), position))
            .collect();
        let mut package_contexts: BTreeMap<PackageEntityId, Vec<DependencyEdge>> = package_contexts
            .into_iter()
            .map(|(entity, mut edges)| {
                edges.sort();
                edges.dedup();
                (entity, edges)
            })
            .collect();
        package_contexts.retain(|_, edges| !edges.is_empty());
        DependencyGraph {
            generation,
            configs: facts,
            index,
            package_contexts,
        }
    }

    /// The dependency-fact generation every answer in this graph belongs to.
    pub fn generation(&self) -> &ConfigGeneration {
        &self.generation
    }

    /// Every configuration, in `(module, product, target)` order.
    pub fn configs(&self) -> impl Iterator<Item = &ModuleConfig> {
        self.configs.iter().map(|facts| &facts.config)
    }

    /// Every configuration of one module, in `(product, target)` order.
    pub fn configs_of<'a, 'b>(
        &'a self,
        module: &'b str,
    ) -> impl Iterator<Item = &'a ModuleConfig> + 'b
    where
        'a: 'b,
    {
        self.configs
            .iter()
            .map(|facts| &facts.config)
            .filter(move |config| config.module == module)
    }

    /// The configuration `id` names, when this graph holds it.
    pub fn config(&self, id: &ModuleConfigId) -> Option<&ModuleConfig> {
        self.index
            .get(id)
            .and_then(|position| self.configs.get(*position))
            .map(|facts| &facts.config)
    }

    /// The direct declared edges of one configuration.
    ///
    /// Empty for an unknown id: a graph cannot invent edges for a config it was
    /// not given.
    pub fn direct(&self, id: &ModuleConfigId) -> &[DependencyEdge] {
        self.index
            .get(id)
            .and_then(|position| self.configs.get(*position))
            .map_or(&[], |facts| facts.direct.as_slice())
    }

    /// The **directly installed packages** one configuration can import,
    /// sorted by entity.
    ///
    /// This is the module's visible package set: direct declarations only.
    /// Transitive packages are not here — they belong to the package context of
    /// the entity that pulls them in ([`Self::package_context`]).
    pub fn visible_packages(&self, id: &ModuleConfigId) -> &BTreeSet<PackageEntityId> {
        static EMPTY: std::sync::OnceLock<BTreeSet<PackageEntityId>> = std::sync::OnceLock::new();
        match self
            .index
            .get(id)
            .and_then(|position| self.configs.get(*position))
        {
            Some(facts) => &facts.visible,
            None => EMPTY.get_or_init(BTreeSet::new),
        }
    }

    /// The entity `name` resolves to for one configuration: the direct edge's
    /// target when several copies of one name are visible (they cannot be — a
    /// config's index is single-root first-wins, so at most one edge per name
    /// lands).
    pub fn package_for(&self, id: &ModuleConfigId, name: &str) -> Option<&PackageEntityId> {
        self.index
            .get(id)
            .and_then(|position| self.configs.get(*position))
            .and_then(|facts| facts.visible.iter().find(|entity| entity.name == name))
    }

    /// One installed package's own declared edges (its **package context**):
    /// what the package itself may import, resolved inside that package's own
    /// roots.
    ///
    /// Empty when no declaration was observed for the entity. A caller that
    /// needs "observed and empty" versus "not observed" asks
    /// [`Self::package_context_known`].
    pub fn package_context(&self, entity: &PackageEntityId) -> &[DependencyEdge] {
        self.package_contexts.get(entity).map_or(&[], Vec::as_slice)
    }

    /// Whether this graph holds an observed context for `entity`.
    pub fn package_context_known(&self, entity: &PackageEntityId) -> bool {
        self.package_contexts.contains_key(entity)
    }

    /// Every package entity the graph knows how to resolve (visible in some
    /// configuration, or named by some package context).
    pub fn entities(&self) -> BTreeSet<&PackageEntityId> {
        let mut entities: BTreeSet<&PackageEntityId> = BTreeSet::new();
        for facts in &self.configs {
            entities.extend(facts.visible.iter());
        }
        for edges in self.package_contexts.values() {
            entities.extend(edges.iter().filter_map(|edge| edge.into_package()));
        }
        entities
    }

    /// Whether the graph holds no configuration at all.
    pub fn is_empty(&self) -> bool {
        self.configs.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModuleConfig;

    fn entity(name: &str, version: &str, dir: &str) -> PackageEntityId {
        PackageEntityId::new(name, Some(version.into()), PathBuf::from(dir))
    }

    fn edge(name: &str, entity: PackageEntityId) -> DependencyEdge {
        DependencyEdge {
            declared: DeclaredDependency::package(
                name,
                "^1.0.0",
                DependencyCategory::Dependency,
                PathBuf::from(format!("/p/{}/oh-package.json5", name)),
            ),
            target: DependencyTarget::Package(entity),
        }
    }

    fn config(module: &str, product: Option<&str>, generation: &ConfigGeneration) -> ModuleConfig {
        ModuleConfig::new(
            module,
            product.map(str::to_string),
            None,
            None,
            Vec::new(),
            generation.clone(),
        )
    }

    #[test]
    fn a_config_sees_its_own_packages_and_the_other_modules_do_not() {
        let generation = ConfigGeneration::of("facts");
        let a = config("a", Some("default"), &generation);
        let b = config("b", Some("default"), &generation);
        let a_dayjs = entity("dayjs", "1.11.13", "/p/a/oh_modules/dayjs");
        let b_dayjs = entity("dayjs", "1.11.11", "/p/b/oh_modules/dayjs");
        let graph = DependencyGraph::new(
            generation.clone(),
            vec![
                ConfigEntry::new(a.clone(), vec![edge("dayjs", a_dayjs.clone())]),
                ConfigEntry::new(b.clone(), vec![edge("dayjs", b_dayjs.clone())]),
            ],
            Vec::new(),
        );

        assert_eq!(graph.generation(), &generation);
        assert_eq!(graph.package_for(&a.id, "dayjs"), Some(&a_dayjs));
        assert_eq!(graph.package_for(&b.id, "dayjs"), Some(&b_dayjs));
        assert_eq!(graph.visible_packages(&a.id).len(), 1);
        assert!(graph.visible_packages(&a.id).contains(&a_dayjs));
        assert!(!graph.visible_packages(&a.id).contains(&b_dayjs));
    }

    #[test]
    fn a_package_context_is_that_packages_own_edges() {
        let generation = ConfigGeneration::of("facts");
        let a = config("a", None, &generation);
        let top = entity("top", "1.0.0", "/p/a/oh_modules/top");
        let inner = entity("inner", "2.0.0", "/p/a/oh_modules/top/oh_modules/inner");
        let mut inner_edge = edge("inner", inner.clone());
        inner_edge.declared.site = ManifestSite::new(
            PathBuf::from("/p/a/oh_modules/top/oh-package.json5"),
            Some("dependencies".into()),
        );
        let graph = DependencyGraph::new(
            generation,
            vec![ConfigEntry::new(a.clone(), vec![edge("top", top.clone())])],
            vec![(top.clone(), vec![inner_edge])],
        );

        assert_eq!(graph.package_context(&top).len(), 1);
        assert!(graph.package_context_known(&top));
        assert!(!graph.package_context_known(&inner));
        // A transitive package is analysable from its own package, never a
        // direct import candidate for the module.
        assert!(!graph.visible_packages(&a.id).contains(&inner));
        assert_eq!(graph.package_for(&a.id, "inner"), None);
    }

    #[test]
    fn assembly_normalizes_order_and_drops_empty_contexts() {
        let generation = ConfigGeneration::of("facts");
        let later = config("z", Some("default"), &generation);
        let earlier = config("a", Some("default"), &generation);
        let pkg = entity("p", "1.0.0", "/p/a/oh_modules/p");
        let graph = DependencyGraph::new(
            generation,
            vec![
                ConfigEntry::new(later.clone(), vec![]),
                ConfigEntry::new(earlier.clone(), vec![edge("p", pkg.clone())]),
            ],
            vec![(pkg.clone(), vec![])],
        );
        let modules: Vec<&str> = graph
            .configs()
            .map(|config| config.module.as_str())
            .collect();
        assert_eq!(modules, vec!["a", "z"]);
        assert!(!graph.package_context_known(&pkg));
        assert_eq!(graph.config(&earlier.id), Some(&earlier));
        assert_eq!(graph.config(&later.id), Some(&later));
    }
}
