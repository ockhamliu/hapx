//! Pure local dependency-graph projection.
//!
//! The filesystem layer ([`crate::project::metadata_graph`]) collects
//! **evidence** — parsed manifests, lock documents, installed package
//! directories and their canonical identity — and this module turns it into
//! the public [`Resolve`] document. Nothing here reads a file: every fact the
//! projection consumes arrives through [`Evidence`], which is what makes the
//! rules testable with an in-memory project and what keeps IO and policy
//! separate.
//!
//! # What "verified" means
//!
//! A node exists only when the project itself proves it: a parsed
//! `oh-package.json5` (local or installed copy), or a module the project's
//! `build-profile.json5` declares. Versions come from manifests and lock
//! documents, never from a directory name. An installed directory whose
//! manifest is absent is not turned into a package; the edge that named it is
//! `unsupported` and an issue explains why.
//!
//! # Scope
//!
//! Dependencies resolve in the declaring scope first, then in the enclosing
//! scopes (the verified hoisting order): a module's own `oh_modules` before the
//! project root's, and an installed package's own `oh_modules` before the
//! scope that installed it. A module never resolves through a **sibling**
//! module's `oh_modules`, which is how two modules can install different
//! versions of one name and keep different node IDs.
//!
//! # Termination
//!
//! A visited set makes cycles finite, and explicit node/edge/scope budgets cap
//! pathological trees. Exhausting a budget is reported as an issue and makes
//! the graph incomplete; it is never silently truncated into a success.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    path::{Path, PathBuf},
};

use anyhow::Result;

use super::{
    DependencyKind, EdgeSource, EdgeStatus, NodeKind, Package, Resolve, ResolveEdge,
    ResolveEdgeKind, ResolveIssue, ResolveIssueSeverity, ResolveNode,
};
use hapx_project::paths::normalize_lexically;

/// Prefix of the reserved node identity of a module without a package.
pub const MODULE_NODE_PREFIX: &str = "module://";

/// Maximum number of graph nodes. A project larger than this is reported as
/// incomplete instead of materialising an unbounded graph.
pub const MAX_NODES: usize = 256;
/// Maximum number of edges across all nodes.
pub const MAX_EDGES: usize = 4096;
/// Maximum scope chain length (nested installs) considered per node.
pub const MAX_SCOPE_DEPTH: usize = 8;

/// One `oh-package.json5` declaration, as the graph consumes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredEdge {
    /// The manifest key.
    pub name: String,
    pub alias: Option<String>,
    pub req: Option<String>,
    pub kind: ResolveEdgeKind,
    /// Absolute manifest that declared the edge.
    pub manifest_path: PathBuf,
    /// The list that carried it.
    pub field: String,
}

/// A local or installed package whose identity the filesystem layer proved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageEvidence {
    /// The package record projected exactly as `packages[]` will carry it.
    pub package: Package,
    /// The package's declared edges, in `packages[].dependencies` order.
    pub declared: Vec<DeclaredEdge>,
}

impl PackageEvidence {
    /// Project a phase-1 package record into graph evidence.
    pub fn new(package: Package) -> Self {
        let declared = package
            .dependencies
            .iter()
            .map(|dependency| DeclaredEdge {
                name: dependency.name.clone(),
                alias: dependency.alias.clone(),
                req: dependency.constraint.clone(),
                kind: ResolveEdgeKind::from_dependency_kind(dependency.kind),
                manifest_path: PathBuf::from(&dependency.manifest_path),
                field: field_for(dependency.kind).to_owned(),
            })
            .collect();
        Self { package, declared }
    }

    pub fn id(&self) -> &str {
        &self.package.id
    }

    pub fn name(&self) -> Option<&str> {
        self.package.name.as_deref()
    }

    pub fn version(&self) -> Option<&str> {
        self.package.version.as_deref()
    }
}

fn field_for(kind: DependencyKind) -> &'static str {
    match kind {
        DependencyKind::Normal => "dependencies",
        DependencyKind::Dev => "devDependencies",
        DependencyKind::Optional => "optionalDependencies",
        DependencyKind::Unknown => "unknown",
    }
}

impl ResolveEdgeKind {
    fn from_dependency_kind(kind: DependencyKind) -> Self {
        match kind {
            DependencyKind::Normal => Self::Normal,
            DependencyKind::Dev => Self::Dev,
            DependencyKind::Optional => Self::Optional,
            DependencyKind::Unknown => Self::Unknown,
        }
    }
}

/// One declared project-module (HSP/HAR) dependency.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleEdge {
    /// The resolved project module name (or the manifest's spelling when no
    /// module has that name).
    pub name: String,
    /// The declaration exactly as written (a `srcPath` or `moduleName`).
    pub req: Option<String>,
    /// The manifest that declared it.
    pub manifest_path: PathBuf,
    /// The field that carried it (`dependencies` in either manifest).
    pub field: String,
}

/// One scope's installed-package index and lock evidence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeEvidence {
    /// The directory whose `oh_modules` this scope reads.
    pub dir: PathBuf,
    pub lock: ScopeLock,
    /// Installed package name → canonical package directory.
    pub installed: BTreeMap<String, PathBuf>,
    /// Names whose installed directory canonicalizes outside the workspace.
    /// Their manifests are never read.
    pub escapes: BTreeMap<String, PathBuf>,
}

/// The lock evidence of one local scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeLock {
    Missing,
    /// Package name -> every version this scope's lock records for it.
    Supported(BTreeMap<String, BTreeSet<String>>),
    Unsupported {
        reason: String,
    },
}

/// The filesystem evidence the projection consumes.
pub trait Evidence {
    fn workspace_root(&self) -> &Path;
    /// Every project module name, in name order.
    fn modules(&self) -> &[String];
    fn module_root(&self, name: &str) -> Option<PathBuf>;
    fn root_package(&self) -> Option<&PackageEvidence>;
    /// The selected-or-reached module's package, read lazily so an unselected
    /// and unreachable module is never scanned.
    fn local_package(&mut self, module: &str) -> Result<Option<PackageEvidence>>;
    /// The module's declared HSP/HAR edges, resolved against the project.
    fn module_edges(&mut self, module: &str) -> Result<Vec<ModuleEdge>>;
    /// The scope at `dir`, scanning its `oh_modules` roots and lock.
    fn scope(&mut self, dir: &Path) -> Result<ScopeEvidence>;
    /// The installed package at `dir`, whose manifest must be read to prove its
    /// identity. `None` when the directory has no `oh-package.json5`.
    fn installed_package(&mut self, dir: &Path) -> Result<Option<PackageEvidence>>;
}

