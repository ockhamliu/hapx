//! The `hapx metadata` document: public DTO, module selection and ordering.
//!
//! This module owns the **contract** of the command's JSON document and every
//! rule that can be decided without touching the filesystem:
//!
//! * the [`Metadata`] shape and its nested records ([`ModuleEntry`],
//!   [`Package`], [`Product`], …);
//! * [`select`] — the `--modules` grammar (comma-separated, repeatable,
//!   `module@target`) and the directory inference used when it is absent;
//! * [`Metadata::finish`] — deterministic ordering plus the cross-reference
//!   validation that makes "every reference closes" a checked property rather
//!   than a promise, including the graph's `pkg → packages[].id` closure and an
//!   honest `complete` flag;
//! * [`Resolve`] and its nested records — the public offline dependency-graph
//!   contract; the pure projection lives in [`graph`];
//! * [`package_id`] and [`declared_alias`] — the two projections that are easy
//!   to get subtly different in a consumer, kept here once.
//!
//! The filesystem projection lives in `project::metadata`; the command layer in
//! `commands::metadata` only orchestrates discovery → projection → output. The
//! document is built completely before anything is written, so a failure never
//! leaves partial JSON on stdout.
//!
//! # Paths
//!
//! Every path field is absolute. `workspace_root` is the canonical project
//! root; module roots and manifests are the lexical (not symlink-resolved)
//! projection of that root and the project's declared `srcPath`, which is how
//! the rest of the repository confines manifest input. Consumers must treat
//! them as opaque strings: a project move changes them.
//!
//! # Identity
//!
//! [`package_id`] is an opaque reference derived from the package's manifest
//! path: deterministic for one project/path/config and explicitly **not** stable
//! across a move. `workspace_members` holds those IDs; `modules` and `products`
//! refer to modules by `name`, the one stable project-local identity the manifest
//! declares.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::{Result, bail, ensure};
use hapx_project::dependency::DependencyCategory;
use serde::{Deserialize, Serialize};

pub(crate) mod graph;

/// The complete `hapx metadata` document.
///
/// `resolve` is `null` only when the caller asked for the dependency-free
/// document (`--no-deps`), which is the phase-1 shape. The default run fills it
/// with the offline local dependency graph.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Metadata {
    /// Canonical absolute project root the discovery stopped at.
    pub workspace_root: String,
    /// Absolute path of the `build-profile.json5` the document was projected
    /// from. It is an output fact only: `hapx metadata` has no
    /// `--manifest-path` input.
    pub manifest_path: String,
    /// The effective module selection, in name/target order.
    pub selected_modules: Vec<SelectedModule>,
    /// Public application fields, or `null` when `AppScope/app.json5` is
    /// absent. Signing material is never projected.
    pub application: Option<Application>,
    /// Every product the project declares (project context, not selection).
    pub products: Vec<Product>,
    /// The selected modules only.
    pub modules: Vec<ModuleEntry>,
    /// The workspace root package, the selected modules' packages and — in the
    /// default (dependency-graph) mode — every verifiable package reachable
    /// from the graph roots. `--no-deps` reports only the first two groups.
    /// Modules without `oh-package.json5` contribute no package; no name or
    /// version is invented for them.
    pub packages: Vec<Package>,
    /// Package IDs of the local workspace packages (`packages[].id`). Installed
    /// `oh_modules` packages are not workspace members.
    pub workspace_members: Vec<String>,
    /// `null` for `--no-deps`; the offline local dependency graph otherwise.
    pub resolve: Option<Resolve>,
    /// Non-fatal observations about optional files, sorted by path/message.
    pub diagnostics: Vec<Diagnostic>,
}

/// One effective module selection.
///
/// `target: null` means "every target this module declares", not "the default
/// target": the document never guesses a target.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct SelectedModule {
    pub name: String,
    pub target: Option<String>,
}

/// Public `AppScope/app.json5` fields. Optional fields that the manifest omits
/// are `null`, never defaulted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Application {
    pub bundle_name: Option<String>,
    pub version_name: Option<String>,
    pub version_code: Option<u32>,
}

/// One product the project declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Product {
    pub name: String,
    /// The product's declared `modules`, projected to the current selection.
    pub modules: Vec<String>,
    /// The SDK versions this product declaration names.
    pub sdk: SdkDeclaration,
}

/// The SDK declaration of one product. An absent field is `null`; the document
/// reports declared values only and never an installed SDK state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SdkDeclaration {
    pub compile: Option<String>,
    pub compatible: Option<String>,
    pub target: Option<String>,
}

/// One selected module.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModuleEntry {
    pub name: String,
    /// Absolute module directory (`workspace_root` joined with the declared
    /// `srcPath`, confined to the workspace).
    pub root: String,
    /// Absolute `<root>/build-profile.json5`, or `null` when the module does
    /// not declare one.
    pub build_profile_path: Option<String>,
    /// Absolute `<root>/src/main/module.json5`, or `null` when absent.
    pub manifest_path: Option<String>,
    /// The module manifest's declared `module.type` (e.g. `entry`, `har`), or
    /// `null` when the manifest does not declare one. Unknown kinds are
    /// reported as written rather than rejected.
    pub kind: Option<String>,
    /// Absolute source-set roots that exist on disk: `src/main` and one per
    /// declared target whose `src/<target>` directory exists.
    pub source_roots: Vec<String>,
    /// The targets this module declares, in name order. When the selection
    /// named targets for this module, only those are listed.
    pub targets: Vec<Target>,
}

