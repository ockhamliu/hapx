//! The **dependency plan**: one load's declared edges, installed package
//! identities, per-configuration visibility and package contexts, derived once
//! and frozen for every query.
//!
//! # What it replaces
//!
//! Before this module, five call sites rebuilt one flat name-keyed package
//! index over the union of *every* module's `oh_modules` roots: the loader's
//! import surface and closure walk, the query-time module graph, the
//! resolution diagnostics and the resource dependency map. A name installed in
//! two modules resolved to whichever module sorted first, and a package
//! installed inside another package became indistinguishable from a declared
//! direct dependency. The plan replaces that with per-module indexes, real
//! package entities, and an explicit direct-versus-package-context split.
//!
//! # Where the facts come from
//!
//! Everything is read through the caller's [`InputView`] — the snapshot's
//! frozen inputs on the query path, the memoizing provider-backed view at the
//! loader boundary. No file is opened here and no provider round trip happens,
//! so the plan is a pure function of what a load published:
//!
//! * `build-profile.json5` — products and per-module targets;
//! * each module's `oh-package.json5` — package name, version and **declared**
//!   edges with their category;
//! * each module's `oh_modules/.ohpm/lock.json5` — lock-resolved versions;
//! * each installed package's own `oh-package.json5` — that package's declared
//!   edges (its package context), when the load published the manifest;
//! * the published directory listings — what is actually installed, read by
//!   [`PackageSet`].
//!
//! # No union across products or targets
//!
//! One [`ModuleConfig`] is built **per declared product** for every module, so
//! a module that two products build has two configurations with two identities
//! and two source-set lists. Nothing merges them: the served configuration is
//! the product plan's declared default (`products[0]`), and a batch check may
//! ask for another by name. An unknown request and a duplicate product
//! declaration are [`SelectionError`] facts, never silently collapsed.
//!
//! `build_mode` is `None` in every configuration: the shared manifest model
//! does not parse `buildModeSet` into a request surface, so the plan states
//! "no build mode selected" rather than inventing hvigor's default.
//!
//! # Direct versus transitive (stated once)
//!
//! ```text
//! visible(config)        = the installed packages of that module's own roots
//!                          (declared or not: the reference resolves by
//!                          installation, verified by the oracle)
//!                          ∪ that module's direct HSP edges
//! package_context(entity) = the entities that package's own manifest declares,
//!                          resolved in the package's own roots first
//! ```
//!
//! A package reached only through another package's context is analysable from
//! inside that package; it is never a direct import candidate for the module.
//! Re-exports do not create new direct candidates — they keep the declaring
//! package's identity.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use hapx_project::config::{
    ConfigFacts, ConfigGeneration, ModuleConfig, ModuleConfigId, ProductSelection, SelectionError,
    SelectionRequest,
};
use hapx_project::dependency::{
    ConfigEntry, DeclaredDependency, DependencyCategory, DependencyEdge, DependencyGraph,
    DependencyKind, DependencyTarget, Evidence, ManifestSite,
};
use hapx_project::package::PackageEntityId;

use crate::base_db::{DirAnswer, InputView};
use crate::project::manifest::{self, BuildProfile, ModuleRef};
use crate::project::model::{ModuleModel, ProjectModel};
use crate::project::product::{self, ProductLimits, SourceSetFact};
use crate::resolution::imports::{ImportContext, ImportVisibility};
use crate::resolution::packages::{ModulePackages, PackageIndex, PackageSet};
use crate::resources::ResourceDependencies;
use crate::resources::ResourceDependencyKind;
use crate::resources::visibility::ResourceDependency;

/// The retained facts of one module.
///
/// These are the facts the pre- model parsed and dropped: the module's own
/// package identity, the lock's resolved versions, and every declared edge with
/// its category and site. They live in the plan rather than on
/// [`ModuleModel`](crate::project::model::ModuleModel) because they are derived
/// from published inputs — the same reason the HSP edges are resolved on
/// demand — and because the model's equality drives project reloads.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModuleDependencyFacts {
    pub module: String,
    pub root: PathBuf,
    /// The `name` the module's `oh-package.json5` declares.
    pub package_name: Option<String>,
    /// The `version` it declares.
    pub package_version: Option<String>,
    /// Lock-resolved versions (`oh_modules/.ohpm/lock.json5`).
    pub lock: BTreeMap<String, String>,
    /// Every declared edge, in manifest order.
    pub declared: Vec<DeclaredDependency>,
    /// Whether the module's **declarations are known** in this load.
    ///
    /// True when the manifest text was published through the load's view, or
    /// when the discovered model already parsed it and carried the merged
    /// dependency view into the plan. A manifest no load observed at all is not
    /// "this module declares nothing": an incomplete load must not read its
    /// absent declarations as "no declarations" and diagnose an undeclared
    /// import (mirrors 's incomplete-load fallback).
    pub manifest_published: bool,
}

impl ModuleDependencyFacts {
    /// The declared package names of one category, in name order.
    pub fn declared_in(&self, category: DependencyCategory) -> Vec<&DeclaredDependency> {
        self.declared
            .iter()
            .filter(|edge| edge.category == category)
            .collect()
    }

    /// The lock version of `name`, when the lock resolves it.
    pub fn locked(&self, name: &str) -> Option<&str> {
        self.lock.get(name).map(String::as_str)
    }
}

/// One thing the plan could not claim, in a form a consumer can report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanIssue {
    /// The module the issue belongs to, when it is module-scoped.
    pub module: Option<String>,
    pub kind: PlanIssueKind,
}

/// The concrete reason a dependency fact is not claimed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanIssueKind {
    /// The project's product/target selection is unsatisfiable.
    Selection(SelectionError),
    /// A manifest the plan needed is published but unreadable.
    Manifest { path: PathBuf, reason: String },
    /// A declared package is not installed in this module's roots.
    MissingPackage { name: String },
    /// A declared HSP edge names no module of this project.
    UnplacedModule { name: String },
}

impl PlanIssue {
    pub fn message(&self) -> String {
        match &self.kind {
            PlanIssueKind::Selection(error) => error.message(),
            PlanIssueKind::Manifest { path, reason } => {
                format!("cannot read {}: {reason}", path.display())
            }
            PlanIssueKind::MissingPackage { name } => {
                format!("declared package `{name}` is not installed in this module's oh_modules")
            }
            PlanIssueKind::UnplacedModule { name } => {
                format!("declared module `{name}` is not a module of this project")
            }
        }
    }
}

/// The **declared** import surface of one module.
///
/// This is the set the reference's specifier completion offers and the set the
/// stricter hapx layer filters direct candidates by. It is deliberately not
/// [`DependencyPlan::visible_packages`]: that is the *installed* set, and the
/// project root installs packages for every module, so it is a superset.
///
/// `names` = module `dependencies`/`devDependencies` (and `optionalDependencies`,
/// which are declarations too) ∪ lock-only module names ∪ the project-root
/// `oh-package.json5` declarations, minus names that are reachable **only**
/// through a visible package's own context (a transitive package is analysable
/// inside its owner, never offered as a module specifier).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DeclaredSurface {
    /// The module this surface belongs to; `None` for a detached derivation.
    pub module: Option<String>,
    /// The names a specifier may spell, in name order.
    pub names: BTreeSet<String>,
    /// The subset that comes from the project-root manifest.
    pub from_root: BTreeSet<String>,
    /// Declared names no installed entity answers (never fabricated).
    pub unresolved: BTreeSet<String>,
    /// Whether the module's own manifest was published in this load.
    pub manifest_published: bool,
}

impl DeclaredSurface {
    /// Whether `name` is a declared specifier for this module.
    pub fn contains(&self, name: &str) -> bool {
        self.names.contains(name)
    }