/// The graph plus the package records it proved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Graph {
    /// One record per package node (root, module, installed), sorted by ID.
    pub packages: Vec<Package>,
    pub resolve: Resolve,
}

/// Build the local dependency graph for `selected` module names.
///
/// `whole_project` says the selection named every module: the project-root
/// package then joins the roots. Otherwise the root package stays a context
/// node (its declarations are analysed) but is not a root.
pub fn build(evidence: &mut dyn Evidence, selected: &[&str], whole_project: bool) -> Result<Graph> {
    let root = evidence.workspace_root().to_path_buf();
    let mut builder = Builder {
        evidence,
        root: root.clone(),
        work: BTreeMap::new(),
        queue: VecDeque::new(),
        processed: BTreeSet::new(),
        roots: Vec::new(),
        issues: BTreeSet::new(),
        edge_count: 0,
        budget_exhausted: false,
    };

    builder.seed(selected, whole_project)?;
    builder.run()?;
    Ok(builder.finish())
}

struct Builder<'a> {
    evidence: &'a mut dyn Evidence,
    root: PathBuf,
    work: BTreeMap<String, NodeWork>,
    queue: VecDeque<String>,
    processed: BTreeSet<String>,
    roots: Vec<String>,
    issues: BTreeSet<ResolveIssue>,
    edge_count: usize,
    budget_exhausted: bool,
}

struct NodeWork {
    node: ResolveNode,
    /// `Some` for a package node; `None` for a module without a package.
    package: Option<PackageEvidence>,
    /// `Some` for a local module node (module edges need it).
    module: Option<String>,
    /// The scopes this node's declarations resolve through, nearest first.
    scope_chain: Vec<PathBuf>,
    /// A local scope must carry lock evidence; an installed scope is proved by
    /// its own manifest.
    local: bool,
}

impl NodeWork {
    fn chain_for_children(&self) -> Vec<PathBuf> {
        self.scope_chain.clone()
    }
}

impl<'a> Builder<'a> {
    fn seed(&mut self, selected: &[&str], whole_project: bool) -> Result<()> {
        let mut selected_ids = Vec::new();
        for name in selected {
            let id = self.add_module(name)?;
            // A root that the node budget refused is not a half-created root.
            if self.work.contains_key(&id) {
                selected_ids.push(id);
            }
        }
        // The root package is a graph root only for a whole-project selection.
        // Under a module selection it stays in `packages` as declaration
        // context and its `oh_modules` is still searched as the hoisting scope,
        // but its own declarations are not edges of the selected closure.
        if whole_project && let Some(package) = self.evidence.root_package() {
            let id = self.add_package_node(
                Some(package.clone()),
                None,
                vec![self.root.clone()],
                NodeKind::Root,
                true,
            );
            if self.work.contains_key(&id) {
                self.roots.push(id);
            }
        }
        self.roots.extend(selected_ids);
        self.roots.sort();
        self.roots.dedup();
        Ok(())
    }

    fn add_module(&mut self, name: &str) -> Result<String> {
        let Some(module_root) = self.evidence.module_root(name) else {
            // A selected module always has a project entry; a module edge to a
            // missing module is handled by `resolve_module_edge`.
            let id = format!("{MODULE_NODE_PREFIX}{name}");
            self.add_node(NodeWork {
                node: ResolveNode {
                    id: id.clone(),
                    kind: NodeKind::Module,
                    name: Some(name.to_owned()),
                    version: None,
                    deps: Vec::new(),
                },
                package: None,
                module: Some(name.to_owned()),
                scope_chain: vec![self.root.clone()],
                local: true,
            });
            return Ok(id);
        };
        let package = self.evidence.local_package(name)?;
        let id = package.as_ref().map_or_else(
            || format!("{MODULE_NODE_PREFIX}{name}"),
            |p| p.id().to_owned(),
        );
        if let Some(package) = &package
            && package.name().is_none()
        {
            self.add_issue(ResolveIssue::warning(
                "module-package-name-missing",
                format!("module '{name}' has an oh-package.json5 without a name"),
                Some(package.package.manifest_path.clone()),
            ));
        }
        self.add_package_node(
            package,
            Some(name.to_owned()),
            vec![module_root, self.root.clone()],
            NodeKind::Module,
            true,
        );
        Ok(id)
    }

    fn add_package_node(
        &mut self,
        package: Option<PackageEvidence>,
        module: Option<String>,
        scope_chain: Vec<PathBuf>,
        kind: NodeKind,
        local: bool,
    ) -> String {
        let id = match &package {
            Some(package) => package.id().to_owned(),
            None => format!("{MODULE_NODE_PREFIX}{}", module.as_deref().unwrap_or("")),
        };
        let name = package
            .as_ref()
            .and_then(|package| package.name().map(str::to_owned))
            .or_else(|| module.clone());
        let version = package
            .as_ref()
            .and_then(|package| package.version().map(str::to_owned));
        self.add_node(NodeWork {
            node: ResolveNode {
                id: id.clone(),
                kind,
                name,
                version,
                deps: Vec::new(),
            },
            package,
            module,
            scope_chain,
            local,
        });
        id
    }

    fn add_node(&mut self, work: NodeWork) {
        let id = work.node.id.clone();
        if self.work.contains_key(&id) {
            return;
        }
        if self.work.len() >= MAX_NODES {
            self.budget_exhausted = true;
            self.add_issue(ResolveIssue::error(
                "graph-budget-exceeded",
                format!("the dependency graph exceeds the {MAX_NODES}-node budget"),
                None,
            ));
            return;
        }
        self.queue.push_back(id.clone());
        self.work.insert(id, work);
    }

    fn run(&mut self) -> Result<()> {
        while let Some(id) = self.queue.pop_front() {
            if !self.processed.insert(id.clone()) {
                continue;
            }
            if self.budget_exhausted {
                break;
            }
            let Some(work) = self.work.get(&id) else {
                continue;
            };
            let package = work.package.clone();
            let module = work.module.clone();
            let chain = work.chain_for_children();
            let local = work.local;

            let mut edges = Vec::new();
            if let Some(package) = &package {
                for declared in &package.declared {
                    // A third-party package's `devDependencies` are not part of
                    // the consumer's install: ohpm never installs them for an
                    // installed package. They stay declarations in
                    // `packages[].dependencies`, but traversing them would make
                    // every real package with a dev list permanently
                    // incomplete. A local workspace package's dev list *is*
                    // installed and is traversed.
                    if !local && declared.kind == ResolveEdgeKind::Dev {
                        continue;
                    }
                    if self.edge_count >= MAX_EDGES {
                        self.exhaust_edges();
                        break;
                    }
                    self.edge_count += 1;
                    edges.push(self.resolve_package_edge(&chain, local, declared)?);
                }
            }
            if let Some(module) = &module {
                for declared in self.evidence.module_edges(module)? {
                    if self.edge_count >= MAX_EDGES {
                        self.exhaust_edges();
                        break;
                    }
                    self.edge_count += 1;
                    edges.push(self.resolve_module_edge(&declared)?);
                }
            }
            edges.sort();
            edges.dedup();

            if let Some(work) = self.work.get_mut(&id) {
                work.node.deps = edges;
            }
        }
        Ok(())
    }