/// One target declaration.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Target {
    pub name: String,
    /// The declared `applyToProducts`, exactly as declared: `null` when the
    /// manifest said nothing (which a build reads as the `default` product),
    /// `[]` when it bound the target to nothing. Never rewritten.
    pub apply_to_products: Option<Vec<String>>,
}

/// One local workspace package.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Package {
    /// Opaque reference; see [`package_id`].
    pub id: String,
    /// The declared `name`, or `null` when the manifest omits it.
    ///
    /// DevEco's own project-root `oh-package.json5` normally declares no
    /// `name` (only `modelVersion`/`description`/dependency lists), so the
    /// document must not invent one. A module package normally declares one,
    /// but the metadata contract reports declarations, not requirements.
    pub name: Option<String>,
    pub version: Option<String>,
    /// Absolute `oh-package.json5` path. For an installed package this is the
    /// canonical path, which can leave the lexical `oh_modules` directory when
    /// the installed entry is a symlink to a local `file:` package.
    pub manifest_path: String,
    pub source: PackageSource,
    /// Declared dependencies, sorted by name/kind; never resolved versions.
    pub dependencies: Vec<Dependency>,
}

/// Where a package comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PackageSource {
    /// The project-root `oh-package.json5`.
    Root,
    /// A project module's `oh-package.json5`, selected or reachable through
    /// the local dependency graph.
    Module,
    /// A package reached through an `oh_modules` entry. The entry may link to
    /// a local `file:` package elsewhere inside the workspace.
    Installed,
}

/// One declared dependency of a workspace package.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Dependency {
    /// The manifest key (the name the project imports).
    pub name: String,
    /// The target package of an `npm:`-prefixed alias declaration, else
    /// `null`. The constraint keeps the alias form verbatim.
    pub alias: Option<String>,
    /// The raw constraint exactly as declared (`^1.0.0`, `file:...`, an
    /// `npm:` alias form, …), or `null` when the declaration carries none.
    pub constraint: Option<String>,
    pub kind: DependencyKind,
    /// Absolute path of the manifest that declared the dependency.
    pub manifest_path: String,
}

/// Which `oh-package.json5` list declared a dependency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DependencyKind {
    Normal,
    Dev,
    Optional,
    Unknown,
}

impl DependencyKind {
    pub fn from_category(category: DependencyCategory) -> Self {
        match category {
            DependencyCategory::Dependency => Self::Normal,
            DependencyCategory::DevDependency => Self::Dev,
            DependencyCategory::Optional => Self::Optional,
            DependencyCategory::Unknown => Self::Unknown,
        }
    }
}

/// A non-fatal observation about the projected project.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Diagnostic {
    pub severity: Severity,
    pub message: String,
    /// Absolute path the observation is about, when it has one.
    pub path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Info,
    Warning,
}

impl Diagnostic {
    pub fn warning(message: impl Into<String>, path: Option<String>) -> Self {
        Self {
            severity: Severity::Warning,
            message: message.into(),
            path,
        }
    }
}

/// The offline local dependency graph.
///
/// It is a **projection of evidence**, not a resolver: every node exists
/// because a local manifest, an installed package directory or a naming project
/// module proved it. `complete` is `true` only when every reachable declaration
/// resolved to that evidence and no conflict was observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolve {
    /// Participating nodes, sorted by `id`. A node exists for the project-root
    /// package when it participates (always under the whole-project default),
    /// every reachable local module (whether or not it has a package manifest)
    /// and every reachable installed package.
    pub nodes: Vec<ResolveNode>,
    /// Node IDs the selection starts from: the selected modules' nodes, plus
    /// the root package's node when the whole project is selected.
    pub roots: Vec<String>,
    /// `true` only when every edge resolved and no error issue was recorded.
    pub complete: bool,
    /// Stable, sorted explanations for missing/unsupported/conflicting
    /// evidence. Never empty when `complete` is `false`.
    pub issues: Vec<ResolveIssue>,
}

/// One graph node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveNode {
    /// Opaque node reference: a package ID for a package node, or the reserved
    /// `module://<name>` form for a module without an `oh-package.json5`.
    pub id: String,
    pub kind: NodeKind,
    /// The package's declared `name` (or the module name for a package-less
    /// module), `null` only when the root package manifest declares none.
    pub name: Option<String>,
    /// The package's declared `version`, never one guessed from a directory.
    pub version: Option<String>,
    /// Edges declared by this node, sorted.
    pub deps: Vec<ResolveEdge>,
}

/// What a node's identity is backed by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeKind {
    /// The project-root `oh-package.json5`.
    Root,
    /// A project module. Its `id` is a package ID when the module has an
    /// `oh-package.json5`, else `module://<name>`.
    Module,
    /// An installed `oh_modules` package.
    Installed,
}