    /// Whether `name` is declared but not installed.
    pub fn is_unresolved(&self, name: &str) -> bool {
        self.unresolved.contains(name)
    }
}

/// One load's dependency facts and per-configuration graph.
///
/// Built by [`DependencyPlan::of`]; every accessor is a pure read of the frozen
/// value, so a query over a snapshot never re-reads a manifest or a listing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DependencyPlan {
    graph: DependencyGraph,
    packages: PackageSet,
    modules: BTreeMap<String, ModuleDependencyFacts>,
    selection: ProductSelection,
    /// The served (default) configuration of each module.
    active: BTreeMap<String, ModuleConfigId>,
    /// The project-root declared surface, including whether its manifest was
    /// successfully parsed. Names alone cannot distinguish unknown from empty.
    root_surface: DeclaredSurface,
    /// The declared import surface of every module, computed once at build
    /// time so a query is a map lookup.
    surfaces: BTreeMap<String, DeclaredSurface>,
    /// The declared names of every package whose own context the plan observed.
    package_declared: BTreeMap<PackageEntityId, BTreeSet<String>>,
    /// The project's declared build modes (`app.buildModeSet` or a top-level
    /// set, through the shared manifest model). A requested mode is a no-op
    /// here: build mode selects build options, not dependency facts.
    build_modes: Vec<String>,
    degraded: Vec<String>,
    issues: Vec<PlanIssue>,
}

impl DependencyPlan {
    /// Build the plan from `project` through `view`.
    ///
    /// The build is deterministic: modules keep the model's named order, configs
    /// sort by `(module, product)`, edges and entities sort by their own total
    /// order, and the generation is a digest of a canonical fact encoding.
    pub fn of(project: &ProjectModel, view: &dyn InputView) -> DependencyPlan {
        DependencyPlan::with_limits(project, view, &ProductLimits::default())
    }

    /// [`of`](Self::of) over a package set the caller already scanned.
    ///
    /// The loader scans once and hands the result in, so the plan and the load
    /// share one `PackageSet` (and one scan) instead of scanning twice.
    pub fn of_with_packages(
        project: &ProjectModel,
        view: &dyn InputView,
        packages: PackageSet,
    ) -> DependencyPlan {
        DependencyPlan::build(project, view, &ProductLimits::default(), Some(packages))
    }

    /// [`of`](Self::of) under explicit product limits (a test that has to reach
    /// a target cap).
    pub fn with_limits(
        project: &ProjectModel,
        view: &dyn InputView,
        limits: &ProductLimits,
    ) -> DependencyPlan {
        DependencyPlan::build(project, view, limits, None)
    }