    fn exhaust_edges(&mut self) {
        self.budget_exhausted = true;
        self.add_issue(ResolveIssue::error(
            "graph-budget-exceeded",
            format!("the dependency graph exceeds the {MAX_EDGES}-edge budget"),
            None,
        ));
    }

    fn resolve_module_edge(&mut self, declared: &ModuleEdge) -> Result<ResolveEdge> {
        let source = EdgeSource {
            path: display(&declared.manifest_path),
            field: declared.field.clone(),
        };
        let declared_module = self
            .evidence
            .modules()
            .iter()
            .any(|name| name == &declared.name);
        let mut target = if declared_module {
            Some(self.add_module(&declared.name)?)
        } else {
            None
        };
        if target
            .as_ref()
            .is_some_and(|id| !self.work.contains_key(id))
        {
            // The node budget refused the target; the edge is not proven.
            target = None;
        }
        let pkg = match &target {
            Some(id) if !id.starts_with(MODULE_NODE_PREFIX) => Some(id.clone()),
            _ => None,
        };
        if !declared_module {
            self.add_issue(ResolveIssue::error(
                "module-dependency-missing",
                format!(
                    "module dependency '{}' names no module in this project",
                    declared.name
                ),
                Some(display(&declared.manifest_path)),
            ));
        }
        Ok(ResolveEdge {
            name: declared.name.clone(),
            alias: None,
            kind: ResolveEdgeKind::Module,
            req: declared.req.clone(),
            pkg,
            status: if target.is_some() {
                EdgeStatus::Resolved
            } else {
                EdgeStatus::Missing
            },
            source,
        })
    }

    fn resolve_package_edge(
        &mut self,
        chain: &[PathBuf],
        declaring_is_local: bool,
        declared: &DeclaredEdge,
    ) -> Result<ResolveEdge> {
        let source = EdgeSource {
            path: display(&declared.manifest_path),
            field: declared.field.clone(),
        };
        let mut lookup_names = vec![declared.name.clone()];
        if let Some(alias) = &declared.alias
            && alias != &declared.name
        {
            lookup_names.push(alias.clone());
        }
        let mut installed = None;
        'outer: for scope_dir in chain.iter().take(MAX_SCOPE_DEPTH) {
            let scope = self.evidence.scope(scope_dir)?;
            for name in &lookup_names {
                if let Some(outside) = scope.escapes.get(name) {
                    self.add_issue(ResolveIssue::error(
                        "symlink-escape",
                        format!(
                            "installed entry for '{name}' resolves outside the workspace: {}",
                            display(outside)
                        ),
                        Some(display(outside)),
                    ));
                    return Ok(unresolved_edge(declared, source, EdgeStatus::Unsupported));
                }
                if let Some(dir) = scope.installed.get(name) {
                    installed = Some((scope.clone(), name.clone(), dir.clone()));
                    break 'outer;
                }
            }
        }

        // A `file:` requirement that names a project module keeps module
        // identity even when ohpm materialized it as an `oh_modules` symlink.
        // The scope scan above still rejects an escaping installed entry first.
        if let Some(target) = self.local_file_target(declared) {
            return Ok(target);
        }

        let Some((scope, lookup_name, dir)) = installed else {
            let lock_version = self.lock_version(chain, &lookup_names)?;
            self.add_issue(ResolveIssue::error(
                if lock_version.is_some() {
                    "lock-without-install"
                } else {
                    "package-missing"
                },
                match lock_version {
                    Some(version) => format!(
                        "lock records '{}' {version} but no oh_modules copy is installed",
                        declared.name
                    ),
                    None => format!(
                        "dependency '{}' is declared but not installed and names no project module",
                        declared.name
                    ),
                },
                Some(display(&declared.manifest_path)),
            ));
            return Ok(unresolved_edge(declared, source, EdgeStatus::Missing));
        };

        let Some(package) = self.evidence.installed_package(&dir)? else {
            self.add_issue(ResolveIssue::error(
                "package-manifest-missing",
                format!(
                    "installed directory {} has no readable oh-package.json5; its identity is unproven",
                    display(&dir)
                ),
                Some(display(&dir)),
            ));
            return Ok(unresolved_edge(declared, source, EdgeStatus::Unsupported));
        };

        if declaring_is_local {
            match self.check_local_lock(&scope, &lookup_names, package.version()) {
                LockCheck::Resolved => {}
                LockCheck::Conflict => {
                    return Ok(unresolved_edge(declared, source, EdgeStatus::Conflict));
                }
                LockCheck::Unsupported => {
                    return Ok(unresolved_edge(declared, source, EdgeStatus::Unsupported));
                }
            }
        } else if let ScopeLock::Supported(versions) = &scope.lock
            && let Some(locked) = versions.get(&lookup_name)
            && package
                .version()
                .is_none_or(|version| !locked.contains(version))
        {
            self.add_issue(ResolveIssue::error(
                "lock-install-conflict",
                format!(
                    "installed '{}' declares version {:?} but {} records {}",
                    declared.name,
                    package.version(),
                    display(&scope.dir),
                    locked.iter().cloned().collect::<Vec<_>>().join(", ")
                ),
                Some(package.package.manifest_path.clone()),
            ));
            return Ok(unresolved_edge(declared, source, EdgeStatus::Conflict));
        }