/// One declared dependency edge of a node.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ResolveEdge {
    /// The declaration key: the manifest key for a package edge, the resolved
    /// project module name for a module edge.
    pub name: String,
    /// The target of an `npm:` alias declaration, else `null`.
    pub alias: Option<String>,
    /// Which list declared the edge.
    pub kind: ResolveEdgeKind,
    /// The raw requirement exactly as declared (`^1.11.11`, `file:../lib`, the
    /// `srcPath`/`moduleName` spelling for a module edge), or `null`.
    pub req: Option<String>,
    /// The proven target package ID, or `null` when no package was proven.
    ///
    /// A non-null value always names a `packages[].id`. A resolved edge to a
    /// module without an `oh-package.json5` therefore has `pkg: null`: no
    /// package identity is invented for it.
    pub pkg: Option<String>,
    pub status: EdgeStatus,
    /// Where the declaration was written.
    pub source: EdgeSource,
}

/// Which declaration list an edge came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveEdgeKind {
    Normal,
    Dev,
    Optional,
    /// A project module (HSP/HAR) dependency.
    Module,
    Unknown,
}

/// How far an edge's target was proven.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeStatus {
    /// A local module or an installed package with manifest evidence.
    Resolved,
    /// No installed copy and no local module could be proven.
    Missing,
    /// Evidence exists but its format is not supported (e.g. an unknown lock or
    /// a package directory without a manifest).
    Unsupported,
    /// Two pieces of evidence disagree; none is arbitrarily preferred.
    Conflict,
}

/// The declaration site of one edge.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct EdgeSource {
    /// Absolute manifest that declared the edge.
    pub path: String,
    /// The field that carried it (`dependencies`, `devDependencies`,
    /// `module.json5` `dependencies`, …).
    pub field: String,
}

/// One reason the graph is incomplete or worth qualifying.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct ResolveIssue {
    /// Stable machine-readable code (consumers may add new codes).
    pub code: String,
    pub severity: ResolveIssueSeverity,
    pub message: String,
    /// Absolute path the issue is about, when it has one.
    pub path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolveIssueSeverity {
    /// Breaks `complete`.
    Error,
    /// Reported, but does not by itself break `complete`.
    Warning,
}

impl ResolveIssue {
    pub fn error(
        code: impl Into<String>,
        message: impl Into<String>,
        path: Option<String>,
    ) -> Self {
        Self {
            code: code.into(),
            severity: ResolveIssueSeverity::Error,
            message: message.into(),
            path,
        }
    }

    pub fn warning(
        code: impl Into<String>,
        message: impl Into<String>,
        path: Option<String>,
    ) -> Self {
        Self {
            code: code.into(),
            severity: ResolveIssueSeverity::Warning,
            message: message.into(),
            path,
        }
    }
}

/// One module as selection needs to see it: its declared name, its confined
/// root and the targets it declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleCandidate {
    pub name: String,
    pub root: PathBuf,
    pub targets: Vec<String>,
}

/// The effective `--modules` selection.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Selection {
    pub selected_modules: Vec<SelectedModule>,
    /// Per selected module: `None` = every declared target, `Some(names)` =
    /// only those targets.
    pub targets: BTreeMap<String, Option<Vec<String>>>,
    /// `true` only for the implicit project-wide default: no `--modules` and a
    /// working directory outside every module. Naming every module explicitly is
    /// still a module selection, so the root package never silently becomes a
    /// graph root.
    pub whole_project: bool,
}

impl Selection {
    /// The explicit target restriction for `name`, if the selection named one.
    pub fn target_restriction(&self, name: &str) -> Option<&[String]> {
        self.targets.get(name).and_then(Option::as_deref)
    }

    /// Selected module names in sorted order.
    pub fn names(&self) -> Vec<&str> {
        self.targets.keys().map(String::as_str).collect()
    }
}