    fn build(
        project: &ProjectModel,
        view: &dyn InputView,
        limits: &ProductLimits,
        provided_packages: Option<PackageSet>,
    ) -> DependencyPlan {
        let mut degraded: Vec<String> = Vec::new();
        let mut issues: Vec<PlanIssue> = Vec::new();
        let mut generation_facts = ConfigFacts::new();

        let profile_path = project.root.join("build-profile.json5");
        let profile: Option<BuildProfile> = match read_text(view, &profile_path) {
            Some(text) => match manifest::parse_build_profile(&text, &profile_path) {
                Ok(profile) => Some(profile),
                Err(error) => {
                    issues.push(PlanIssue {
                        module: None,
                        kind: PlanIssueKind::Manifest {
                            path: profile_path.clone(),
                            reason: error.to_string(),
                        },
                    });
                    None
                }
            },
            None => None,
        };
        // The project-root `oh-package.json5` is a declaration source of its
        // own (the reference offers its `devDependencies` from every module;
        // the real corpus declares `@ohos/hypium`/`@ohos/hamock` there for
        // `src/test`). never read it; does, through the same view.
        let root_package_path = project.root.join("oh-package.json5");
        let mut root_declared: BTreeSet<String> = BTreeSet::new();
        let mut root_manifest_published = false;
        if let Some(text) = read_text(view, &root_package_path) {
            match manifest::parse_oh_package(&text, &root_package_path) {
                Ok(package) => {
                    root_manifest_published = true;
                    root_declared = package
                        .declared
                        .iter()
                        .map(|declared| declared.name.clone())
                        .collect();
                }
                Err(error) => issues.push(PlanIssue {
                    module: None,
                    kind: PlanIssueKind::Manifest {
                        path: root_package_path.clone(),
                        reason: error.to_string(),
                    },
                }),
            }
        }
        generation_facts.push(
            "root-manifest-published",
            if root_manifest_published {
                "true"
            } else {
                "false"
            },
        );
        for name in &root_declared {
            generation_facts.push("root-declared", name);
        }

        if profile.is_none() && !project.products.is_empty() {
            degraded.push(format!(
                "the project build-profile {} is not available in this load, so product and \
                 source-set selection is the discovered model's and no target is claimed",
                profile_path.display()
            ));
        }

        let declared_products: Vec<String> = match &profile {
            Some(profile) => profile
                .products
                .iter()
                .map(|product| product.name.clone())
                .collect(),
            None => project
                .products
                .iter()
                .map(|product| product.name.clone())
                .collect(),
        };
        let selection = ProductSelection::resolve(&declared_products, None);
        if let Some(error) = &selection.error {
            issues.push(PlanIssue {
                module: None,
                kind: PlanIssueKind::Selection(error.clone()),
            });
        }
        generation_facts.push("products", &declared_products.join(","));
        generation_facts.push("selected-product", selection.selected().unwrap_or(""));

        // The installed set and the retained per-module facts.
        let mut packages = provided_packages.unwrap_or_else(|| PackageSet::of(project, view));
        let mut modules: BTreeMap<String, ModuleDependencyFacts> = BTreeMap::new();
        for module in &project.modules {
            let facts = module_facts(module, view, &mut issues);
            generation_facts.push("module", &module.name);
            generation_facts.push_path("module-root", &module.root);
            generation_facts.push("package-name", facts.package_name.as_deref().unwrap_or(""));
            generation_facts.push(
                "package-version",
                facts.package_version.as_deref().unwrap_or(""),
            );
            for (name, version) in &facts.lock {
                generation_facts.push("lock", &format!("{name}@{version}"));
            }
            for declared in &facts.declared {
                generation_facts.push(
                    "declared",
                    &format!(
                        "{}:{}:{}:{}",
                        declared.name,
                        declared.constraint.as_deref().unwrap_or(""),
                        declared.category.name(),
                        declared.site.path.display()
                    ),
                );
            }
            for entity in packages
                .for_module(&module.name)
                .into_iter()
                .flat_map(ModulePackages::entities)
            {
                generation_facts.push(
                    "installed",
                    &format!(
                        "{}@{}:{}",
                        entity.name,
                        entity.version.as_deref().unwrap_or(""),
                        entity.install_dir.display()
                    ),
                );
            }
            // The scan states a version only when the container or a published
            // manifest states one. The plan holds the module's lock, so a
            // missing version is filled from it here (and from the installed
            // package's own manifest when the load published one).
            let installed: Vec<(String, Option<String>)> = packages
                .for_module(&module.name)
                .into_iter()
                .flat_map(ModulePackages::entities)
                .map(|entity| (entity.name.clone(), entity.version.clone()))
                .collect();
            // A version is a **declared-identity** fact: reading
            // the manifest of a package no module declares is exactly the
            // unnecessary metadata probe the bounded load plan forbids. An
            // undeclared installed entity keeps the version the scan observed
            // (usually none) and contributes no manifest read.
            let declared_names: BTreeSet<&str> = facts
                .declared
                .iter()
                .map(|declared| declared.name.as_str())
                .chain(facts.lock.keys().map(String::as_str))
                .chain(root_declared.iter().map(String::as_str))
                .collect();
            for (name, current) in installed {
                if current.is_some() || !declared_names.contains(name.as_str()) {
                    continue;
                }
                let version = packages
                    .for_module(&module.name)
                    .and_then(|module_packages| module_packages.entity(&name))
                    .and_then(|entity| {
                        read_text(view, &entity.install_dir.join("oh-package.json5"))
                    })
                    .and_then(|text| {
                        let path = packages
                            .for_module(&module.name)
                            .and_then(|module_packages| module_packages.entity(&name))
                            .map(|entity| entity.install_dir.join("oh-package.json5"))?;
                        manifest::parse_oh_package(&text, &path)
                            .ok()
                            .map(|package| package.version)
                            .filter(|version| !version.trim().is_empty())
                    })
                    .or_else(|| facts.lock.get(&name).cloned());
                if let Some(version) = version {
                    packages.apply_version(&module.name, &name, version);
                }
            }
            modules.insert(module.name.clone(), facts);
        }

        // The configurations' effective source sets, per product: this is
        // ProductPlan's own rule, asked once per (module, product).
        // A duplicate product declaration makes "the product named X"
        // ambiguous: the configurations still exist (their facts are real) but
        // none of them is claimed as the served one, and the ambiguity is an
        // issue. Deduplicating the names keeps two identical configs from being
        // built for one spelling.
        let mut product_names = declared_products.clone();
        product_names.sort();
        product_names.dedup();
        let products: Vec<Option<String>> = if declared_products.is_empty() {
            vec![None]
        } else {
            product_names
                .iter()
                .map(|product| Some(product.clone()))
                .collect()
        };
        // A project with no declared product is not an error: its sole
        // `product = None` configuration is the served one. Only an
        // unsatisfiable selection (an ambiguity) claims nothing.
        let selection_claimed = selection.error.is_none();
        let mut source_sets: BTreeMap<(String, Option<String>), Vec<String>> = BTreeMap::new();
        for module in &project.modules {
            let entry = profile.as_ref().and_then(|profile| {
                profile
                    .modules
                    .iter()
                    .find(|entry| entry.name == module.name)
            });
            for product in &products {
                let names: Vec<String> = source_sets_for(
                    module,
                    entry,
                    product.as_deref(),
                    view,
                    limits,
                    &mut degraded,
                )
                .into_iter()
                .map(|fact| fact.name)
                .collect();
                for name in &names {
                    generation_facts.push(
                        "source-set",
                        &format!(
                            "{}:{}:{name}",
                            module.name,
                            product.as_deref().unwrap_or("")
                        ),
                    );
                }
                source_sets.insert((module.name.clone(), product.clone()), names);
            }
        }

        // Each installed package's own context, resolved inside the package's
        // own roots first and the **project-root** namespace second (hoisting),
        // recursively so a nested dependency is a first-class entity too.
        let contexts = package_contexts(
            view,
            &mut packages,
            &modules,
            &root_declared,
            &mut issues,
            &mut generation_facts,
        );
        let generation = generation_facts.generation();

        let mut entries: Vec<ConfigEntry> = Vec::new();
        let mut active: BTreeMap<String, ModuleConfigId> = BTreeMap::new();
        for module in &project.modules {
            let facts = modules.get(&module.name).cloned().unwrap_or_default();
            let direct = direct_edges(
                project,
                view,
                module,
                &facts,
                &packages,
                &profile_path,
                &mut issues,
            );
            let installed: BTreeSet<PackageEntityId> = packages
                .for_module(&module.name)
                .into_iter()
                .flat_map(ModulePackages::entities)
                .cloned()
                .collect();
            for product in &products {
                let selected = source_sets
                    .get(&(module.name.clone(), product.clone()))
                    .cloned()
                    .unwrap_or_default();
                // The **product-wide** configuration: every target the product
                // activates, and the one a request that names no target is
                // served from.
                let wide = ModuleConfig::new(
                    module.name.clone(),
                    product.clone(),
                    None,
                    None,
                    selected.clone(),
                    generation.clone(),
                );
                if selection_claimed && product.as_deref() == selection.selected() {
                    active.insert(module.name.clone(), wide.id.clone());
                }
                entries
                    .push(ConfigEntry::new(wide, direct.clone()).with_packages(installed.clone()));
                // One configuration per **target** the product activates, so a
                // module built under several targets has a separate identity
                // for each (`SelectionRequest::target` addresses it) and no
                // target's facts are a union of another's.
                for target in &selected {
                    let config = ModuleConfig::new(
                        module.name.clone(),
                        product.clone(),
                        Some(target.clone()),
                        None,
                        vec![target.clone()],
                        generation.clone(),
                    );
                    entries.push(
                        ConfigEntry::new(config, direct.clone()).with_packages(installed.clone()),
                    );
                }
            }
        }
        let graph = DependencyGraph::new(generation, entries, contexts);

        // The declared surfaces and package contexts, computed once from the
        // frozen facts. A surface reads no file: it is a projection of
        // `modules`, the root manifest and the graph's own package contexts.
        let mut surfaces: BTreeMap<String, DeclaredSurface> = BTreeMap::new();
        for (module, facts) in &modules {
            surfaces.insert(
                module.clone(),
                declared_surface_for(module, facts, &root_declared, &packages, &graph),
            );
        }
        let mut package_declared: BTreeMap<PackageEntityId, BTreeSet<String>> = BTreeMap::new();
        for entity in graph.entities() {
            let names: BTreeSet<String> = graph
                .package_context(entity)
                .iter()
                .map(|edge| edge.declared.name.clone())
                .collect();
            package_declared.insert(entity.clone(), names);
        }

        let root_surface = DeclaredSurface {
            unresolved: root_declared
                .iter()
                .filter(|name| packages.project_index().resolve(name).is_none())
                .cloned()
                .collect(),
            from_root: root_declared.clone(),
            names: root_declared,
            manifest_published: root_manifest_published,
            ..DeclaredSurface::default()
        };
        DependencyPlan {
            graph,
            packages,
            modules,
            selection,
            active,
            root_surface,
            surfaces,
            package_declared,
            build_modes: project.effective.build_modes.clone(),
            degraded,
            issues,
        }
    }

    /// Whether this plan holds no configuration at all — a default/empty value
    /// (no project loaded) and a detached project both answer `true`.
    ///
    /// An empty plan is the marker a snapshot uses to derive its own from the
    /// frozen inputs it was handed (see `AnalysisSnapshot::new`), which keeps a
    /// fixture-built snapshot as self-consistent as a host-built one without a
    /// second scan.
    pub fn is_empty(&self) -> bool {
        self.graph.is_empty()
    }

    /// The dependency-fact generation this plan was built at.
    pub fn generation(&self) -> &ConfigGeneration {
        self.graph.generation()
    }

    /// The frozen graph.
    pub fn graph(&self) -> &DependencyGraph {
        &self.graph
    }

    /// The installed packages of every module (the per-module indexes).
    pub fn packages(&self) -> &PackageSet {
        &self.packages
    }

    /// The retained facts of one module.
    pub fn module(&self, module: &str) -> Option<&ModuleDependencyFacts> {
        self.modules.get(module)
    }

    /// Every module the plan describes, in name order.
    pub fn module_names(&self) -> impl Iterator<Item = &str> {
        self.modules.keys().map(String::as_str)
    }

    /// The declared products and the resolved default selection.
    pub fn selection(&self) -> &ProductSelection {
        &self.selection
    }

    /// The selection error, when the default selection is ambiguous or the
    /// project declares products the model cannot resolve.
    pub fn selection_error(&self) -> Option<&SelectionError> {
        self.selection.error.as_ref()
    }

    /// Every configuration of `module`, in `(product, target)` order. Two
    /// products produce two entries; they are never merged.
    pub fn configs_of<'a, 'b>(
        &'a self,
        module: &'b str,
    ) -> impl Iterator<Item = &'a ModuleConfig> + 'b
    where
        'a: 'b,
    {
        self.graph.configs_of(module)
    }