        let mut child_chain = vec![dir.clone()];
        child_chain.extend(chain.iter().take(MAX_SCOPE_DEPTH - 1).cloned());
        if chain.len() >= MAX_SCOPE_DEPTH {
            self.add_issue(ResolveIssue::error(
                "scope-depth-exceeded",
                format!(
                    "the install scope chain is deeper than {MAX_SCOPE_DEPTH}; resolution stopped at the budget"
                ),
                Some(display(&dir)),
            ));
        }
        let id =
            self.add_package_node(Some(package), None, child_chain, NodeKind::Installed, false);
        if !self.work.contains_key(&id) {
            // The node budget refused this package. Naming it in `pkg` would
            // reference a node that is not projected (and the document's
            // closure check would reject the whole run), so the edge is
            // reported unresolved: the recorded `graph-budget-exceeded` issue
            // explains why the graph is incomplete instead.
            return Ok(unresolved_edge(declared, source, EdgeStatus::Missing));
        }
        Ok(ResolveEdge {
            name: declared.name.clone(),
            alias: declared.alias.clone(),
            kind: declared.kind,
            req: declared.req.clone(),
            pkg: Some(id),
            status: EdgeStatus::Resolved,
            source,
        })
    }

    fn check_local_lock(
        &mut self,
        scope: &ScopeEvidence,
        names: &[String],
        installed_version: Option<&str>,
    ) -> LockCheck {
        let lock_path = Some(display(&scope.dir));
        match &scope.lock {
            ScopeLock::Missing => {
                self.add_issue(ResolveIssue::error(
                    "lock-missing",
                    format!(
                        "no oh-package-lock.json5 or oh_modules/.ohpm/lock.json5 proves the install in {}",
                        display(&scope.dir)
                    ),
                    lock_path,
                ));
                LockCheck::Resolved
            }
            ScopeLock::Unsupported { reason } => {
                self.add_issue(ResolveIssue::error(
                    "lock-unsupported",
                    format!(
                        "the lock in {} has an unsupported format: {reason}",
                        display(&scope.dir)
                    ),
                    lock_path,
                ));
                LockCheck::Unsupported
            }
            ScopeLock::Supported(versions) => {
                let locked: Vec<&BTreeSet<String>> =
                    names.iter().filter_map(|name| versions.get(name)).collect();
                if locked.is_empty() {
                    self.add_issue(ResolveIssue::error(
                        "lock-entry-missing",
                        format!(
                            "{} records no version for '{}', so the install is only partly proven",
                            display(&scope.dir),
                            names.join("'/'")
                        ),
                        lock_path,
                    ));
                    return LockCheck::Resolved;
                }
                let Some(installed_version) = installed_version else {
                    // The lock is the only version evidence; the manifest
                    // identity is still proven, so the edge resolves without
                    // inventing a version in `packages[]`.
                    return LockCheck::Resolved;
                };
                if locked
                    .iter()
                    .all(|versions| !versions.contains(installed_version))
                {
                    let recorded: Vec<&str> = locked
                        .iter()
                        .flat_map(|set| set.iter().map(String::as_str))
                        .collect();
                    self.add_issue(ResolveIssue::error(
                        "lock-install-conflict",
                        format!(
                            "installed '{}' declares version {:?} but {} records {}",
                            names[0],
                            installed_version,
                            display(&scope.dir),
                            recorded.join(", ")
                        ),
                        lock_path,
                    ));
                    return LockCheck::Conflict;
                }
                LockCheck::Resolved
            }
        }
    }

    /// A `file:` requirement that names a project module directory.
    fn local_file_target(&mut self, declared: &DeclaredEdge) -> Option<ResolveEdge> {
        let req = declared.req.as_deref()?;
        let raw = req.strip_prefix("file:")?;
        let path = Path::new(raw);
        if path.is_absolute() {
            return None;
        }
        let base = declared.manifest_path.parent()?;
        let target = normalize_lexically(&base.join(path));
        if !target.starts_with(&self.root) {
            return None;
        }
        let name = self
            .evidence
            .modules()
            .iter()
            .find(|name| self.evidence.module_root(name).as_deref() == Some(target.as_path()))
            .cloned()?;
        let id = self.add_module(&name).ok()?;
        if !self.work.contains_key(&id) {
            return None;
        }
        let pkg = (!id.starts_with(MODULE_NODE_PREFIX)).then(|| id.clone());
        if pkg.is_none() {
            self.add_issue(ResolveIssue::warning(
                "module-without-package",
                format!(
                    "module '{name}' satisfies a file dependency but has no oh-package.json5, so no package identity is invented"
                ),
                Some(display(&target)),
            ));
        }
        Some(ResolveEdge {
            name: declared.name.clone(),
            alias: declared.alias.clone(),
            kind: declared.kind,
            req: declared.req.clone(),
            pkg,
            status: EdgeStatus::Resolved,
            source: EdgeSource {
                path: display(&declared.manifest_path),
                field: declared.field.clone(),
            },
        })
    }

    fn lock_version(&mut self, chain: &[PathBuf], names: &[String]) -> Result<Option<String>> {
        for scope_dir in chain {
            let scope = self.evidence.scope(scope_dir)?;
            if let ScopeLock::Supported(versions) = &scope.lock {
                for name in names {
                    if let Some(version) = versions.get(name).and_then(|set| set.iter().next()) {
                        return Ok(Some(version.clone()));
                    }
                }
            }
        }
        Ok(None)
    }

    fn add_issue(&mut self, issue: ResolveIssue) {
        self.issues.insert(issue);
    }

    fn finish(self) -> Graph {
        let mut packages = Vec::new();
        let mut nodes = Vec::new();
        for (_, work) in self.work {
            if let Some(package) = work.package {
                packages.push(package.package);
            }
            nodes.push(work.node);
        }
        packages.sort_by(|left, right| left.id.cmp(&right.id));
        packages.dedup_by(|left, right| left.id == right.id);
        nodes.sort_by(|left, right| left.id.cmp(&right.id));
        let issues: Vec<ResolveIssue> = self.issues.into_iter().collect();
        let edges_resolved = nodes.iter().all(|node| {
            node.deps
                .iter()
                .all(|edge| edge.status == EdgeStatus::Resolved)
        });
        let error_issue = issues
            .iter()
            .any(|issue| issue.severity == ResolveIssueSeverity::Error);
        Graph {
            packages,
            resolve: Resolve {
                nodes,
                roots: self.roots,
                complete: edges_resolved && !error_issue && !self.budget_exhausted,
                issues,
            },
        }
    }
}

enum LockCheck {
    Resolved,
    Conflict,
    Unsupported,
}

fn unresolved_edge(declared: &DeclaredEdge, source: EdgeSource, status: EdgeStatus) -> ResolveEdge {
    ResolveEdge {
        name: declared.name.clone(),
        alias: declared.alias.clone(),
        kind: declared.kind,
        req: declared.req.clone(),
        pkg: None,
        status,
        source,
    }
}