/// Resolve the effective module selection.
///
/// * an explicit `--modules` value always wins; every item must name an
///   existing module (and an existing target, when it says `@target`);
/// * otherwise a directory inside one module selects that module;
/// * otherwise the project root selects every module (which may be none).
///
/// Items are de-duplicated. A target-less occurrence of a module dominates a
/// target-qualified one: selecting `entry` describes all of `entry`'s targets,
/// so `entry,entry@default` is the same as `entry`.
///
/// [`Selection::whole_project`] is `true` only for the project-wide default
/// (no `--modules`, working directory outside every module). It is what lets
/// the graph distinguish "the root package is a root" from "the root package
/// is declaration/resolution context".
pub fn select(
    candidates: &[ModuleCandidate],
    requested: &[String],
    from: &Path,
) -> Result<Selection> {
    let mut by_name: BTreeMap<&str, &ModuleCandidate> = BTreeMap::new();
    for candidate in candidates {
        if by_name.insert(&candidate.name, candidate).is_some() {
            bail!(
                "duplicate module name '{}' in the project build profile",
                candidate.name
            );
        }
    }

    let mut targets: BTreeMap<String, Option<BTreeSet<String>>> = BTreeMap::new();
    let mut whole_project = false;
    if requested.is_empty() {
        let inferred = candidates
            .iter()
            .filter(|candidate| from.starts_with(&candidate.root))
            .max_by_key(|candidate| candidate.root.components().count());
        match inferred {
            Some(module) => {
                targets.insert(module.name.clone(), None);
            }
            None => {
                whole_project = true;
                for candidate in &by_name {
                    targets.insert(candidate.0.to_string(), None);
                }
            }
        }
    } else {
        for item in requested.iter().flat_map(|value| value.split(',')) {
            let item = item.trim();
            ensure!(
                !item.is_empty(),
                "empty module selection item; --modules takes module or module@target"
            );
            let (name, target) = item
                .split_once('@')
                .map_or((item, None), |(name, target)| (name, Some(target)));
            ensure!(!name.is_empty(), "empty module name in selection '{item}'");
            if let Some(target) = target {
                ensure!(!target.is_empty(), "empty target in selection '{item}'");
            }
            let module = by_name.get(name).copied().ok_or_else(|| {
                anyhow::anyhow!("module '{name}' was not found in the project build profile")
            })?;
            if let Some(target) = target {
                ensure!(
                    module.targets.iter().any(|declared| declared == target),
                    "target '{target}' was not found in module '{name}'"
                );
            }
            match target {
                None => {
                    // A target-less item dominates: describe every target.
                    targets.insert(module.name.clone(), None);
                }
                Some(target) => {
                    targets
                        .entry(module.name.clone())
                        .and_modify(|slot| {
                            if let Some(declared) = slot {
                                declared.insert(target.to_owned());
                            }
                        })
                        .or_insert_with(|| Some(BTreeSet::from([target.to_owned()])));
                }
            }
        }
    }

    let mut selection = Selection {
        whole_project,
        ..Selection::default()
    };
    for (name, declared_targets) in targets {
        match &declared_targets {
            None => selection.selected_modules.push(SelectedModule {
                name: name.clone(),
                target: None,
            }),
            Some(targets) => {
                for target in targets {
                    selection.selected_modules.push(SelectedModule {
                        name: name.clone(),
                        target: Some(target.clone()),
                    });
                }
            }
        }
        selection
            .targets
            .insert(name, declared_targets.map(|set| set.into_iter().collect()));
    }
    selection
        .selected_modules
        .sort_by(|left, right| (&left.name, &left.target).cmp(&(&right.name, &right.target)));
    Ok(selection)
}

/// Sort every array into the document's defined order and validate it.
///
/// `project_module_roots` is the set of **every** project module directory,
/// selected or not: the default graph may include a reachable unselected module
/// package, while a package that names no project module at all is still a
/// projection bug.
///
/// `installed_package_roots` is the set of canonical directories the graph
/// loader proved through `oh_modules` entries. It is separate from
/// `project_module_roots` because a local `file:` package can be linked from
/// `oh_modules` to any directory inside the workspace.
pub fn finish(
    mut metadata: Metadata,
    project_module_roots: &BTreeSet<PathBuf>,
    installed_package_roots: &BTreeSet<PathBuf>,
) -> Result<Metadata> {
    metadata.sort();
    metadata.validate(project_module_roots, installed_package_roots)?;
    Ok(metadata)
}

impl Metadata {
    /// Put every array into its defined order and remove duplicates that a
    /// projection may legitimately observe (a product naming one module twice,
    /// a repeated `applyToProducts` entry, a repeated source root).
    fn sort(&mut self) {
        self.selected_modules
            .sort_by(|left, right| (&left.name, &left.target).cmp(&(&right.name, &right.target)));
        self.selected_modules.dedup();

        self.products
            .sort_by(|left, right| left.name.cmp(&right.name));
        for product in &mut self.products {
            product.modules.sort();
            product.modules.dedup();
        }

        self.modules
            .sort_by(|left, right| left.name.cmp(&right.name));
        for module in &mut self.modules {
            module.source_roots.sort();
            module.source_roots.dedup();
            module
                .targets
                .sort_by(|left, right| left.name.cmp(&right.name));
            for target in &mut module.targets {
                if let Some(products) = &mut target.apply_to_products {
                    products.sort();
                    products.dedup();
                }
            }
        }

        self.packages.sort_by(|left, right| left.id.cmp(&right.id));
        for package in &mut self.packages {
            package.dependencies.sort_by(|left, right| {
                (
                    left.name.as_str(),
                    left.kind,
                    left.constraint.as_deref(),
                    left.manifest_path.as_str(),
                )
                    .cmp(&(
                        right.name.as_str(),
                        right.kind,
                        right.constraint.as_deref(),
                        right.manifest_path.as_str(),
                    ))
            });
            package.dependencies.dedup();
        }

        self.workspace_members.sort();
        self.workspace_members.dedup();

        if let Some(resolve) = &mut self.resolve {
            resolve.nodes.sort_by(|left, right| left.id.cmp(&right.id));
            for node in &mut resolve.nodes {
                node.deps.sort();
            }
            resolve.roots.sort();
            resolve.roots.dedup();
            resolve.issues.sort();
            resolve.issues.dedup();
        }

        self.diagnostics.sort();
        self.diagnostics.dedup();
    }