    /// Every configuration the plan holds, in `(module, product)` order.
    pub fn configs(&self) -> impl Iterator<Item = &ModuleConfig> {
        self.graph.configs()
    }

    /// The served (default) configuration of `module`.
    pub fn active_config(&self, module: &str) -> Option<&ModuleConfig> {
        let id = self.active.get(module)?;
        self.graph.config(id)
    }

    /// The product-wide configuration of `module` for `product` (the one with
    /// no target), if the plan holds one.
    pub fn config_for(&self, module: &str, product: Option<&str>) -> Option<&ModuleConfig> {
        self.configs_of(module)
            .find(|config| config.product.as_deref() == product && config.target.is_none())
    }

    /// The configuration of `module` for one `(product, target)` pair.
    pub fn config_for_target(
        &self,
        module: &str,
        product: Option<&str>,
        target: &str,
    ) -> Option<&ModuleConfig> {
        self.configs_of(module).find(|config| {
            config.product.as_deref() == product && config.target.as_deref() == Some(target)
        })
    }

    /// Resolve a **requested** selection to one configuration of `module`.
    ///
    /// With no request the served configuration is the product plan's declared
    /// default (`products[0]`, no target). A requested product or target that
    /// the project does not declare for this module is an explicit
    /// [`SelectionError`] — never a silent fallback and never a union of
    /// configurations.
    pub fn for_selection(
        &self,
        module: &str,
        request: &SelectionRequest,
    ) -> Result<&ModuleConfig, SelectionError> {
        if let Some(build_mode) = request.build_mode.as_deref()
            && let Some(error) = self.unknown_build_mode(build_mode)
        {
            return Err(error);
        }
        let product = match request.product.as_deref() {
            Some(requested) if !self.selection.declared.iter().any(|name| name == requested) => {
                return Err(SelectionError::UnknownProduct {
                    requested: requested.to_string(),
                    declared: self.selection.declared.clone(),
                });
            }
            Some(requested) => Some(requested),
            None => self.selection.default.as_deref(),
        };
        let wide =
            self.config_for(module, product)
                .ok_or_else(|| SelectionError::UnconfiguredModule {
                    module: module.to_string(),
                })?;
        let Some(target) = request.target.as_deref() else {
            return Ok(wide);
        };
        self.config_for_target(module, product, target)
            .ok_or_else(|| SelectionError::UnknownTarget {
                module: module.to_string(),
                requested: target.to_string(),
                declared: wide.source_sets.clone(),
            })
    }

    /// The build-mode error when the request names a mode the project does not
    /// declare.
    ///
    /// A declared mode is accepted as a **no-op**: a build mode selects build
    /// options, never package resolution, so no configuration changes. An
    /// undeclared mode is the same explicit selection error the CLI raises
    /// before running, and the message lists the declared vocabulary
    /// ([`SelectionError::UnknownBuildMode`]).
    fn unknown_build_mode(&self, requested: &str) -> Option<SelectionError> {
        (!self.build_modes.iter().any(|mode| mode == requested)).then(|| {
            SelectionError::UnknownBuildMode {
                requested: requested.to_string(),
                declared: self.build_modes.clone(),
            }
        })
    }

    /// The direct declared edges of the served configuration of `module`.
    pub fn direct(&self, module: &str) -> &[DependencyEdge] {
        match self.active.get(module) {
            Some(id) => self.graph.direct(id),
            None => &[],
        }
    }

    /// The packages the served configuration of `module` can import.
    pub fn visible_packages(&self, module: &str) -> &BTreeSet<PackageEntityId> {
        static EMPTY: std::sync::OnceLock<BTreeSet<PackageEntityId>> = std::sync::OnceLock::new();
        match self.active.get(module) {
            Some(id) => self.graph.visible_packages(id),
            None => EMPTY.get_or_init(BTreeSet::new),
        }
    }

    /// The entity `name` resolves to for `module`, never another module's copy.
    pub fn resolve(&self, module: &str, name: &str) -> Option<&PackageEntityId> {
        self.packages.resolve(module, name)
    }

    /// Whether `name` is installed for some **other** module of this plan.
    ///
    /// An import of such a name from `module` is not a typo: the physical cache
    /// hit must not grant visibility, so the consumer reports an
    /// explicit dependency diagnostic instead of a bare "cannot resolve".
    pub fn installed_in_other_module(&self, module: &str, name: &str) -> bool {
        self.modules
            .keys()
            .any(|other| other != module && self.packages.resolve(other, name).is_some())
    }

    /// The packages the served configuration of `module` **declares** (its
    /// `oh-package.json5` `dependencies`/`devDependencies`, placed in this
    /// module's roots).
    ///
    /// This is the declared import surface the stricter layer filters by.
    /// It is deliberately not the same set as
    /// [`visible_packages`](Self::visible_packages): the fixed-toolchain oracle
    /// resolves an installed package that no manifest declares, so hapx's
    /// resolution keeps installation-keyed reach, and the declared set is the
    /// narrower answer a consumer that wants "declared only" asks for.
    pub fn declared_packages(&self, module: &str) -> BTreeSet<PackageEntityId> {
        self.direct(module)
            .iter()
            .filter_map(|edge| edge.into_package().cloned())
            .collect()
    }

    /// Whether `name` is a declared package of the served configuration of
    /// `module`.
    pub fn is_declared(&self, module: &str, name: &str) -> bool {
        self.direct(module)
            .iter()
            .any(|edge| edge.declared.kind == DependencyKind::Package && edge.declared.name == name)
    }

    /// One package's own declared edges (its package context).
    pub fn package_context(&self, entity: &PackageEntityId) -> &[DependencyEdge] {
        self.graph.package_context(entity)
    }

    /// The **declared** import surface of `module` (see [`DeclaredSurface`]).
    ///
    /// An empty default for an unknown module: a module the plan never saw has
    /// no declarations the plan can claim, and treating that as "declares
    /// nothing" is the fail-closed answer (the consumer falls back to the
    /// discovered model where it must, never to the installed set).
    pub fn declared_surface(&self, module: &str) -> DeclaredSurface {
        self.surfaces.get(module).cloned().unwrap_or_default()
    }

    /// The declared surface of `module` by reference (a query reads it without
    /// cloning the name set).
    pub fn surface_for(&self, module: &str) -> Option<&DeclaredSurface> {
        self.surfaces.get(module)
    }

    /// The declared names of one installed package's own context, when the
    /// plan observed it.
    pub fn package_declared(&self, entity: &PackageEntityId) -> Option<&BTreeSet<String>> {
        self.package_declared.get(entity)
    }

    /// The project-root `oh-package.json5` declared names, importable from
    /// every module (the reference offers them from every module).
    pub fn root_declared_names(&self) -> &BTreeSet<String> {
        &self.root_surface.names
    }

    /// Root declaration names and their successful-parse provenance, shared by
    /// import legality and all candidate-offer channels. An unknown manifest
    /// and a parsed empty manifest are different facts.
    pub fn root_surface(&self) -> &DeclaredSurface {
        &self.root_surface
    }