/// A stable display path for issues. The values are already absolute.
fn display(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::{
        Dependency, DependencyKind, PackageSource, ResolveIssueSeverity, package_id,
    };
    use std::path::PathBuf;

    fn package(
        relative: &str,
        name: Option<&str>,
        version: Option<&str>,
        deps: &[(&str, &str, DependencyKind)],
    ) -> Package {
        let manifest = format!("/p/{relative}");
        Package {
            id: package_id(Path::new(&manifest)),
            name: name.map(str::to_owned),
            version: version.map(str::to_owned),
            manifest_path: manifest.clone(),
            source: if relative == "oh-package.json5" {
                PackageSource::Root
            } else {
                PackageSource::Module
            },
            dependencies: deps
                .iter()
                .map(|(dep_name, constraint, kind)| Dependency {
                    name: (*dep_name).to_owned(),
                    alias: None,
                    constraint: Some((*constraint).to_owned()),
                    kind: *kind,
                    manifest_path: manifest.clone(),
                })
                .collect(),
        }
    }

    fn installed(
        relative: &str,
        name: &str,
        version: &str,
        deps: &[(&str, &str)],
    ) -> PackageEvidence {
        let manifest = format!("/p/{relative}/oh-package.json5");
        let mut package = Package {
            id: package_id(Path::new(&manifest)),
            name: Some(name.to_owned()),
            version: Some(version.to_owned()),
            manifest_path: manifest,
            source: PackageSource::Installed,
            dependencies: Vec::new(),
        };
        for (dep_name, constraint) in deps {
            package.dependencies.push(Dependency {
                name: (*dep_name).to_owned(),
                alias: None,
                constraint: Some((*constraint).to_owned()),
                kind: DependencyKind::Normal,
                manifest_path: package.manifest_path.clone(),
            });
        }
        PackageEvidence::new(package)
    }

    #[derive(Default)]
    pub(super) struct Fake {
        pub(super) modules: Vec<String>,
        pub(super) module_roots: BTreeMap<String, PathBuf>,
        pub(super) root_package: Option<PackageEvidence>,
        pub(super) local: BTreeMap<String, Option<PackageEvidence>>,
        pub(super) module_edges: BTreeMap<String, Vec<ModuleEdge>>,
        pub(super) scopes: BTreeMap<PathBuf, ScopeEvidence>,
        pub(super) installed: BTreeMap<PathBuf, Option<PackageEvidence>>,
    }

    impl Fake {
        pub(super) fn project() -> Self {
            let mut fake = Fake {
                modules: vec!["entry".into(), "library".into(), "shared".into()],
                ..Fake::default()
            };
            for name in &fake.modules {
                fake.module_roots
                    .insert(name.clone(), PathBuf::from(format!("/p/{name}")));
            }
            fake.root_package = Some(PackageEvidence::new(package(
                "oh-package.json5",
                Some("app"),
                Some("1.0.0"),
                &[],
            )));
            fake
        }

        pub(super) fn scope(
            mut self,
            dir: &str,
            lock: ScopeLock,
            installed: &[(&str, PackageEvidence)],
        ) -> Self {
            let mut scope = ScopeEvidence {
                dir: PathBuf::from(dir),
                lock,
                installed: BTreeMap::new(),
                escapes: BTreeMap::new(),
            };
            for (name, package) in installed {
                scope.installed.insert(
                    (*name).to_owned(),
                    PathBuf::from(&package.package.manifest_path)
                        .parent()
                        .unwrap()
                        .to_path_buf(),
                );
                self.installed.insert(
                    PathBuf::from(&package.package.manifest_path)
                        .parent()
                        .unwrap()
                        .to_path_buf(),
                    Some(package.clone()),
                );
            }
            self.scopes.insert(PathBuf::from(dir), scope);
            self
        }

        fn local(mut self, module: &str, package: Package) -> Self {
            self.local
                .insert(module.to_owned(), Some(PackageEvidence::new(package)));
            self
        }

        fn edge(mut self, module: &str, edge: ModuleEdge) -> Self {
            self.module_edges
                .entry(module.to_owned())
                .or_default()
                .push(edge);
            self
        }
    }

    impl Evidence for Fake {
        fn workspace_root(&self) -> &Path {
            Path::new("/p")
        }
        fn modules(&self) -> &[String] {
            &self.modules
        }
        fn module_root(&self, name: &str) -> Option<PathBuf> {
            self.module_roots.get(name).cloned()
        }
        fn root_package(&self) -> Option<&PackageEvidence> {
            self.root_package.as_ref()
        }
        fn local_package(&mut self, module: &str) -> Result<Option<PackageEvidence>> {
            Ok(self.local.get(module).cloned().flatten())
        }
        fn module_edges(&mut self, module: &str) -> Result<Vec<ModuleEdge>> {
            Ok(self.module_edges.get(module).cloned().unwrap_or_default())
        }
        fn scope(&mut self, dir: &Path) -> Result<ScopeEvidence> {
            Ok(self.scopes.get(dir).cloned().unwrap_or(ScopeEvidence {
                dir: dir.to_path_buf(),
                lock: ScopeLock::Missing,
                installed: BTreeMap::new(),
                escapes: BTreeMap::new(),
            }))
        }
        fn installed_package(&mut self, dir: &Path) -> Result<Option<PackageEvidence>> {
            Ok(self.installed.get(dir).cloned().flatten())
        }
    }

    fn keys(graph: &Graph, status: EdgeStatus) -> Vec<&str> {
        graph
            .resolve
            .nodes
            .iter()
            .flat_map(|node| node.deps.iter())
            .filter(|edge| edge.status == status)
            .map(|edge| edge.name.as_str())
            .collect()
    }

    #[test]
    fn a_complete_graph_projects_local_and_installed_packages_with_scope_ids() {
        let dayjs = installed(
            "oh_modules/.ohpm/dayjs@1.11.13/oh_modules/dayjs",
            "dayjs",
            "1.11.13",
            &[],
        );
        let mut fake = Fake::project()
            .scope(
                "/p",
                ScopeLock::Supported(BTreeMap::from([(
                    "dayjs".into(),
                    BTreeSet::from(["1.11.13".to_owned()]),
                )])),
                &[("dayjs", dayjs.clone())],
            )
            .local(
                "entry",
                package(
                    "entry/oh-package.json5",
                    Some("entry"),
                    Some("1.0.0"),
                    &[("dayjs", "^1.11.11", DependencyKind::Normal)],
                ),
            );
        fake.root_package = Some(PackageEvidence::new(package(
            "oh-package.json5",
            Some("app"),
            Some("1.0.0"),
            &[("dayjs", "^1.11.11", DependencyKind::Normal)],
        )));
        fake = fake
            .local(
                "library",
                package("library/oh-package.json5", Some("library"), None, &[]),
            )
            .local(
                "shared",
                package("shared/oh-package.json5", Some("shared"), None, &[]),
            );
        let mut evidence = fake.edge(
            "entry",
            ModuleEdge {
                name: "shared".into(),
                req: Some("shared".into()),
                manifest_path: PathBuf::from("/p/entry/src/main/module.json5"),
                field: "dependencies".into(),
            },
        );
        let graph = build(&mut evidence, &["entry"], false).unwrap();
        assert!(graph.resolve.complete, "{:?}", graph.resolve.issues);
        assert_eq!(
            graph.resolve.roots,
            vec![package_id(Path::new("/p/entry/oh-package.json5"))]
        );
        // entry, shared and one installed node; the root is not a root here.
        assert_eq!(graph.resolve.nodes.len(), 3);
        assert!(
            graph
                .packages
                .iter()
                .any(|package| package.id == dayjs.id())
        );
        let entry = graph
            .resolve
            .nodes
            .iter()
            .find(|node| node.id.ends_with("entry/oh-package.json5"))
            .unwrap();
        let dayjs_edge = entry.deps.iter().find(|edge| edge.name == "dayjs").unwrap();
        assert_eq!(dayjs_edge.status, EdgeStatus::Resolved);
        assert_eq!(dayjs_edge.pkg.as_deref(), Some(dayjs.id()));
        assert_eq!(dayjs_edge.source.field, "dependencies");
        let shared_edge = entry
            .deps
            .iter()
            .find(|edge| edge.name == "shared")
            .unwrap();
        assert_eq!(shared_edge.kind, ResolveEdgeKind::Module);
        assert_eq!(
            shared_edge.pkg.as_deref(),
            Some(package_id(Path::new("/p/shared/oh-package.json5")).as_str())
        );
    }

    #[test]
    fn an_installed_packages_dev_dependencies_stay_declarations_not_edges() {
        // Real installed packages declare dev tooling they do not ship; ohpm
        // never installs it for the consumer, so it must not make the graph
        // incomplete. `packages[].dependencies` keeps the declaration.
        let mut dayjs = installed("oh_modules/dayjs", "dayjs", "1.11.13", &[]);
        dayjs.package.dependencies.push(Dependency {
            name: "typescript".into(),
            alias: None,
            constraint: Some("^5".into()),
            kind: DependencyKind::Dev,
            manifest_path: dayjs.package.manifest_path.clone(),
        });
        // Re-project the declaration into the evidence so the edge exists and
        // the traversal filter, not a missing fixture field, is what drops it.
        dayjs.declared = PackageEvidence::new(dayjs.package.clone()).declared;
        let mut fake = Fake::project()
            .scope(
                "/p",
                ScopeLock::Supported(BTreeMap::from([(
                    "dayjs".into(),
                    BTreeSet::from(["1.11.13".to_owned()]),
                )])),
                &[("dayjs", dayjs)],
            )
            .local(
                "entry",
                package(
                    "entry/oh-package.json5",
                    Some("entry"),
                    None,
                    &[("dayjs", "^1", DependencyKind::Normal)],
                ),
            );
        let graph = build(&mut fake, &["entry"], false).unwrap();
        assert!(graph.resolve.complete, "{:?}", graph.resolve.issues);
        let node = graph
            .resolve
            .nodes
            .iter()
            .find(|node| node.name.as_deref() == Some("dayjs"))
            .unwrap();
        assert!(
            node.deps.iter().all(|edge| edge.name != "typescript"),
            "an installed package's dev list is not traversed: {:?}",
            node.deps
        );
        let package = graph
            .packages
            .iter()
            .find(|package| package.name.as_deref() == Some("dayjs"))
            .unwrap();
        assert!(
            package
                .dependencies
                .iter()
                .any(|dep| dep.name == "typescript" && dep.kind == DependencyKind::Dev),
            "the declaration is still projected in packages[]"
        );
    }

    #[test]
    fn a_missing_package_is_an_error_and_not_a_silent_empty_graph() {
        let mut fake = Fake::project().local(
            "entry",
            package(
                "entry/oh-package.json5",
                Some("entry"),
                None,
                &[("dayjs", "^1", DependencyKind::Normal)],
            ),
        );
        let graph = build(&mut fake, &["entry"], false).unwrap();
        assert!(!graph.resolve.complete);
        assert_eq!(keys(&graph, EdgeStatus::Missing), ["dayjs"]);
        assert!(
            graph
                .resolve
                .issues
                .iter()
                .any(|issue| issue.code == "package-missing")
        );
    }

    #[test]
    fn a_missing_lock_keeps_manifest_evidence_but_makes_the_graph_incomplete() {
        let dayjs = installed(
            "oh_modules/.ohpm/dayjs@1.11.13/oh_modules/dayjs",
            "dayjs",
            "1.11.13",
            &[],
        );
        let fake = Fake::project()
            .scope("/p", ScopeLock::Missing, &[("dayjs", dayjs)])
            .local(
                "entry",
                package(
                    "entry/oh-package.json5",
                    Some("entry"),
                    None,
                    &[("dayjs", "^1", DependencyKind::Normal)],
                ),
            );
        let mut evidence = fake;
        let graph = build(&mut evidence, &["entry"], false).unwrap();
        assert!(!graph.resolve.complete);
        assert_eq!(keys(&graph, EdgeStatus::Resolved), ["dayjs"]);
        assert!(
            graph
                .resolve
                .issues
                .iter()
                .any(|issue| issue.code == "lock-missing")
        );
    }

    #[test]
    fn a_lock_install_version_conflict_never_prefers_one_side() {
        let dayjs = installed(
            "oh_modules/.ohpm/dayjs@1.11.13/oh_modules/dayjs",
            "dayjs",
            "1.11.13",
            &[],
        );
        let mut fake = Fake::project()
            .scope(
                "/p",
                ScopeLock::Supported(BTreeMap::from([(
                    "dayjs".into(),
                    BTreeSet::from(["1.11.12".to_owned()]),
                )])),
                &[("dayjs", dayjs)],
            )
            .local(
                "entry",
                package(
                    "entry/oh-package.json5",
                    Some("entry"),
                    None,
                    &[("dayjs", "^1", DependencyKind::Normal)],
                ),
            );
        let graph = build(&mut fake, &["entry"], false).unwrap();
        assert!(!graph.resolve.complete);
        assert_eq!(keys(&graph, EdgeStatus::Conflict), ["dayjs"]);
        let edge = graph
            .resolve
            .nodes
            .iter()
            .flat_map(|node| &node.deps)
            .find(|edge| edge.name == "dayjs")
            .unwrap();
        assert_eq!(edge.pkg, None, "a conflict must not pick a package");
    }

    #[test]
    fn an_unsupported_lock_marks_edges_unsupported() {
        let dayjs = installed(
            "oh_modules/.ohpm/dayjs@1.11.13/oh_modules/dayjs",
            "dayjs",
            "1.11.13",
            &[],
        );
        let mut fake = Fake::project()
            .scope(
                "/p",
                ScopeLock::Unsupported {
                    reason: "unsupported lockfileVersion 9".into(),
                },
                &[("dayjs", dayjs)],
            )
            .local(
                "entry",
                package(
                    "entry/oh-package.json5",
                    Some("entry"),
                    None,
                    &[("dayjs", "^1", DependencyKind::Normal)],
                ),
            );
        let graph = build(&mut fake, &["entry"], false).unwrap();
        assert!(!graph.resolve.complete);
        assert_eq!(keys(&graph, EdgeStatus::Unsupported), ["dayjs"]);
    }

    #[test]
    fn nested_scopes_keep_two_versions_of_one_name_as_two_nodes() {
        let top = installed(
            "oh_modules/.ohpm/dayjs@1.0.0/oh_modules/dayjs",
            "dayjs",
            "1.0.0",
            &[],
        );
        let nested = installed(
            "oh_modules/.ohpm/a@1.0.0/oh_modules/a/oh_modules/.ohpm/dayjs@2.0.0/oh_modules/dayjs",
            "dayjs",
            "2.0.0",
            &[],
        );
        let a = {
            let mut package = installed(
                "oh_modules/.ohpm/a@1.0.0/oh_modules/a",
                "a",
                "1.0.0",
                &[("dayjs", "^2")],
            );
            package.declared = vec![DeclaredEdge {
                name: "dayjs".into(),
                alias: None,
                req: Some("^2".into()),
                kind: ResolveEdgeKind::Normal,
                manifest_path: PathBuf::from(&package.package.manifest_path),
                field: "dependencies".into(),
            }];
            package
        };
        let mut fake = Fake::project()
            .scope(
                "/p",
                ScopeLock::Supported(BTreeMap::from([(
                    "a".into(),
                    BTreeSet::from(["1.0.0".to_owned()]),
                )])),
                &[("a", a.clone())],
            )
            .local(
                "entry",
                package(
                    "entry/oh-package.json5",
                    Some("entry"),
                    None,
                    &[("a", "^1", DependencyKind::Normal)],
                ),
            );
        // The nested scope is the package directory itself.
        let parent = PathBuf::from(&a.package.manifest_path)
            .parent()
            .unwrap()
            .to_path_buf();
        fake.scopes.insert(
            parent.clone(),
            ScopeEvidence {
                dir: parent.clone(),
                lock: ScopeLock::Missing,
                installed: BTreeMap::from([(
                    "dayjs".to_owned(),
                    PathBuf::from(&nested.package.manifest_path)
                        .parent()
                        .unwrap()
                        .to_path_buf(),
                )]),
                escapes: BTreeMap::new(),
            },
        );
        fake.installed.insert(
            PathBuf::from(&nested.package.manifest_path)
                .parent()
                .unwrap()
                .to_path_buf(),
            Some(nested.clone()),
        );
        fake.installed.insert(
            PathBuf::from(&top.package.manifest_path)
                .parent()
                .unwrap()
                .to_path_buf(),
            Some(top.clone()),
        );
        let graph = build(&mut fake, &["entry"], false).unwrap();
        let ids: BTreeSet<&str> = graph
            .resolve
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        assert!(ids.contains(a.id()));
        assert!(ids.contains(nested.id()));
        let a_node = graph
            .resolve
            .nodes
            .iter()
            .find(|node| node.id == a.id())
            .unwrap();
        assert_eq!(a_node.deps[0].pkg.as_deref(), Some(nested.id()));
        assert!(
            !ids.contains(top.id()),
            "the hoisted different version must not be chosen"
        );
    }

    #[test]
    fn cycles_terminate() {
        let a = installed("oh_modules/a", "a", "1.0.0", &[("b", "^1")]);
        let b = installed("oh_modules/b", "b", "1.0.0", &[("a", "^1")]);
        let mut fake = Fake::project()
            .scope(
                "/p",
                ScopeLock::Supported(BTreeMap::from([(
                    "a".into(),
                    BTreeSet::from(["1.0.0".to_owned()]),
                )])),
                &[("a", a.clone())],
            )
            .local(
                "entry",
                package(
                    "entry/oh-package.json5",
                    Some("entry"),
                    None,
                    &[("a", "^1", DependencyKind::Normal)],
                ),
            );
        let a_dir = PathBuf::from(&a.package.manifest_path)
            .parent()
            .unwrap()
            .to_path_buf();
        let b_dir = PathBuf::from(&b.package.manifest_path)
            .parent()
            .unwrap()
            .to_path_buf();
        fake.scopes.insert(
            a_dir.clone(),
            ScopeEvidence {
                dir: a_dir.clone(),
                lock: ScopeLock::Missing,
                installed: BTreeMap::from([("b".to_owned(), b_dir.clone())]),
                escapes: BTreeMap::new(),
            },
        );
        fake.scopes.insert(
            b_dir.clone(),
            ScopeEvidence {
                dir: b_dir.clone(),
                lock: ScopeLock::Missing,
                installed: BTreeMap::from([("a".to_owned(), a_dir.clone())]),
                escapes: BTreeMap::new(),
            },
        );
        fake.installed.insert(b_dir.clone(), Some(b));
        fake.installed.insert(a_dir, Some(a));
        let graph = build(&mut fake, &["entry"], false).unwrap();
        assert!(
            graph
                .resolve
                .nodes
                .iter()
                .any(|node| node.id.ends_with("oh_modules/b/oh-package.json5"))
        );
        assert!(graph.resolve.nodes.len() < 10);
    }

    #[test]
    fn a_module_without_a_package_stays_a_node_without_an_invented_package() {
        let mut fake = Fake::project().edge(
            "entry",
            ModuleEdge {
                name: "shared".into(),
                req: Some("./shared".into()),
                manifest_path: PathBuf::from("/p/build-profile.json5"),
                field: "dependencies".into(),
            },
        );
        fake.local.insert("entry".to_owned(), None);
        let graph = build(&mut fake, &["entry"], false).unwrap();
        let shared = graph
            .resolve
            .nodes
            .iter()
            .find(|node| node.id == "module://shared")
            .unwrap();
        assert_eq!(shared.kind, NodeKind::Module);
        let edge = graph
            .resolve
            .nodes
            .iter()
            .find(|node| node.id == "module://entry")
            .unwrap()
            .deps
            .iter()
            .find(|edge| edge.name == "shared")
            .unwrap();
        assert_eq!(edge.status, EdgeStatus::Resolved);
        assert_eq!(edge.pkg, None);
        assert!(graph.resolve.complete, "{:?}", graph.resolve.issues);
        assert!(
            graph
                .resolve
                .issues
                .iter()
                .all(|issue| issue.severity != ResolveIssueSeverity::Error)
        );
    }

    #[test]
    fn the_whole_project_puts_the_root_package_in_the_roots() {
        let mut fake = Fake::project();
        fake.local.insert("entry".to_owned(), None);
        fake.local.insert("library".to_owned(), None);
        fake.local.insert("shared".to_owned(), None);
        let graph = build(&mut fake, &["entry", "library", "shared"], true).unwrap();
        assert!(
            graph
                .resolve
                .roots
                .contains(&package_id(Path::new("/p/oh-package.json5")))
        );
        assert_eq!(graph.resolve.roots.len(), 4);
    }
}