    /// Check that every reference in the document closes.
    ///
    /// A projection that fails here has a bug, not a malformed project: the
    /// filesystem layer is responsible for turning bad input into a
    /// `UsageError`, so these assertions are intentionally strict.
    fn validate(
        &self,
        project_module_roots: &BTreeSet<PathBuf>,
        installed_package_roots: &BTreeSet<PathBuf>,
    ) -> Result<()> {
        let root = Path::new(&self.workspace_root);
        ensure!(root.is_absolute(), "workspace_root must be absolute");
        ensure!(
            Path::new(&self.manifest_path).starts_with(root),
            "manifest_path must stay inside workspace_root"
        );

        let module_names: BTreeSet<&str> = self
            .modules
            .iter()
            .map(|module| module.name.as_str())
            .collect();
        ensure!(
            module_names.len() == self.modules.len(),
            "duplicate module name in `modules`"
        );
        for module in &self.modules {
            ensure!(
                Path::new(&module.root).starts_with(root),
                "module '{}' root must stay inside workspace_root",
                module.name
            );
            for target in &module.targets {
                ensure!(
                    !target.name.is_empty(),
                    "module '{}' has an empty target name",
                    module.name
                );
            }
        }

        let selected_names: BTreeSet<&str> = self
            .selected_modules
            .iter()
            .map(|selected| selected.name.as_str())
            .collect();
        ensure!(
            selected_names == module_names,
            "selected_modules must name exactly the projected modules"
        );
        for selected in &self.selected_modules {
            if let Some(target) = &selected.target {
                let module = self
                    .modules
                    .iter()
                    .find(|module| module.name == selected.name)
                    .expect("selected module is projected");
                ensure!(
                    module
                        .targets
                        .iter()
                        .any(|declared| &declared.name == target),
                    "selected target '{}' is not projected for module '{}'",
                    target,
                    selected.name
                );
            }
        }

        for product in &self.products {
            for module in &product.modules {
                ensure!(
                    module_names.contains(module.as_str()),
                    "product '{}' refers to unprojected module '{module}'",
                    product.name
                );
            }
        }

        let package_ids: BTreeSet<&str> = self
            .packages
            .iter()
            .map(|package| package.id.as_str())
            .collect();
        ensure!(
            package_ids.len() == self.packages.len(),
            "duplicate package id in `packages`"
        );
        for package in &self.packages {
            let name = package
                .name
                .as_deref()
                .unwrap_or(package.manifest_path.as_str());
            ensure!(
                Path::new(&package.manifest_path).starts_with(root),
                "package '{name}' manifest must stay inside workspace_root"
            );
            let manifest_dir = Path::new(&package.manifest_path)
                .parent()
                .expect("a manifest path has a parent");
            match package.source {
                PackageSource::Root => ensure!(
                    manifest_dir == root,
                    "the root package must live at workspace_root"
                ),
                PackageSource::Module => ensure!(
                    project_module_roots.contains(manifest_dir),
                    "module package '{name}' must live in one project module"
                ),
                PackageSource::Installed => ensure!(
                    installed_package_roots.contains(manifest_dir),
                    "installed package '{name}' was not reached through an oh_modules entry"
                ),
            }
        }
        for member in &self.workspace_members {
            ensure!(
                package_ids.contains(member.as_str()),
                "workspace member '{member}' is not a projected package"
            );
        }
        if self
            .packages
            .iter()
            .any(|package| package.source == PackageSource::Root)
        {
            ensure!(
                self.workspace_members.iter().any(|member| self
                    .packages
                    .iter()
                    .any(|package| &package.id == member && package.source == PackageSource::Root)),
                "the root package must be a workspace member"
            );
        }
        self.validate_resolve()?;
        Ok(())
    }

    /// Check that every graph reference closes and that `complete` is honest.
    fn validate_resolve(&self) -> Result<()> {
        let Some(resolve) = &self.resolve else {
            return Ok(());
        };
        let package_ids: BTreeSet<&str> = self
            .packages
            .iter()
            .map(|package| package.id.as_str())
            .collect();
        let node_ids: BTreeSet<&str> = resolve.nodes.iter().map(|node| node.id.as_str()).collect();
        ensure!(
            node_ids.len() == resolve.nodes.len(),
            "duplicate node id in `resolve.nodes`"
        );

        for node in &resolve.nodes {
            if let Some(package) = self.packages.iter().find(|package| package.id == node.id) {
                let expected = match node.kind {
                    NodeKind::Root => PackageSource::Root,
                    NodeKind::Module => PackageSource::Module,
                    NodeKind::Installed => PackageSource::Installed,
                };
                ensure!(
                    package.source == expected,
                    "node '{}' kind does not match its package source",
                    node.id
                );
            } else {
                ensure!(
                    node.kind == NodeKind::Module && node.id.starts_with("module://"),
                    "node '{}' is neither a package nor a reserved module identity",
                    node.id
                );
            }
            for edge in &node.deps {
                ensure!(
                    edge.pkg
                        .as_deref()
                        .is_none_or(|pkg| package_ids.contains(pkg)),
                    "edge '{}' of node '{}' names an unprojected package",
                    edge.name,
                    node.id
                );
                if edge.status != EdgeStatus::Resolved {
                    ensure!(
                        !resolve.complete,
                        "node '{}' has unresolved edge '{}' but `complete` is true",
                        node.id,
                        edge.name
                    );
                }
            }
        }
        for root_id in &resolve.roots {
            ensure!(
                node_ids.contains(root_id.as_str()),
                "root '{root_id}' is not a projected node"
            );
        }
        ensure!(
            resolve
                .issues
                .iter()
                .any(|issue| { issue.severity == ResolveIssueSeverity::Error })
                || resolve.complete,
            "`complete` is false without an error issue"
        );
        if resolve.complete {
            ensure!(
                !resolve
                    .issues
                    .iter()
                    .any(|issue| issue.severity == ResolveIssueSeverity::Error),
                "`complete` is true with an error issue"
            );
            ensure!(
                resolve.nodes.iter().all(|node| node
                    .deps
                    .iter()
                    .all(|edge| edge.status == EdgeStatus::Resolved)),
                "`complete` is true with an unresolved edge"
            );
        }
        Ok(())
    }
}