    /// The resolution/visibility context of one importing file.
    ///
    /// Module source -> that module's index and declared surface. A file inside
    /// an installed package -> the package's own nested index, the project-root
    /// hoisting namespace, and the package's own declared names. A detached
    /// project-level source (including src/test) -> the root install index and
    /// root manifest's declared set. A file outside the project -> the empty
    /// index and no declared set.
    pub fn import_context<'a>(
        &'a self,
        project: &'a ProjectModel,
        packages: &'a PackageSet,
        file: &Path,
    ) -> ImportContext<'a> {
        if let Some(module) = project.module_for_file(file) {
            let visibility = match self.surfaces.get(&module.name) {
                Some(surface) => ImportVisibility::Declared {
                    module: Some(module.name.as_str()),
                    names: &surface.names,
                },
                None => ImportVisibility::Unrestricted,
            };
            return ImportContext {
                case_sensitive_check: None,
                index: packages.resolution_index_for(project, file),
                visibility,
            };
        }
        if let Some(entity) = packages.package_for_file(file) {
            let visibility = match self.package_declared.get(entity) {
                Some(names) => ImportVisibility::Declared {
                    module: self.packages.module_of_entity(entity),
                    names,
                },
                // A context the plan did not observe (an undeclared package
                // nobody seeded): do not invent declarations for it.
                None => ImportVisibility::Unrestricted,
            };
            return ImportContext {
                case_sensitive_check: None,
                index: packages.resolution_index_for(project, file),
                visibility,
            };
        }
        ImportContext {
            case_sensitive_check: None,
            index: packages.resolution_index_for(project, file),
            visibility: if file.starts_with(&project.root) && self.root_surface.manifest_published {
                ImportVisibility::Declared {
                    module: None,
                    names: &self.root_surface.names,
                }
            } else {
                ImportVisibility::Unrestricted
            },
        }
    }

    /// The entity whose install directory contains `file`.
    pub fn package_for_file(&self, file: &Path) -> Option<&PackageEntityId> {
        self.packages.package_for_file(file)
    }

    /// Why the plan is not the whole truth; empty when it is.
    pub fn degraded(&self) -> &[String] {
        &self.degraded
    }

    /// Facts the plan could not claim, in module order.
    pub fn issues(&self) -> &[PlanIssue] {
        &self.issues
    }

    /// The **projection** of this plan onto the resource layer's dependency map
    ///
    /// It reads the served configuration's declared edges — the same facts the
    /// graph holds, not a second parse — and keeps the resource layer's
    /// historical shape: HSP edges before package edges, then name; an edge
    /// that placed nothing keeps `resource_root: None`. `optionalDependencies`
    /// is deliberately **not** projected, because the pre- resource map did
    /// not resolve optional edges and adding them here would change which
    /// resource roots are indexed without evidence.
    pub fn resource_dependencies(&self) -> ResourceDependencies {
        let mut by_module: BTreeMap<String, Vec<ResourceDependency>> = BTreeMap::new();
        for module in self.modules.keys() {
            let mut declared: Vec<ResourceDependency> = Vec::new();
            for edge in self.direct(module) {
                if edge.declared.category == DependencyCategory::Optional {
                    continue;
                }
                let (kind, name, root) = match &edge.target {
                    DependencyTarget::Module { name, root } => (
                        ResourceDependencyKind::Module,
                        name.clone(),
                        Some(crate::resources::discover::module_resource_root(root)),
                    ),
                    DependencyTarget::Package(entity) => (
                        ResourceDependencyKind::Package,
                        entity.name.clone(),
                        Some(crate::resources::discover::module_resource_root(
                            &entity.install_dir,
                        )),
                    ),
                    DependencyTarget::Unplaced => (
                        if edge.declared.kind == DependencyKind::Module {
                            ResourceDependencyKind::Module
                        } else {
                            ResourceDependencyKind::Package
                        },
                        edge.declared.name.clone(),
                        None,
                    ),
                };
                declared.push(ResourceDependency {
                    kind,
                    name,
                    resource_root: root,
                });
            }
            declared.sort_by(|left, right| {
                left.kind
                    .rank()
                    .cmp(&right.kind.rank())
                    .then_with(|| left.name.cmp(&right.name))
            });
            declared.dedup_by(|left, right| left.kind == right.kind && left.name == right.name);
            by_module.insert(module.clone(), declared);
        }
        ResourceDependencies::from_map(by_module)
    }
}

/// One manifest read through `view`: the frozen input when it holds the path,
/// the provider at a boundary view (the loader's budgeted view, a test's
/// recording provider). A query's frozen view answers `held_text` and never
/// falls through, so this adds no query-time IO.
fn read_text(view: &dyn InputView, path: &Path) -> Option<std::sync::Arc<str>> {
    view.held_text(path).or_else(|| view.text(path))
}

/// The retained facts of one module, read through `view`.
fn module_facts(
    module: &ModuleModel,
    view: &dyn InputView,
    issues: &mut Vec<PlanIssue>,
) -> ModuleDependencyFacts {
    let mut facts = ModuleDependencyFacts {
        module: module.name.clone(),
        root: module.root.clone(),
        ..ModuleDependencyFacts::default()
    };
    let package_path = module.root.join("oh-package.json5");
    let mut manifest_seen = false;
    if let Some(text) = read_text(view, &package_path) {
        facts.manifest_published = true;
        match manifest::parse_oh_package(&text, &package_path) {
            Ok(package) => {
                manifest_seen = true;
                facts.package_name =
                    Some(package.name.clone()).filter(|name| !name.trim().is_empty());
                facts.package_version =
                    Some(package.version.clone()).filter(|version| !version.trim().is_empty());
                facts.declared = package.declared;
            }
            Err(error) => issues.push(PlanIssue {
                module: Some(module.name.clone()),
                kind: PlanIssueKind::Manifest {
                    path: package_path.clone(),
                    reason: error.to_string(),
                },
            }),
        }
    }
    if !manifest_seen && !module.dependencies.is_empty() {
        // The discovered model already carries the merged dependency view (the
        // manifest was read at discovery). A snapshot whose load never
        // published the manifest — a closure-only load, a fixture, or a project
        // loaded before this phase existed — still states its declarations
        // there, and the category-less view is still an honest declaration: it
        // is the same fact, with the list it came from merged away. The
        // declarations are therefore *known* even though this load published
        // no manifest text.
        facts.manifest_published = true;
        facts.declared = module
            .dependencies
            .iter()
            .map(|(name, constraint)| {
                DeclaredDependency::package(
                    name.clone(),
                    constraint.clone(),
                    DependencyCategory::Dependency,
                    package_path.clone(),
                )
            })
            .collect();
    }
    let lock_path = module.root.join("oh_modules/.ohpm/lock.json5");
    if let Some(text) = read_text(view, &lock_path) {
        match manifest::parse_lock_json5(&text, &lock_path) {
            Ok(lock) => facts.lock = lock.packages,
            Err(error) => issues.push(PlanIssue {
                module: Some(module.name.clone()),
                kind: PlanIssueKind::Manifest {
                    path: lock_path,
                    reason: error.to_string(),
                },
            }),
        }
    }
    facts
}

/// The effective source sets of `module` under `product`, by ProductPlan's own
/// rule (one implementation, asked per product).
fn source_sets_for(
    module: &ModuleModel,
    entry: Option<&ModuleRef>,
    product: Option<&str>,
    view: &dyn InputView,
    limits: &ProductLimits,
    degraded: &mut Vec<String>,
) -> Vec<SourceSetFact> {
    let Some(entry) = entry else {
        return Vec::new();
    };
    product::module_source_sets(module, entry, product, view, limits, degraded)
}