#[cfg(test)]
mod budget_tests {
    use super::{EdgeStatus, MAX_EDGES, MAX_NODES, ModuleEdge, PackageEvidence, ScopeLock, build};
    use crate::metadata::graph::tests::Fake;
    use crate::metadata::{Dependency, DependencyKind, Package, PackageSource, package_id};
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::{Path, PathBuf};

    #[test]
    fn a_graph_over_the_node_budget_stops_incomplete() {
        let mut fake = Fake::default();
        for index in 0..(MAX_NODES + 20) {
            let name = format!("m{index}");
            fake.modules.push(name.clone());
            fake.module_roots
                .insert(name.clone(), PathBuf::from(format!("/p/{name}")));
        }
        fake.module_edges.insert(
            "m0".into(),
            (1..(MAX_NODES + 20))
                .map(|index| ModuleEdge {
                    name: format!("m{index}"),
                    req: Some(format!("m{index}")),
                    manifest_path: PathBuf::from("/p/build-profile.json5"),
                    field: "dependencies".into(),
                })
                .collect(),
        );
        let graph = build(&mut fake, &["m0"], false).unwrap();
        assert!(!graph.resolve.complete);
        assert_eq!(graph.resolve.nodes.len(), MAX_NODES);
        assert!(
            graph
                .resolve
                .issues
                .iter()
                .any(|issue| issue.code == "graph-budget-exceeded")
        );
    }