/// The opaque package reference used by `packages[].id` and
/// `workspace_members`.
///
/// Phase 1 derives it from the package manifest path: deterministic for the
/// same project/path/config, unique per package, and explicitly not promised
/// across a project move. Consumers must not parse it.
pub fn package_id(manifest_path: &Path) -> String {
    format!("path+file://{}", manifest_path.display())
}

/// The target package of an `npm:`-prefixed dependency alias, if declared.
///
/// `"alias": "npm:real-package@^1.0.0"` names `real-package`; the constraint
/// keeps the whole `npm:` form verbatim. Any other constraint has no alias, so
/// a plain `^1.0.0` never invents one.
pub fn declared_alias(constraint: Option<&str>) -> Option<String> {
    let rest = constraint?.strip_prefix("npm:")?;
    let name = match rest.rsplit_once('@') {
        Some((name, version)) if !name.is_empty() && !version.is_empty() => name,
        _ => rest,
    };
    (!name.is_empty()).then(|| name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    const ROOT: &str = "/p";
    #[cfg(windows)]
    const ROOT: &str = r"C:\p";

    fn p(relative: &str) -> PathBuf {
        Path::new(ROOT).join(relative)
    }

    fn ps(relative: &str) -> String {
        p(relative).display().to_string()
    }

    fn candidate(name: &str, root: &str, targets: &[&str]) -> ModuleCandidate {
        ModuleCandidate {
            name: name.to_owned(),
            root: PathBuf::from(root),
            targets: targets.iter().map(|target| (*target).to_owned()).collect(),
        }
    }

    fn candidates() -> Vec<ModuleCandidate> {
        vec![
            candidate("entry", "/p/entry", &["default", "ohosTest"]),
            candidate("shared", "/p/libs/shared", &[]),
            candidate("feature", "/p/feature", &["tablet"]),
        ]
    }

    #[test]
    fn the_project_root_selects_every_module_in_name_order() {
        let selection = select(&candidates(), &[], Path::new("/p")).unwrap();
        assert!(
            selection.whole_project,
            "the implicit default is project-wide"
        );
        assert_eq!(selection.names(), ["entry", "feature", "shared"]);
        assert!(
            selection
                .selected_modules
                .iter()
                .all(|selected| selected.target.is_none())
        );
    }

    #[test]
    fn only_the_implicit_project_default_is_whole_project() {
        // A directory inside a module, even the only one, is a module
        // selection.
        let selection = select(&candidates(), &[], Path::new("/p/entry")).unwrap();
        assert!(!selection.whole_project);

        // Naming every module is still an explicit module selection.
        let selection = select(
            &candidates(),
            &["entry,feature,shared".to_owned()],
            Path::new("/p"),
        )
        .unwrap();
        assert!(!selection.whole_project);
        assert_eq!(selection.names(), ["entry", "feature", "shared"]);

        // A project with no modules has a vacuous project-wide default.
        assert!(select(&[], &[], Path::new("/p")).unwrap().whole_project);
    }

    #[test]
    fn a_directory_inside_one_module_selects_only_that_module() {
        let selection = select(&candidates(), &[], Path::new("/p/libs/shared/src/main")).unwrap();
        assert_eq!(selection.names(), ["shared"]);

        let selection = select(&candidates(), &[], Path::new("/p/entry/src/main/ets")).unwrap();
        assert_eq!(selection.names(), ["entry"]);
    }

    #[test]
    fn explicit_selection_overrides_directory_inference() {
        let selection = select(
            &candidates(),
            &["feature,shared".to_owned()],
            Path::new("/p/entry"),
        )
        .unwrap();
        assert_eq!(selection.names(), ["feature", "shared"]);
    }

    #[test]
    fn repeated_and_comma_separated_modules_are_deduplicated() {
        let selection = select(
            &candidates(),
            &[
                "entry,shared".to_owned(),
                " entry ".to_owned(),
                "shared".to_owned(),
            ],
            Path::new("/p"),
        )
        .unwrap();
        assert_eq!(selection.names(), ["entry", "shared"]);
        assert_eq!(
            selection.selected_modules,
            vec![
                SelectedModule {
                    name: "entry".into(),
                    target: None
                },
                SelectedModule {
                    name: "shared".into(),
                    target: None
                },
            ]
        );
    }

    #[test]
    fn module_at_target_restricts_the_projected_targets() {
        let selection = select(
            &candidates(),
            &["entry@default,entry@default,entry@ohosTest".to_owned()],
            Path::new("/p"),
        )
        .unwrap();
        assert_eq!(
            selection.selected_modules,
            vec![
                SelectedModule {
                    name: "entry".into(),
                    target: Some("default".into())
                },
                SelectedModule {
                    name: "entry".into(),
                    target: Some("ohosTest".into())
                },
            ]
        );
        assert_eq!(
            selection.target_restriction("entry").unwrap(),
            ["default", "ohosTest"]
        );
    }

    #[test]
    fn a_target_less_item_dominates_a_target_qualified_one() {
        let selection = select(
            &candidates(),
            &["entry@default,entry".to_owned()],
            Path::new("/p"),
        )
        .unwrap();
        assert_eq!(
            selection.selected_modules,
            vec![SelectedModule {
                name: "entry".into(),
                target: None
            }]
        );
        assert_eq!(selection.target_restriction("entry"), None);
    }

    #[test]
    fn unknown_modules_targets_and_empty_items_are_errors() {
        let error = select(&candidates(), &["missing".to_owned()], Path::new("/p"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("module 'missing' was not found"), "{error}");

        let error = select(&candidates(), &["entry@phone".to_owned()], Path::new("/p"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("target 'phone' was not found in module 'entry'"),
            "{error}"
        );

        let error = select(&candidates(), &["entry,".to_owned()], Path::new("/p"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("empty module selection item"), "{error}");

        let error = select(&candidates(), &["entry@".to_owned()], Path::new("/p"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("empty target"), "{error}");

        let error = select(&candidates(), &["".to_owned()], Path::new("/p"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("empty module selection item"), "{error}");
    }

    #[test]
    fn an_empty_project_root_may_select_nothing() {
        let selection = select(&[], &[], Path::new("/p")).unwrap();
        assert!(selection.selected_modules.is_empty());
        assert!(selection.names().is_empty());
    }

    #[test]
    fn duplicate_candidate_names_are_rejected() {
        let error = select(
            &[
                candidate("entry", "/p/a", &[]),
                candidate("entry", "/p/b", &[]),
            ],
            &[],
            Path::new("/p"),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("duplicate module name 'entry'"), "{error}");
    }

    #[test]
    fn package_ids_are_deterministic_path_references() {
        let path = Path::new("/p/entry/oh-package.json5");
        assert_eq!(package_id(path), "path+file:///p/entry/oh-package.json5");
        assert_eq!(package_id(path), package_id(path));
        assert_ne!(
            package_id(path),
            package_id(Path::new("/p/root/oh-package.json5"))
        );
    }

    #[test]
    fn aliases_are_read_only_from_the_npm_form() {
        assert_eq!(
            declared_alias(Some("npm:real-package@^1.0.0")),
            Some("real-package".into())
        );
        assert_eq!(
            declared_alias(Some("npm:@scope/real@1.0.0")),
            Some("@scope/real".into())
        );
        assert_eq!(
            declared_alias(Some("npm:real-package")),
            Some("real-package".into())
        );
        assert_eq!(declared_alias(Some("^1.0.0")), None);
        assert_eq!(declared_alias(None), None);
    }

    fn metadata() -> Metadata {
        let root = ps("");
        Metadata {
            workspace_root: root.clone(),
            manifest_path: ps("build-profile.json5"),
            selected_modules: vec![
                SelectedModule {
                    name: "shared".into(),
                    target: None,
                },
                SelectedModule {
                    name: "entry".into(),
                    target: Some("default".into()),
                },
            ],
            application: None,
            products: vec![
                Product {
                    name: "tablet".into(),
                    modules: vec!["shared".into(), "entry".into(), "shared".into()],
                    sdk: SdkDeclaration::default(),
                },
                Product {
                    name: "default".into(),
                    modules: vec!["entry".into()],
                    sdk: SdkDeclaration::default(),
                },
            ],
            modules: vec![
                ModuleEntry {
                    name: "shared".into(),
                    root: ps("shared"),
                    build_profile_path: None,
                    manifest_path: None,
                    kind: None,
                    source_roots: vec![ps("shared/src/main")],
                    targets: Vec::new(),
                },
                ModuleEntry {
                    name: "entry".into(),
                    root: ps("entry"),
                    build_profile_path: Some(ps("entry/build-profile.json5")),
                    manifest_path: Some(ps("entry/src/main/module.json5")),
                    kind: Some("entry".into()),
                    source_roots: vec![ps("entry/src/main")],
                    targets: vec![Target {
                        name: "default".into(),
                        apply_to_products: Some(vec!["tablet".into(), "default".into()]),
                    }],
                },
            ],
            packages: vec![
                Package {
                    id: package_id(&p("oh-package.json5")),
                    name: Some("root".into()),
                    version: Some("1.0.0".into()),
                    manifest_path: ps("oh-package.json5"),
                    source: PackageSource::Root,
                    dependencies: Vec::new(),
                },
                Package {
                    id: package_id(&p("entry/oh-package.json5")),
                    name: Some("entry".into()),
                    version: None,
                    manifest_path: ps("entry/oh-package.json5"),
                    source: PackageSource::Module,
                    dependencies: Vec::new(),
                },
            ],
            workspace_members: vec![
                package_id(&p("entry/oh-package.json5")),
                package_id(&p("oh-package.json5")),
            ],
            resolve: None,
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn finish_sorts_every_array_and_keeps_declared_target_bindings() {
        let metadata = finish(metadata(), &module_roots(), &installed_roots()).unwrap();
        let names: Vec<&str> = metadata
            .modules
            .iter()
            .map(|module| module.name.as_str())
            .collect();
        assert_eq!(names, ["entry", "shared"]);
        assert_eq!(
            metadata
                .products
                .iter()
                .map(|product| product.name.as_str())
                .collect::<Vec<_>>(),
            ["default", "tablet"]
        );
        assert_eq!(
            metadata.products[1].modules,
            ["entry", "shared"],
            "product module references sort and de-duplicate"
        );
        assert_eq!(
            metadata.modules[0].targets[0].apply_to_products,
            Some(vec!["default".into(), "tablet".into()])
        );
        assert_eq!(
            metadata.selected_modules,
            vec![
                SelectedModule {
                    name: "entry".into(),
                    target: Some("default".into())
                },
                SelectedModule {
                    name: "shared".into(),
                    target: None
                },
            ]
        );
        assert!(metadata.workspace_members[0] < metadata.workspace_members[1]);
    }

    #[test]
    fn finish_rejects_a_dangling_product_module_reference() {
        let mut document = metadata();
        document.products[0].modules.push("missing".into());
        let error = finish(document, &module_roots(), &installed_roots())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("product 'tablet' refers to unprojected module 'missing'"),
            "{error}"
        );
    }

    #[test]
    fn finish_rejects_a_selected_target_the_module_does_not_declare() {
        let mut document = metadata();
        document.selected_modules.push(SelectedModule {
            name: "entry".into(),
            target: Some("phone".into()),
        });
        let error = finish(document, &module_roots(), &installed_roots())
            .unwrap_err()
            .to_string();
        assert!(error.contains("selected target 'phone'"), "{error}");
    }

    #[test]
    fn finish_rejects_a_workspace_member_that_is_not_a_package() {
        let mut document = metadata();
        document
            .workspace_members
            .push(format!("path+file://{}", ps("nope")));
        let error = finish(document, &module_roots(), &installed_roots())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("workspace member 'path+file://{}'", ps("nope"))),
            "{error}"
        );
    }

    #[test]
    fn finish_rejects_a_module_package_outside_the_projected_modules() {
        let mut document = metadata();
        document.packages.push(Package {
            id: format!("path+file://{}", ps("unselected/oh-package.json5")),
            name: Some("unselected".into()),
            version: None,
            manifest_path: ps("unselected/oh-package.json5"),
            source: PackageSource::Module,
            dependencies: Vec::new(),
        });
        let error = finish(document, &module_roots(), &installed_roots())
            .unwrap_err()
            .to_string();
        assert!(error.contains("must live in one project module"), "{error}");
    }

    #[test]
    fn finish_requires_loader_proof_for_an_installed_package_directory() {
        let mut document = metadata();
        let manifest = ps("entry/src/main/rs/types/libentry/oh-package.json5");
        document.packages.push(Package {
            id: package_id(Path::new(&manifest)),
            name: Some("libentry.so".into()),
            version: Some("1.0.0".into()),
            manifest_path: manifest,
            source: PackageSource::Installed,
            dependencies: Vec::new(),
        });
        let error = finish(document.clone(), &module_roots(), &installed_roots())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("was not reached through an oh_modules entry"),
            "{error}"
        );

        let proven = BTreeSet::from([p("entry/src/main/rs/types/libentry")]);
        finish(document, &module_roots(), &proven).unwrap();
    }

    fn module_roots() -> BTreeSet<PathBuf> {
        BTreeSet::from([p("entry"), p("shared")])
    }

    fn installed_roots() -> BTreeSet<PathBuf> {
        BTreeSet::new()
    }

    #[test]
    fn the_phase_one_document_keeps_resolve_null() {
        let document = finish(metadata(), &module_roots(), &installed_roots()).unwrap();
        assert!(document.resolve.is_none());
    }

    #[test]
    fn finish_rejects_a_graph_edge_that_names_an_unprojected_package() {
        let mut document = metadata();
        document.resolve = Some(Resolve {
            nodes: vec![ResolveNode {
                id: package_id(&p("oh-package.json5")),
                kind: NodeKind::Root,
                name: Some("root".into()),
                version: Some("1.0.0".into()),
                deps: vec![ResolveEdge {
                    name: "dayjs".into(),
                    alias: None,
                    kind: ResolveEdgeKind::Normal,
                    req: Some("^1.11.11".into()),
                    pkg: Some(format!(
                        "path+file://{}",
                        ps("oh_modules/dayjs/oh-package.json5")
                    )),
                    status: EdgeStatus::Resolved,
                    source: EdgeSource {
                        path: ps("oh-package.json5"),
                        field: "dependencies".into(),
                    },
                }],
            }],
            roots: vec![package_id(&p("oh-package.json5"))],
            complete: true,
            issues: Vec::new(),
        });
        let error = finish(document, &module_roots(), &installed_roots())
            .unwrap_err()
            .to_string();
        assert!(error.contains("unprojected package"), "{error}");
    }

    #[test]
    fn finish_rejects_an_incomplete_graph_without_an_error_issue() {
        let mut document = metadata();
        document.resolve = Some(Resolve {
            nodes: Vec::new(),
            roots: Vec::new(),
            complete: false,
            issues: Vec::new(),
        });
        let error = finish(document, &module_roots(), &installed_roots())
            .unwrap_err()
            .to_string();
        assert!(error.contains("without an error issue"), "{error}");
    }
}