/// The declared edges of one module: HSP edges first (project `srcPath`, then
/// `moduleName`), then package edges in manifest order.
fn direct_edges(
    project: &ProjectModel,
    view: &dyn InputView,
    module: &ModuleModel,
    facts: &ModuleDependencyFacts,
    packages: &PackageSet,
    profile_path: &Path,
    issues: &mut Vec<PlanIssue>,
) -> Vec<DependencyEdge> {
    let mut edges: Vec<DependencyEdge> = Vec::new();
    let module_manifest_path = crate::project::layout::module_manifest_path(&module.root);
    // The HSP edges are the shared resolver's, read through this view so a
    // loader-bound (provider) view and a frozen view agree; the plan must not
    // depend on the model's held-text-only convenience.
    let profile = read_text(view, profile_path)
        .and_then(|text| manifest::parse_build_profile(&text, profile_path).ok());
    let owner_manifest = read_text(view, &module_manifest_path)
        .and_then(|text| manifest::parse_module_json5(&text, &module_manifest_path).ok());
    let directories: Vec<hapx_project::dependencies::ModuleDirectory> = project
        .modules
        .iter()
        .map(|candidate| hapx_project::dependencies::ModuleDirectory {
            name: candidate.name.clone(),
            root: candidate.root.clone(),
        })
        .collect();
    let owner = hapx_project::dependencies::ModuleDirectory {
        name: module.name.clone(),
        root: module.root.clone(),
    };
    let module_edges = hapx_project::dependencies::module_dependencies(
        &project.root,
        &directories,
        &owner,
        profile.as_ref(),
        owner_manifest.as_ref(),
    );
    for edge in module_edges {
        let site_path = match edge.spelling {
            hapx_project::manifest::ModuleDependencySpelling::ProjectPath => {
                profile_path.to_path_buf()
            }
            hapx_project::manifest::ModuleDependencySpelling::ModuleName => {
                module_manifest_path.clone()
            }
        };
        let target = match &edge.root {
            Some(root) => DependencyTarget::Module {
                name: edge.name.clone(),
                root: root.clone(),
            },
            None => {
                issues.push(PlanIssue {
                    module: Some(module.name.clone()),
                    kind: PlanIssueKind::UnplacedModule {
                        name: edge.name.clone(),
                    },
                });
                DependencyTarget::Unplaced
            }
        };
        edges.push(DependencyEdge {
            declared: DeclaredDependency {
                // Quote the declaration, not the resolved identity.
                spelling: edge.spelling_text.clone(),
                name: edge.name,
                constraint: None,
                kind: DependencyKind::Module,
                category: DependencyCategory::Dependency,
                site: ManifestSite::new(site_path, Some("dependencies".to_string())),
                evidence: Evidence::Verified,
            },
            target,
        });
    }
    for declared in &facts.declared {
        let mut declared = declared.clone();
        if declared
            .constraint
            .as_deref()
            .is_some_and(|constraint| constraint.trim_start().starts_with("file:"))
        {
            // A `file:` sibling/alias edge: the reference resolves the
            // *installed* result, and its precedence is not settled, so the
            // fact is marked rather than claimed.
            declared = declared.unverified();
        }
        let declared = &declared;
        let target = match packages.resolve(&module.name, &declared.name) {
            Some(entity) => DependencyTarget::Package(entity.clone()),
            None => {
                issues.push(PlanIssue {
                    module: Some(module.name.clone()),
                    kind: PlanIssueKind::MissingPackage {
                        name: declared.name.clone(),
                    },
                });
                DependencyTarget::Unplaced
            }
        };
        edges.push(DependencyEdge {
            declared: declared.clone(),
            target,
        });
    }
    edges
}

/// Derive one module's declared surface from the frozen facts.
fn declared_surface_for(
    module: &str,
    facts: &ModuleDependencyFacts,
    root_declared: &BTreeSet<String>,
    packages: &PackageSet,
    graph: &DependencyGraph,
) -> DeclaredSurface {
    let mut names: BTreeSet<String> = facts
        .declared
        .iter()
        .map(|declared| declared.name.clone())
        .collect();
    // Lock-only names are declarations in the reference (`declsrc`: a package
    // declared only in `oh-package.json5`'s lock is offered), but a flat lock
    // also lists transitive packages. Subtract a lock-only name that is
    // reachable only through some visible package's own context: that is the
    // transitive case acceptance item 3 forbids offering.
    let mut contextual: BTreeSet<&str> = BTreeSet::new();
    for entity in graph.entities() {
        for edge in graph.package_context(entity) {
            contextual.insert(edge.declared.name.as_str());
            if let Some(target) = edge.into_package() {
                contextual.insert(target.name.as_str());
            }
        }
    }
    for name in facts.lock.keys() {
        if !names.contains(name) && !contextual.contains(name.as_str()) {
            names.insert(name.clone());
        }
    }
    let from_root: BTreeSet<String> = root_declared.iter().cloned().collect();
    names.extend(from_root.iter().cloned());
    let unresolved: BTreeSet<String> = names
        .iter()
        .filter(|name| {
            packages.resolve(module, name).is_none()
                && packages.project_index().resolve(name).is_none()
        })
        .cloned()
        .collect();
    DeclaredSurface {
        module: Some(module.to_string()),
        names,
        from_root,
        unresolved,
        manifest_published: facts.manifest_published,
    }
}

/// Each installed package's own declared edges, resolved in the package's own
/// roots first and then in the **project-root** roots (an ohpm-hoisted
/// dependency).
fn package_contexts(
    view: &dyn InputView,
    packages: &mut PackageSet,
    modules: &BTreeMap<String, ModuleDependencyFacts>,
    root_declared: &BTreeSet<String>,
    issues: &mut Vec<PlanIssue>,
    generation_facts: &mut ConfigFacts,
) -> BTreeMap<PackageEntityId, Vec<DependencyEdge>> {
    let mut contexts: BTreeMap<PackageEntityId, Vec<DependencyEdge>> = BTreeMap::new();
    let mut scanned: BTreeMap<PackageEntityId, Option<PackageIndex>> = BTreeMap::new();
    // Only a package **somebody declares** is a context root: an installed
    // package that no module and no project-root manifest names is not part of
    // any active configuration's dependency graph, and 's load plan must
    // not probe its manifest at all. A nested dependency
    // found in one context is enqueued and modelled as a first-class entity in
    // turn, so a depth-2 chain (top -> inner -> deeper) has contexts at every
    // level.
    let mut roots: BTreeSet<PackageEntityId> = BTreeSet::new();
    for (module, facts) in modules {
        for name in facts
            .declared
            .iter()
            .map(|declared| &declared.name)
            .chain(facts.lock.keys())
        {
            if let Some(entity) = packages.resolve(module, name) {
                roots.insert(entity.clone());
            }
        }
    }
    for name in root_declared {
        if let Some(dir) = packages.project_index().resolve(name) {
            roots.insert(nested_entity(name, dir, view));
        }
    }
    let mut queue: Vec<PackageEntityId> = roots.into_iter().collect();
    let mut visited: BTreeSet<PackageEntityId> = BTreeSet::new();
    while let Some(entity) = queue.pop() {
        if !visited.insert(entity.clone()) {
            continue;
        }
        let path = entity.install_dir.join("oh-package.json5");
        let Some(text) = read_text(view, &path) else {
            continue;
        };
        let package = match manifest::parse_oh_package(&text, &path) {
            Ok(package) => package,
            Err(error) => {
                issues.push(PlanIssue {
                    module: None,
                    kind: PlanIssueKind::Manifest {
                        path,
                        reason: error.to_string(),
                    },
                });
                continue;
            }
        };
        // The package's own nested roots. `PackageSet` already holds them for
        // the entities it scanned; a nested entity discovered here is scanned on
        // demand through the same view.
        let context_index = scanned
            .entry(entity.clone())
            .or_insert_with(|| {
                packages.context_index(&entity).cloned().or_else(|| {
                    let root = entity.install_dir.join("oh_modules");
                    (view.answer_dir(&root) != DirAnswer::Missing)
                        .then(|| PackageIndex::scan_from(view, std::slice::from_ref(&root)))
                })
            })
            .clone();
        let mut edges: Vec<DependencyEdge> = Vec::new();
        for declared in &package.declared {
            let nested = context_index
                .as_ref()
                .and_then(|index| index.resolve(&declared.name))
                .map(|dir| nested_entity(&declared.name, dir, view))
                // Hoisting falls back to the **project-root** install only:
                // the global ohpm namespace, never another module's copy.
                .or_else(|| {
                    packages
                        .project_index()
                        .resolve(&declared.name)
                        .map(|dir| nested_entity(&declared.name, dir, view))
                });
            let target = match nested {
                Some(nested) => {
                    // The nested entity is a file-ownership fact even when it
                    // has no nested roots of its own: a file
                    // inside it resolves in its context, not as a module file.
                    packages.register_context_entity(&nested);
                    if !visited.contains(&nested) {
                        queue.push(nested.clone());
                    }
                    DependencyTarget::Package(nested)
                }
                None => DependencyTarget::Unplaced,
            };
            generation_facts.push(
                "package-context",
                &format!(
                    "{}@{}:{}:{}",
                    entity.name,
                    entity.version.as_deref().unwrap_or(""),
                    declared.name,
                    declared.constraint.as_deref().unwrap_or("")
                ),
            );
            edges.push(DependencyEdge {
                declared: declared.clone(),
                target,
            });
        }
        contexts.insert(entity, edges);
    }
    contexts
}