    #[test]
    fn a_graph_over_the_edge_budget_stops_incomplete() {
        let manifest = "/p/entry/oh-package.json5";
        let package = Package {
            id: package_id(Path::new(manifest)),
            name: Some("entry".into()),
            version: Some("1.0.0".into()),
            manifest_path: manifest.into(),
            source: PackageSource::Module,
            dependencies: (0..=MAX_EDGES)
                .map(|index| Dependency {
                    name: format!("dep{index}"),
                    alias: None,
                    constraint: Some("^1".into()),
                    kind: DependencyKind::Normal,
                    manifest_path: manifest.into(),
                })
                .collect(),
        };
        let mut fake = Fake::project();
        fake.local
            .insert("entry".to_owned(), Some(PackageEvidence::new(package)));
        let graph = build(&mut fake, &["entry"], false).unwrap();
        assert!(!graph.resolve.complete);
        assert_eq!(graph.resolve.nodes.len(), 1);
        assert!(
            graph
                .resolve
                .issues
                .iter()
                .any(|issue| issue.code == "graph-budget-exceeded"),
            "the edge budget must be reported, not silently truncated"
        );
    }

    /// The node budget can also be exhausted while adding **installed package
    /// edges** (a project with more installed copies than nodes). A refused
    /// target must leave the edge unresolved: naming it in `pkg` would point at
    /// a node the document does not contain, and the document's closure check
    /// would reject the whole run instead of reporting an incomplete graph.
    #[test]
    fn a_graph_over_the_node_budget_through_installed_edges_is_still_reportable() {
        let manifest = "/p/oh-package.json5";
        let dependency_count = MAX_NODES + 8;
        let root_package = Package {
            id: package_id(Path::new(manifest)),
            name: Some("app".into()),
            version: Some("1.0.0".into()),
            manifest_path: manifest.into(),
            source: PackageSource::Root,
            dependencies: (0..dependency_count)
                .map(|index| Dependency {
                    name: format!("pkg{index}"),
                    alias: None,
                    constraint: Some("^1".into()),
                    kind: DependencyKind::Normal,
                    manifest_path: manifest.into(),
                })
                .collect(),
        };
        let installed: Vec<PackageEvidence> = (0..dependency_count)
            .map(|index| {
                let name = format!("pkg{index}");
                let manifest = format!("/p/oh_modules/{name}/oh-package.json5");
                PackageEvidence::new(Package {
                    id: package_id(Path::new(&manifest)),
                    name: Some(name.clone()),
                    version: Some("1.0.0".into()),
                    manifest_path: manifest,
                    source: PackageSource::Installed,
                    dependencies: Vec::new(),
                })
            })
            .collect();
        let scoped: Vec<(&str, PackageEvidence)> = installed
            .iter()
            .map(|package| {
                (
                    package.name().expect("an installed package has a name"),
                    package.clone(),
                )
            })
            .collect();
        let versions: BTreeMap<String, BTreeSet<String>> = scoped
            .iter()
            .map(|(name, _)| ((*name).to_owned(), BTreeSet::from(["1.0.0".to_owned()])))
            .collect();

        let mut fake = Fake::project();
        fake.root_package = Some(PackageEvidence::new(root_package));
        let mut fake = fake.scope("/p", ScopeLock::Supported(versions), &scoped);
        let graph = build(&mut fake, &[], true).unwrap();

        assert!(!graph.resolve.complete);
        assert_eq!(graph.resolve.nodes.len(), MAX_NODES);
        assert!(
            graph
                .resolve
                .issues
                .iter()
                .any(|issue| issue.code == "graph-budget-exceeded")
        );
        let node_ids: BTreeSet<&str> = graph
            .resolve
            .nodes
            .iter()
            .map(|node| node.id.as_str())
            .collect();
        let edges: Vec<&super::ResolveEdge> = graph
            .resolve
            .nodes
            .iter()
            .flat_map(|node| node.deps.iter())
            .collect();
        for edge in &edges {
            if let Some(pkg) = edge.pkg.as_deref() {
                assert!(
                    node_ids.contains(pkg),
                    "edge '{}' names an unprojected package '{pkg}'",
                    edge.name
                );
            }
        }
        assert!(
            edges.iter().any(|edge| edge.status != EdgeStatus::Resolved),
            "the refused edges must be reported unresolved"
        );
        assert_eq!(
            edges
                .iter()
                .filter(|edge| edge.status == EdgeStatus::Resolved)
                .count(),
            MAX_NODES - 1,
            "only the accepted installed nodes are resolved"
        );
    }
}