/// The entity a nested package directory installs: its version from the
/// container spelling, else from its own `oh-package.json5`.
fn nested_entity(name: &str, dir: &Path, view: &dyn InputView) -> PackageEntityId {
    let version = hapx_project::package::version_in_path(dir, name).or_else(|| {
        let manifest_path = dir.join("oh-package.json5");
        read_text(view, &manifest_path)
            .and_then(|text| manifest::parse_oh_package(&text, &manifest_path).ok())
            .map(|package| package.version)
            .filter(|version| !version.trim().is_empty())
    });
    PackageEntityId::new(name, version, dir.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_db::{DirAnswer, DirListing};
    use crate::project::model::{ModuleModel, ProductModel};
    use crate::text::LanguageKind;
    use std::sync::Arc;

    const ROOT: &str = "/w/project";

    #[derive(Debug, Default)]
    struct View {
        texts: BTreeMap<PathBuf, Arc<str>>,
        dirs: BTreeMap<PathBuf, DirListing>,
    }

    impl View {
        fn with_text(mut self, path: &str, text: &str) -> View {
            self.texts.insert(PathBuf::from(path), Arc::from(text));
            self
        }

        fn with_dir(mut self, path: &str, dirs: &[&str]) -> View {
            // A provider listing names each child by its **absolute** path, so
            // the fixture does too (a relative child would make every entry's
            // install directory relative, which no real view produces).
            let root = PathBuf::from(path);
            self.dirs.insert(
                root.clone(),
                DirListing::new(
                    Vec::new(),
                    dirs.iter().map(|name| root.join(name)).collect(),
                    Vec::new(),
                ),
            );
            self
        }
    }

    impl InputView for View {
        fn dir(&self, dir: &Path) -> Option<DirListing> {
            self.dirs.get(dir).cloned()
        }

        fn answer_dir(&self, dir: &Path) -> DirAnswer {
            match self.dirs.get(dir) {
                Some(listing) => DirAnswer::Listed(listing.clone()),
                None => DirAnswer::Missing,
            }
        }

        fn text(&self, file: &Path) -> Option<Arc<str>> {
            self.texts.get(file).cloned()
        }

        fn held_text(&self, file: &Path) -> Option<Arc<str>> {
            self.texts.get(file).cloned()
        }
    }

    fn module(name: &str) -> ModuleModel {
        ModuleModel {
            name: name.to_string(),
            root: PathBuf::from(ROOT).join(name),
            source_root: PathBuf::from(ROOT).join(name).join("src/main/ets"),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }
    }

    fn project(modules: &[&str], products: &[&str]) -> ProjectModel {
        ProjectModel {
            effective: Default::default(),
            root: PathBuf::from(ROOT),
            workspace_uri: format!("file://{ROOT}"),
            modules: modules.iter().map(|name| module(name)).collect(),
            products: products
                .iter()
                .map(|name| ProductModel {
                    name: (*name).to_string(),
                    modules: modules.iter().map(|name| (*name).to_string()).collect(),
                })
                .collect(),
            sdk: Default::default(),
            issues: Vec::new(),
            config_digest: "test".into(),
        }
    }

    const PROFILE: &str = r#"{
        modules: [
            { name: "a", srcPath: "./a", targets: [ { name: "default", applyToProducts: ["default"] }, { name: "phone", applyToProducts: ["default"] } ] },
            { name: "b", srcPath: "./b", targets: [ { name: "default", applyToProducts: ["default"] } ] }
        ],
        products: [ { name: "default" }, { name: "tablet" } ]
    }"#;

    fn two_versions() -> View {
        View::default()
            .with_text(&format!("{ROOT}/build-profile.json5"), PROFILE)
            .with_dir(&format!("{ROOT}/a/src/default/resources"), &[])
            .with_dir(&format!("{ROOT}/a/src/phone/resources"), &[])
            .with_dir(&format!("{ROOT}/b/src/default/resources"), &[])
            .with_text(
                &format!("{ROOT}/a/oh-package.json5"),
                r#"{ name: "@app/a", version: "1.0.0", dependencies: { dayjs: "^1.11.11" } }"#,
            )
            .with_text(
                &format!("{ROOT}/b/oh-package.json5"),
                r#"{ name: "@app/b", version: "1.0.0", dependencies: { dayjs: "^1.11.11" } }"#,
            )
            .with_text(
                &format!("{ROOT}/a/oh_modules/.ohpm/lock.json5"),
                r#"{ packages: { dayjs: { version: "1.11.13" } } }"#,
            )
            .with_dir(&format!("{ROOT}/a/oh_modules"), &["dayjs"])
            .with_dir(&format!("{ROOT}/b/oh_modules"), &["dayjs"])
            .with_dir(&format!("{ROOT}/oh_modules"), &[])
            .with_text(
                &format!("{ROOT}/a/oh_modules/dayjs/oh-package.json5"),
                r#"{ name: "dayjs", version: "1.11.13", types: "index.d.ts" }"#,
            )
            .with_text(
                &format!("{ROOT}/b/oh_modules/dayjs/oh-package.json5"),
                r#"{ name: "dayjs", version: "1.11.11", types: "index.d.ts" }"#,
            )
    }

    #[test]
    fn each_module_resolves_its_own_installed_version() {
        let project = project(&["a", "b"], &["default", "tablet"]);
        let plan = DependencyPlan::of(&project, &two_versions());
        let a = plan.resolve("a", "dayjs").expect("a's dayjs");
        let b = plan.resolve("b", "dayjs").expect("b's dayjs");
        assert_eq!(a.version.as_deref(), Some("1.11.13"));
        assert_eq!(b.version.as_deref(), Some("1.11.11"));
        assert_ne!(a, b);
        assert_eq!(plan.selection().selected(), Some("default"));
        assert_eq!(plan.selection_error(), None);
    }

    #[test]
    fn one_configuration_per_product_and_target_and_no_union() {
        let project = project(&["a", "b"], &["default", "tablet"]);
        let plan = DependencyPlan::of(&project, &two_versions());
        let configs: Vec<(Option<&str>, Option<&str>)> = plan
            .configs_of("a")
            .map(|config| (config.product.as_deref(), config.target.as_deref()))
            .collect();
        assert_eq!(
            configs,
            vec![
                (Some("default"), None),
                (Some("default"), Some("default")),
                (Some("default"), Some("phone")),
                (Some("tablet"), None),
            ],
            "one product-wide config per product and one per activated target"
        );
        let default = plan
            .config_for("a", Some("default"))
            .expect("default config");
        let tablet = plan.config_for("a", Some("tablet")).expect("tablet config");
        assert_ne!(default.id, tablet.id);
        assert_eq!(
            plan.active_config("a").map(|config| config.id.clone()),
            Some(default.id.clone()),
            "the served config is the declared default product, product-wide"
        );
        // `default` selects `default` + `phone`; `tablet` selects none of a's
        // targets (`applyToProducts` binds `default` and `phone` to `default`).
        assert_eq!(default.source_sets, vec!["default", "phone"]);
        assert!(tablet.source_sets.is_empty());

        // The target dimension is a real configuration with its own identity.
        let phone = plan
            .config_for_target("a", Some("default"), "phone")
            .expect("phone config");
        assert_eq!(phone.source_sets, vec!["phone"]);
        assert_eq!(phone.target.as_deref(), Some("phone"));
        assert_ne!(phone.id, default.id);
        // No union: the phone config sees the same dependency facts but its
        // source set is exactly its own target's.
        assert_eq!(
            plan.graph().visible_packages(&phone.id),
            plan.graph().visible_packages(&default.id)
        );

        // A request selects exactly one configuration, and an unsatisfiable one
        // is an explicit error.
        let request = SelectionRequest {
            target: Some("phone".into()),
            ..SelectionRequest::default()
        };
        assert_eq!(
            plan.for_selection("a", &request)
                .expect("a phone request")
                .id,
            phone.id
        );
        let unknown_target = SelectionRequest {
            target: Some("watch".into()),
            ..SelectionRequest::default()
        };
        assert!(matches!(
            plan.for_selection("a", &unknown_target),
            Err(SelectionError::UnknownTarget { .. })
        ));
        let unknown_product = SelectionRequest {
            product: Some("watch".into()),
            ..SelectionRequest::default()
        };
        assert!(matches!(
            plan.for_selection("a", &unknown_product),
            Err(SelectionError::UnknownProduct { .. })
        ));
        let unknown_mode = SelectionRequest {
            build_mode: Some("release".into()),
            ..SelectionRequest::default()
        };
        assert!(matches!(
            plan.for_selection("a", &unknown_mode),
            Err(SelectionError::UnknownBuildMode { .. })
        ));
        assert_eq!(
            plan.for_selection("a", &SelectionRequest::default())
                .expect("the default request")
                .id,
            default.id
        );
    }

    #[test]
    fn a_declared_build_mode_is_a_no_op_and_an_undeclared_one_names_the_vocabulary() {
        let mut project = project(&["a", "b"], &["default"]);
        project.effective.build_modes = vec!["release".to_owned()];
        let plan = DependencyPlan::of(&project, &two_versions());

        let request = SelectionRequest {
            build_mode: Some("release".into()),
            ..SelectionRequest::default()
        };
        let selected = plan
            .for_selection("a", &request)
            .expect("a declared build mode is accepted");
        let served = plan.active_config("a").expect("the served configuration");
        assert_eq!(
            selected.id, served.id,
            "a build mode selects build options, never dependency facts"
        );

        let unknown = SelectionRequest {
            build_mode: Some("bench".into()),
            ..SelectionRequest::default()
        };
        let error = plan
            .for_selection("a", &unknown)
            .expect_err("an undeclared mode is an explicit error");
        assert!(matches!(error, SelectionError::UnknownBuildMode { .. }));
        let message = error.message();
        assert!(
            message.contains("declared build modes: release"),
            "the error names the vocabulary: {message}"
        );
        assert!(
            message.contains("no-op"),
            "the error states why a declared mode is valid: {message}"
        );
    }

    #[test]
    fn the_generation_moves_when_a_declaration_or_the_install_layout_moves() {
        let project = project(&["a", "b"], &["default"]);
        let one = DependencyPlan::of(&project, &two_versions());
        let same = DependencyPlan::of(&project, &two_versions());
        assert_eq!(one.generation(), same.generation());

        let moved = two_versions().with_text(
            &format!("{ROOT}/a/oh-package.json5"),
            r#"{ name: "@app/a", version: "1.0.0", dependencies: { dayjs: "^1.11.12" } }"#,
        );
        let two = DependencyPlan::of(&project, &moved);
        assert_ne!(one.generation(), two.generation());
        assert_ne!(
            one.active_config("a").map(|config| config.id.clone()),
            two.active_config("a").map(|config| config.id.clone())
        );
    }

    #[test]
    fn a_package_context_resolves_the_packages_own_dependencies() {
        let view = two_versions()
            .with_text(
                &format!("{ROOT}/a/oh_modules/dayjs/oh-package.json5"),
                r#"{ name: "dayjs", version: "1.11.13", types: "index.d.ts", dependencies: { inner: "2.0.0" } }"#,
            )
            .with_dir(&format!("{ROOT}/a/oh_modules/dayjs/oh_modules"), &["inner"])
            .with_text(
                &format!("{ROOT}/a/oh_modules/dayjs/oh_modules/inner/oh-package.json5"),
                r#"{ name: "inner", version: "2.0.0" }"#,
            );
        let project = project(&["a", "b"], &["default"]);
        let plan = DependencyPlan::of(&project, &view);
        let dayjs = plan.resolve("a", "dayjs").expect("dayjs");
        let context = plan.package_context(dayjs);
        assert_eq!(context.len(), 1);
        assert_eq!(context[0].declared.name, "inner");
        assert!(matches!(
            context[0].target,
            DependencyTarget::Package(ref entity) if entity.install_dir.ends_with("inner")
        ));
        // The transitive entity is not a direct candidate for the module.
        assert!(
            plan.visible_packages("a")
                .iter()
                .all(|entity| entity.name != "inner")
        );
    }

    #[test]
    fn an_uninstalled_declaration_is_an_unplaced_edge_with_an_issue() {
        let view = two_versions()
            .with_text(
                &format!("{ROOT}/b/oh-package.json5"),
                r#"{ name: "@app/b", version: "1.0.0", dependencies: { dayjs: "^1.11.11", missing: "1.0.0" } }"#,
            );
        let project = project(&["a", "b"], &["default"]);
        let plan = DependencyPlan::of(&project, &view);
        let missing = plan
            .direct("b")
            .iter()
            .find(|edge| edge.declared.name == "missing")
            .expect("the declaration stays an edge");
        assert_eq!(missing.target, DependencyTarget::Unplaced);
        assert!(plan.issues().iter().any(|issue| matches!(
            &issue.kind,
            PlanIssueKind::MissingPackage { name } if name == "missing"
        )));
    }

    #[test]
    fn the_resource_projection_keeps_the_resource_layer_shape() {
        let project = project(&["a", "b"], &["default"]);
        let plan = DependencyPlan::of(&project, &two_versions());
        let resources = plan.resource_dependencies();
        let a = resources.of_module("a");
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].kind, ResourceDependencyKind::Package);
        assert_eq!(a[0].name, "dayjs");
        assert_eq!(
            a[0].resource_root.as_deref(),
            Some(Path::new(
                "/w/project/a/oh_modules/dayjs/src/main/resources"
            ))
        );
    }

    #[test]
    fn a_duplicate_product_declaration_is_an_ambiguity_issue() {
        let view = two_versions().with_text(
            &format!("{ROOT}/build-profile.json5"),
            r#"{
                modules: [ { name: "a", srcPath: "./a" }, { name: "b", srcPath: "./b" } ],
                products: [ { name: "default" }, { name: "default" } ]
            }"#,
        );
        let project = project(&["a", "b"], &["default"]);
        let plan = DependencyPlan::of(&project, &view);
        assert!(matches!(
            plan.selection_error(),
            Some(SelectionError::AmbiguousProduct { .. })
        ));
        assert!(
            plan.active_config("a").is_none(),
            "an ambiguous selection claims no served config"
        );
        assert_eq!(
            plan.configs_of("a").count(),
            1,
            "one config per distinct product spelling, never two for one name"
        );
    }
}
