//! Resource visibility: the dependency graph, the priority order, and the
//! merged answer.
//!
//! [`ResourceVisibility`] is the one answer to "which resources can a module in
//! this project see?". It is a **pure function of frozen inputs** — a
//! [`ResourceIndex`] and a [`ResourceDependencies`] map, both published by the
//! state owner on the snapshot's [`ConfigInputs`] — so it reads no file, starts
//! no process and depends on no protocol type. That is the whole reason the
//! dependency walk lives here rather than in the completion and definition
//! features: the walk happens once, on the index, and every consumer ranks
//! scopes against the result instead of walking the project graph again. The
//! `$r` protocol queries ([`crate::resources::query`]) and the config
//! `$type:name` queries ([`crate::resources::config_refs`]) answer through this
//! type, so a protocol answer and the shared model cannot disagree about which
//! declarations a module sees.
//!
//! # The priority order, stated once
//!
//! The merged scopes are ordered by **nearest declaration wins**, and the order
//! is a pure function of the declared dependency list:
//!
//! 1. the current module (distance 0), whose visible source sets come before
//!    its `src/main` layer (a name-specific source set overlays the base
//!    layer);
//! 2. its dependencies, by **distance** (a direct dependency before anything
//!    that dependency itself pulls in);
//! 3. within one distance, HSP (`module`) dependencies before installed HAR /
//!    ohpm (`package`) ones, then by name;
//! 4. `AppScope` last, always — a module or a dependency shadows an
//!    application-wide declaration.
//!
//! Nothing here reads a directory listing order, a `HashMap` iteration or a
//! file position to break a tie: the scope order is computed, the layer order
//! inside one scope is the **root order** the index recorded (the state owner
//! gives a module's visible source sets before its base root), and only the
//! *variant* order inside one root (`base` before qualifiers, then qualifier
//! name, then file, then position) comes from the index.
//!
//! # Shadowing
//!
//! A resource identity may be declared in more than one scope. The rule is
//! **nearest scope wins**: [`ResourceVisibility::resolve`] returns the first
//! `base` declaration in the order above, and every other visible declaration
//! of the same identity is a *shadow* ([`ResourceVisibility::shadowed`]), not
//! an error. HarmonyOS does not specify an order between two dependencies of
//! one module; the HSP-before-package rank above is this implementation's
//! stated tie-break, not a claim about the toolchain. Nor does it order two
//! source sets of one module against each other; they sort by target name, and
//! the whole priority is recorded in `docs/arkts-lsp-design.md`.
//!
//! # Incompleteness is honest
//!
//! A merged answer can always be *smaller* than the truth, and
//! [`VisibilityCompleteness`] says which. A missing dependency, a dependency
//! cycle, an exhausted budget and an incomplete index all produce
//! [`VisibilityCompleteness::Incomplete`] with a reason each. A truncated
//! answer is never presented as a complete one — a consumer that wants to say
//! "this is the full set" must ask [`ResourceVisibility::is_complete`].
//!
//! # What this does not model
//!
//! An installed package's *own* dependencies, `sys.*`, `$rawfile`, resource
//! references and rename are out of scope: the shapes they own fail closed here
//! rather than being guessed. Product source sets **are** modeled: only the
//! source sets the served product activates are indexed at all, so a resource
//! declared for another product is not merely ranked lower — it is absent from
//! every answer.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::base_db::InputView;
use crate::project::model::ProjectModel;

use super::index::{ResourceIndex, ScopeCoverage};
use super::model::{
    ResourceDecl, ResourceDependencyKind, ResourceId, ResourceKind, ResourceLimits, ResourceScope,
};

impl ResourceScope {
    /// Whether a declaration in this scope is visible from a referencing
    /// document in `module`.
    ///
    /// This is the **single** pre-dependency predicate: the scoped index
    /// accessors (`variants_in`, `resolve_in`, `names_of_in`, …) read it, and
    /// the dependency-merged [`ResourceVisibility`] answers the wider question
    /// over an explicit scope list whose first tier is this same module and
    /// whose last is `AppScope` — the predicate's own two tiers — so the two
    /// shapes agree on which scope owns a declaration and the merged answer
    /// never re-derives the rule.
    ///
    /// The rule is the pre-dependency one — the referencing document's own
    /// module plus `AppScope` — and `module = None` means "no module context",
    /// which sees `AppScope` only. A declared dependency is **not** visible
    /// here: it becomes visible only through [`ResourceVisibility`], which is
    /// what proves the dependency actually exists and was observed.
    pub fn visible_from(&self, module: Option<&str>) -> bool {
        match self {
            ResourceScope::AppScope => true,
            ResourceScope::Module(name) => module == Some(name.as_str()),
            ResourceScope::Dependency { .. } => false,
        }
    }

    /// The scope's stable name for ordering: a module's name, a dependency's
    /// package name. `AppScope` has none and never takes part in a dependency
    /// walk.
    fn identity(&self) -> &str {
        match self {
            ResourceScope::Module(name) => name,
            ResourceScope::Dependency { name, .. } => name,
            ResourceScope::AppScope => "",
        }
    }

    /// The scope's rank between two dependencies of one module.
    fn dependency_rank(&self) -> u8 {
        match self {
            ResourceScope::Module(_) => ResourceDependencyKind::Module.rank(),
            ResourceScope::Dependency { kind, .. } => kind.rank(),
            ResourceScope::AppScope => u8::MAX,
        }
    }
}

/// One declared dependency a module's resources are merged from.
///
/// A dependency is **declared**, not discovered: an HSP edge comes from
/// `build-profile.json5` / `module.json5`, an ohpm edge from
/// `oh-package.json5`. `resource_root` is `None` when the declaration does not
/// resolve — the HSP module is not one of this project's modules, or ohpm has
/// not installed the package — and a `None` is reported, never dropped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResourceDependency {
    pub kind: ResourceDependencyKind,
    /// The dependency's identity **as this project placed it**: a placed HSP
    /// edge carries the resolved module's real name (see
    /// [`ModuleDependency::name`](crate::project::model::ModuleDependency::name)),
    /// a package carries its installed name, and an unplaced declaration
    /// carries the spelling its manifest wrote.
    pub name: String,
    /// The dependency's resource root, or `None` when the declaration did not
    /// resolve to a directory.
    pub resource_root: Option<PathBuf>,
}

impl ResourceDependency {
    /// The scope whose declarations this dependency contributes.
    ///
    /// A **placed** HSP dependency is a module of this project, so it keeps
    /// [`ResourceScope::Module`] — keyed by the resolved module's real name, so
    /// the scope a declaration was indexed under and the scope a dependency
    /// resolves to cannot disagree. A declaration that placed no directory — an
    /// unplaced HSP edge, an uninstalled package — gets
    /// [`ResourceScope::Dependency`] instead: it must never borrow a module
    /// scope, because a module that merely shares a declared spelling owns
    /// different resources. Such a scope matches no indexed root, which is what
    /// makes the answer report it as not observed instead of complete.
    pub fn scope(&self) -> ResourceScope {
        match self.kind {
            ResourceDependencyKind::Module if self.resource_root.is_some() => {
                ResourceScope::Module(self.name.clone())
            }
            kind => ResourceScope::Dependency {
                kind,
                name: self.name.clone(),
            },
        }
    }
}

/// The frozen dependency map: every module's direct dependencies, resolved
/// once at load time.
///
/// Built by [`ResourceDependencies::of`] from a [`ProjectModel`] and an
/// [`InputView`] over the **published** inputs, so building it performs no IO.
/// The map is what a reload replaces: a new project or new manifest text yields
/// a new map, and the previous snapshot keeps the old one through its `Arc`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceDependencies {
    by_module: BTreeMap<String, Vec<ResourceDependency>>,
}

impl ResourceDependencies {
    /// The declared resource dependencies of every module of `project`,
    /// resolved through `view`.
    ///
    /// # Where the facts come from
    ///
    /// * **HSP** — [`ProjectModel::module_dependencies`] reads the two manifests
    ///   that declare them (`build-profile.json5` and each `module.json5`) and
    ///   resolves every edge against this project's own module list. The
    ///   dependency graph is *not* re-derived here: this module reads the
    ///   project model's answer and adds nothing to it.
    /// * **HAR / ohpm** — the names in [`ModuleModel::dependencies`](crate::project::model::ModuleModel),
    ///   resolved to an installed directory by
    ///   [`PackageIndex`], which is the one owner of the `oh_modules` layout. A
    ///   name no root installs keeps a `None` root rather than disappearing.
    ///
    /// `view` is the snapshot's frozen inputs on the query path, so a manifest
    /// or a listing a load never published simply contributes nothing here —
    /// the honest answer for "this was never observed", not a guess.
    pub fn of(project: &ProjectModel, view: &dyn InputView) -> ResourceDependencies {
        // One dependency graph, one projection: the resource
        // layer reads the plan's declared facts instead of deriving a second
        // declaration relation of its own. `optionalDependencies` stays out of
        // the projection, exactly as it stayed out of the historical merged
        // view, so no resource root appears that did not before.
        crate::analysis::dependency_plan::DependencyPlan::of(project, view).resource_dependencies()
    }

    /// The direct dependencies of `module`, in the merge order (HSP before
    /// package, then name). Empty for a module the map does not describe.
    pub fn of_module(&self, module: &str) -> &[ResourceDependency] {
        self.by_module.get(module).map_or(&[], Vec::as_slice)
    }

    /// Whether no module declares a dependency at all.
    pub fn is_empty(&self) -> bool {
        self.by_module
            .values()
            .all(|dependencies| dependencies.is_empty())
    }

    /// A map assembled directly, bypassing project resolution.
    ///
    /// The crate-internal constructor: the production fact is
    /// [`crate::analysis::dependency_plan::DependencyPlan::resource_dependencies`]'s
    /// projection of the one dependency graph, and a fixture that wants one
    /// exact graph (a budget probe, a synthetic cycle) states it by hand.
    pub(crate) fn from_map(by_module: BTreeMap<String, Vec<ResourceDependency>>) -> Self {
        ResourceDependencies { by_module }
    }
}

/// How much of the truth a merged visibility answer holds.
///
/// The rule every consumer inherits: an `Incomplete` answer is still useful —
/// the resources it does list are visible — but it is never the full set, and a
/// caller that needs the full set must fail closed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibilityCompleteness {
    /// Every scope the project declares was observed, walked to the end, and
    /// read within budget.
    Complete,
    /// Something was left out. [`Self::reasons`] names each thing.
    Incomplete { reasons: Vec<String> },
}

impl VisibilityCompleteness {
    pub fn is_complete(&self) -> bool {
        matches!(self, VisibilityCompleteness::Complete)
    }

    /// The reasons this answer is not the whole truth; empty for `Complete`.
    pub fn reasons(&self) -> &[String] {
        match self {
            VisibilityCompleteness::Incomplete { reasons } => reasons,
            VisibilityCompleteness::Complete => &[],
        }
    }

    /// A stable token for logs and result ids.
    pub fn token(&self) -> &'static str {
        match self {
            VisibilityCompleteness::Complete => "complete",
            VisibilityCompleteness::Incomplete { .. } => "incomplete",
        }
    }
}

/// One scope's place in the merge: how many dependency edges away it is and how
/// it sorts against another scope at the same distance.
type ScopeRank = (usize, u8, String);

/// The merged, priority-ordered answer to "what can this module see?".
///
/// Borrows the index it answers from, so a caller holds one snapshot's index
/// and gets answers that cannot outlive it.
#[derive(Debug, Clone)]
pub struct ResourceVisibility<'a> {
    index: &'a ResourceIndex,
    module: Option<String>,
    scopes: Vec<ResourceScope>,
    completeness: VisibilityCompleteness,
}

impl<'a> ResourceVisibility<'a> {
    /// The scopes visible from `module`, merged and ordered.
    ///
    /// Pure and total: no input panics it, and every reason the answer is not
    /// the whole truth lands in [`Self::completeness`].
    ///
    /// `module = None` is the no-module-context case and answers `AppScope`
    /// only — the pre-dependency rule, kept exactly as it was, because a caller
    /// with no document has no dependencies to prove either.
    pub fn new(
        index: &'a ResourceIndex,
        dependencies: &ResourceDependencies,
        module: Option<&str>,
        limits: &ResourceLimits,
    ) -> ResourceVisibility<'a> {
        let (scopes, completeness) = merge(index, dependencies, module, limits);
        ResourceVisibility {
            index,
            module: module.map(str::to_string),
            scopes,
            completeness,
        }
    }

    /// The module this answer is scoped to, or `None` for the `AppScope`-only
    /// shape.
    pub fn module(&self) -> Option<&str> {
        self.module.as_deref()
    }

    /// The index this answer merges scopes from.
    ///
    /// A query that answers through [`Self::variants`] or [`Self::names_of`]
    /// still has to render a declaration — read its published text — and this
    /// is the only sanctioned way to hold the borrowed index: the raw
    /// module-agnostic accessors on the returned value must not be projected as
    /// a user-facing location (see the module docs of [`super::index`]), and the
    /// duplicate facts a report publishes come from
    /// [`Self::duplicate_declarations`], never from
    /// [`ResourceIndex::duplicate_declarations`] directly.
    pub fn index(&self) -> &'a ResourceIndex {
        self.index
    }

    /// The visible scopes, in the merge order: current module, dependencies by
    /// distance, then `AppScope`.
    pub fn scopes(&self) -> &[ResourceScope] {
        &self.scopes
    }

    /// How much of the truth this answer holds.
    pub fn completeness(&self) -> &VisibilityCompleteness {
        &self.completeness
    }

    /// Whether this answer is the full visible set.
    pub fn is_complete(&self) -> bool {
        self.completeness.is_complete()
    }

    /// Whether the frozen table published the scope this query starts from.
    ///
    /// The query's own scope is the first visible scope: its module, or
    /// `AppScope` when the caller has no module context. This is **coverage,
    /// not a cache result**: the table is never rebuilt for a request, and
    /// `Unobserved` does not mean the load failed — a module that legitimately
    /// declares no resources publishes no root either.
    ///
    /// [`Self::completeness`] does not include this gap. The merge only checks
    /// the declared dependency scopes, because the index cannot tell "the load
    /// never observed this module" from "this module has no resources"; the
    /// completion account reports `Unobserved` directly instead.
    pub fn scope_coverage(&self) -> ScopeCoverage {
        let origin = self
            .scopes
            .first()
            .expect("a visibility answer always starts from its own scope");
        if self.index.has_root(origin) {
            ScopeCoverage::Covered
        } else {
            ScopeCoverage::Unobserved
        }
    }

    /// The visible declarations of `id`, in merge order: for each scope in
    /// [`Self::scopes`], the order the index recorded — `base` before
    /// qualifiers, then the nearer resource root before the farther one, then
    /// qualifier name, file and source position.
    ///
    /// The **root order** is what makes a source set overlay `src/main`: the
    /// state owner gives a module's visible source-set roots before its base
    /// root, and this method preserves that order rather than re-sorting by
    /// path (which would let a file name decide a layer's priority). Sorting
    /// here would also break the "nearest declaration wins" rule the merge is
    /// built on, so the order is taken as the index published it.
    pub fn variants(&self, id: &ResourceId) -> Vec<&'a ResourceDecl> {
        let all = self.index.variants(id);
        let mut merged: Vec<&'a ResourceDecl> = Vec::with_capacity(all.len());
        for scope in &self.scopes {
            merged.extend(
                all.iter()
                    .copied()
                    .filter(|declaration| &declaration.scope == scope),
            );
        }
        merged
    }

    /// The declaration `id` resolves to: the nearest scope's `base`
    /// declaration, or — when no visible scope declares a `base` variant — the
    /// first visible declaration in merge order.
    ///
    /// This is the **shadowing rule**: the first entry of
    /// [`Self::variants`]. It never depends on which scope's file the index
    /// happened to read first.
    pub fn resolve(&self, id: &ResourceId) -> Option<&'a ResourceDecl> {
        let variants = self.variants(id);
        variants
            .iter()
            .find(|declaration| declaration.is_base())
            .copied()
            .or_else(|| variants.first().copied())
    }

    /// The visible declarations `id` resolves **away** from: everything after
    /// the one [`Self::resolve`] picked.
    ///
    /// A shadowed declaration is not an error — a dependency and the current
    /// module may legitimately declare the same identity — but a caller that
    /// needs to say "the module overrides this" reads it here rather than
    /// re-deriving the priority.
    pub fn shadowed(&self, id: &ResourceId) -> Vec<&'a ResourceDecl> {
        let resolved = self.resolve(id);
        self.variants(id)
            .into_iter()
            .filter(|declaration| Some(*declaration) != resolved)
            .collect()
    }

    /// The index's published duplicate declarations that this answer's scopes
    /// actually merge, in the index's stable order.
    ///
    /// [`ResourceIndex::duplicate_declarations`] is the **module-agnostic**
    /// index view: every duplicate the build saw, in every scope. One file's
    /// resource half must not publish another module's duplicate as a fact
    /// about that document, so this scoped shape is the only one
    /// the `$r` duplicate diagnostic may read: a declaration whose scope is not
    /// in [`Self::scopes`] is not visible from here, exactly as its identity is
    /// not in [`Self::names_of`]. There is no whole-index fallback — a caller
    /// with no module context reads `AppScope` alone, so it gets exactly
    /// `AppScope`'s duplicates (the pre-dependency rule
    /// [`ResourceScope::visible_from`] already states for every other query),
    /// and an [`Self::completeness`] of `Incomplete` still says the merged set
    /// may be short: a truncation can drop a duplicate, never invent one.
    pub fn duplicate_declarations(&self) -> Vec<&'a ResourceDecl> {
        self.index
            .duplicate_declarations()
            .iter()
            .filter(|declaration| self.scopes.contains(&declaration.scope))
            .collect()
    }

    /// The names of `kind` that are visible, with their visible declaration
    /// counts, in stable name order. A name no visible scope declares is
    /// absent, so completion cannot offer it.
    pub fn names_of(&self, kind: ResourceKind) -> Vec<(String, usize)> {
        self.names_of_accounted(kind).0
    }

    /// [`Self::names_of`] with the number of declarations of `kind` this answer
    /// withheld because their scope is not visible.
    ///
    /// The count is taken in the same pass as the visibility filter: it is that
    /// gate's own rejection count, not a second enumeration.
    pub(crate) fn names_of_accounted(&self, kind: ResourceKind) -> (Vec<(String, usize)>, usize) {
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut hidden = 0usize;
        for declaration in self.index.declarations() {
            if declaration.id.kind != kind {
                continue;
            }
            if !self.scopes.contains(&declaration.scope) {
                hidden += 1;
                continue;
            }
            *counts.entry(declaration.id.name.clone()).or_default() += 1;
        }
        (counts.into_iter().collect(), hidden)
    }

    /// Every visible declaration, in merge order: kind, then name, then
    /// [`Self::variants`].
    ///
    /// This is the merged **set** a consumer that has no single identity in mind
    /// (a resource catalogue, a workspace-wide listing) reads.
    pub fn visible_declarations(&self) -> Vec<&'a ResourceDecl> {
        let mut merged = Vec::new();
        for kind in ResourceKind::ALL {
            let mut names: BTreeSet<String> = BTreeSet::new();
            for declaration in self.index.declarations() {
                if declaration.id.kind == *kind && self.scopes.contains(&declaration.scope) {
                    names.insert(declaration.id.name.clone());
                }
            }
            for name in names {
                let id = ResourceId::new(*kind, name);
                merged.extend(self.variants(&id));
            }
        }
        merged
    }
}

/// Merge the visible scopes for `module` and say how much of the truth the
/// answer holds.
fn merge(
    index: &ResourceIndex,
    dependencies: &ResourceDependencies,
    module: Option<&str>,
    limits: &ResourceLimits,
) -> (Vec<ResourceScope>, VisibilityCompleteness) {
    let mut reasons: BTreeSet<String> = BTreeSet::new();
    if let Some(completeness) = index_reason(index) {
        reasons.extend(completeness);
    }

    let Some(module) = module else {
        return (vec![ResourceScope::AppScope], completeness_from(reasons));
    };

    let origin = ResourceScope::Module(module.to_string());
    let mut found = walk(dependencies, &origin, limits, &mut reasons);
    // A scope the load never observed contributes nothing, and the answer must
    // say so rather than quietly present the rest as the whole truth.
    for (scope, _distance) in &found {
        if !index.has_root(scope) {
            reasons.insert(format!(
                "declared dependency {} was not observed, so its resources are unknown",
                scope.display()
            ));
        }
    }
    found.sort_by(|left, right| {
        let left_key: ScopeRank = (
            left.1,
            left.0.dependency_rank(),
            left.0.identity().to_string(),
        );
        let right_key: ScopeRank = (
            right.1,
            right.0.dependency_rank(),
            right.0.identity().to_string(),
        );
        left_key.cmp(&right_key)
    });

    let mut scopes = Vec::with_capacity(found.len() + 2);
    scopes.push(origin);
    scopes.extend(found.into_iter().map(|(scope, _distance)| scope));
    // `AppScope` is the last tier for every answer: a module or a dependency
    // shadows an application-wide declaration.
    scopes.push(ResourceScope::AppScope);
    (scopes, completeness_from(reasons))
}

/// A scope the walk found, with the distance it was reached at.
type FoundScope = (ResourceScope, usize);

/// One dependency edge the walk is about to follow, with the scope it reached
/// from: `(rank, name, scope, parent)`.
type Candidate = (u8, String, ResourceScope, ResourceScope);

/// Walk the declared dependency graph from `origin` and return the scopes it
/// reaches with their nearest distance.
///
/// Breadth-first by dependency distance, and within one distance in the merge
/// order (HSP before package, then name). That ordering is what makes the
/// budget meaningful: [`ResourceLimits::max_dependency_scopes`] drops the
/// **lowest-priority** dependencies, not whichever one the traversal happened to
/// reach first, so the same project always loses the same scopes.
///
/// # Termination
///
/// A scope already reached is not walked twice, and the walk is bounded by both
/// budgets. A cycle terminates through the **recorded chain**: each scope keeps
/// the parent that first reached it, and an edge back into that chain is a back
/// edge — a real cycle in a real path — which is recorded and not followed.
///
/// [`ResourceLimits::max_dependency_scopes`]: super::ResourceLimits::max_dependency_scopes
fn walk(
    dependencies: &ResourceDependencies,
    origin: &ResourceScope,
    limits: &ResourceLimits,
    reasons: &mut BTreeSet<String>,
) -> Vec<FoundScope> {
    let mut found: BTreeMap<ResourceScope, usize> = BTreeMap::new();
    // The root of every chain is its own parent, so "is this an ancestor?" has a
    // terminating answer for the origin itself.
    let mut parents: BTreeMap<ResourceScope, ResourceScope> = BTreeMap::new();
    parents.insert(origin.clone(), origin.clone());
    let mut frontier = vec![origin.clone()];
    let mut distance = 0usize;
    while !frontier.is_empty() {
        let candidates = candidates_at(dependencies, &frontier, &found, &parents, reasons);
        if candidates.is_empty() {
            break;
        }
        if distance >= limits.max_dependency_depth {
            reasons.insert(format!(
                "stopped at the dependency depth budget ({}) with {} more dependenc{} to follow",
                limits.max_dependency_depth,
                candidates.len(),
                if candidates.len() == 1 { "y" } else { "ies" }
            ));
            break;
        }
        let mut next: Vec<ResourceScope> = Vec::new();
        for (_, _, scope, parent) in candidates {
            // Another scope of this same level already reached it: keep the one
            // edge that comes first in the merge order and stop there.
            if found.contains_key(&scope) {
                continue;
            }
            if found.len() >= limits.max_dependency_scopes {
                reasons.insert(format!(
                    "stopped at the {} dependency scope budget",
                    limits.max_dependency_scopes
                ));
                continue;
            }
            found.insert(scope.clone(), distance + 1);
            parents.insert(scope.clone(), parent);
            next.push(scope);
        }
        frontier = next;
        distance += 1;
    }
    found.into_iter().collect()
}

/// The edges one distance level would follow, in the merge order, with the
/// back edges of the recorded chains already reported and removed.
fn candidates_at(
    dependencies: &ResourceDependencies,
    frontier: &[ResourceScope],
    found: &BTreeMap<ResourceScope, usize>,
    parents: &BTreeMap<ResourceScope, ResourceScope>,
    reasons: &mut BTreeSet<String>,
) -> Vec<Candidate> {
    let mut candidates: Vec<Candidate> = Vec::new();
    for scope in frontier {
        // Only a module of this project declares dependencies of its own; an
        // installed package's own graph is not modeled (see the module docs).
        let Some(name) = scope.module_name() else {
            continue;
        };
        for dependency in dependencies.of_module(name) {
            let next = dependency.scope();
            if is_ancestor(parents, scope, &next) {
                reasons.insert(format!(
                    "dependency cycle: {} -> {} is a back edge",
                    scope.display(),
                    next.display()
                ));
                continue;
            }
            if found.contains_key(&next) {
                continue;
            }
            candidates.push((
                next.dependency_rank(),
                next.identity().to_string(),
                next,
                scope.clone(),
            ));
        }
    }
    candidates.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    candidates
}

/// Whether `candidate` is on the recorded chain that reaches `scope`.
fn is_ancestor(
    parents: &BTreeMap<ResourceScope, ResourceScope>,
    scope: &ResourceScope,
    candidate: &ResourceScope,
) -> bool {
    let mut cursor = scope.clone();
    loop {
        if &cursor == candidate {
            return true;
        }
        let Some(parent) = parents.get(&cursor) else {
            return false;
        };
        if parent == &cursor {
            return false;
        }
        cursor = parent.clone();
    }
}

/// The index's own incompleteness, spelled as visibility reasons.
fn index_reason(index: &ResourceIndex) -> Option<Vec<String>> {
    let completeness = index.completeness();
    if completeness.is_complete() {
        return None;
    }
    let mut reasons = vec![format!(
        "resource index completeness: {}",
        completeness.token()
    )];
    reasons.extend(
        completeness
            .reasons()
            .iter()
            .take(ReasonBudget::PER_SOURCE)
            .cloned(),
    );
    Some(reasons)
}

/// How many reasons of one kind a single answer spells out, so a pathological
/// project cannot turn one answer into a wall of text. The overflow is itself a
/// reason, so a truncated reason list is never silent.
struct ReasonBudget;

impl ReasonBudget {
    const PER_SOURCE: usize = 8;
    const TOTAL: usize = 32;
}

/// The completeness value for a collected reason set.
///
/// The reasons are a [`BTreeSet`], so the order they come out in is the same for
/// the same facts however the walk reached them — a dependency graph is not a
/// place where "whatever the traversal happened to do" may decide an answer.
fn completeness_from(reasons: BTreeSet<String>) -> VisibilityCompleteness {
    if reasons.is_empty() {
        return VisibilityCompleteness::Complete;
    }
    let total = reasons.len();
    let mut ordered: Vec<String> = reasons.into_iter().collect();
    if ordered.len() > ReasonBudget::TOTAL {
        ordered.truncate(ReasonBudget::TOTAL);
        ordered.push(format!(
            "{} further reasons were not spelled out",
            total - ReasonBudget::TOTAL
        ));
    }
    VisibilityCompleteness::Incomplete { reasons: ordered }
}
#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::sync::Arc;

    use super::*;
    use crate::base_db::DirListing;
    use crate::project::SdkVersions;
    use crate::project::model::ModuleModel;
    use crate::resources::index::{ResourceInputs, build_index};
    use crate::resources::model::ResourceRoot;
    use crate::text::LanguageKind;

    const ROOT: &str = "/p";

    /// A frozen-input view over the published table: the only thing
    /// [`ResourceDependencies::of`] and [`ProjectModel::module_dependencies`]
    /// read, exactly as a query reads them.
    #[derive(Debug, Default)]
    struct Frozen {
        texts: BTreeMap<PathBuf, Arc<str>>,
        dirs: BTreeMap<PathBuf, DirListing>,
    }

    impl Frozen {
        fn file(&mut self, path: &str, text: &str) -> &mut Frozen {
            self.texts.insert(PathBuf::from(path), Arc::from(text));
            self
        }

        fn listing(&mut self, path: &str, dirs: &[&str]) -> &mut Frozen {
            self.dirs.insert(
                PathBuf::from(path),
                DirListing::new(
                    Vec::new(),
                    dirs.iter().map(PathBuf::from).collect(),
                    Vec::new(),
                ),
            );
            self
        }
    }

    impl InputView for Frozen {
        fn dir(&self, dir: &Path) -> Option<DirListing> {
            self.dirs.get(dir).cloned()
        }

        fn text(&self, file: &Path) -> Option<Arc<str>> {
            self.texts.get(file).cloned()
        }

        fn held_text(&self, file: &Path) -> Option<Arc<str>> {
            self.texts.get(file).cloned()
        }
    }

    fn module(name: &str, packages: &[&str]) -> ModuleModel {
        ModuleModel {
            name: name.to_string(),
            root: PathBuf::from(ROOT).join(name),
            source_root: PathBuf::from(ROOT).join(name).join("src/main/ets"),
            language: LanguageKind::ArkTs,
            dependencies: packages
                .iter()
                .map(|package| (package.to_string(), "1.0.0".to_string()))
                .collect(),
            oh_modules_roots: vec![PathBuf::from(ROOT).join(name).join("oh_modules")],
            sdk: None,
        }
    }

    fn project(modules: Vec<ModuleModel>) -> ProjectModel {
        ProjectModel {
            effective: Default::default(),
            root: PathBuf::from(ROOT),
            workspace_uri: "file:///p".to_string(),
            modules,
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "test".to_string(),
        }
    }

    /// The HSP dependencies `owner` declares the `module.json5` way.
    fn hsp(view: &mut Frozen, owner: &str, targets: &[&str]) {
        let declared = targets
            .iter()
            .map(|target| format!("{{ \"moduleName\": \"{target}\" }}"))
            .collect::<Vec<_>>()
            .join(", ");
        view.file(
            &format!("{ROOT}/{owner}/src/main/module.json5"),
            &format!("{{ \"name\": \"{owner}\", \"dependencies\": [{declared}] }}"),
        );
    }

    /// The HSP dependencies `owner` declares the `build-profile.json5` way.
    fn hsp_by_path(view: &mut Frozen, owner: &str, targets: &[&str]) {
        let declared = targets
            .iter()
            .map(|target| format!("{{ \"srcPath\": \"./{target}\" }}"))
            .collect::<Vec<_>>()
            .join(", ");
        let text = format!(
            "{{ \"modules\": [{{ \"name\": \"{owner}\", \"srcPath\": \"./{owner}\", \
             \"dependencies\": [{declared}] }}] }}"
        );
        view.file(&format!("{ROOT}/build-profile.json5"), &text);
    }

    fn module_scope(name: &str) -> ResourceScope {
        ResourceScope::Module(name.to_string())
    }

    fn package_scope(name: &str) -> ResourceScope {
        ResourceScope::Dependency {
            kind: ResourceDependencyKind::Package,
            name: name.to_string(),
        }
    }

    fn root(dir: &str, scope: ResourceScope) -> ResourceRoot {
        ResourceRoot {
            dir: PathBuf::from(dir),
            scope,
        }
    }

    /// An index over one `base/element/string.json` declaration per
    /// `(root directory, resource name)` pair.
    fn index_of(roots: &[ResourceRoot], entries: &[(&str, &str)]) -> ResourceIndex {
        let mut names: BTreeMap<String, Vec<&str>> = BTreeMap::new();
        for (dir, name) in entries {
            names.entry((*dir).to_string()).or_default().push(name);
        }
        let mut files: BTreeMap<PathBuf, Arc<str>> = BTreeMap::new();
        let mut directories = BTreeSet::new();
        for published in roots {
            directories.insert(published.dir.clone());
        }
        for (dir, names) in names {
            let array = names
                .iter()
                .map(|name| format!("{{ \"name\": \"{name}\", \"value\": \"v\" }}"))
                .collect::<Vec<_>>()
                .join(", ");
            files.insert(
                PathBuf::from(&dir).join("base/element/string.json"),
                Arc::from(format!("{{ \"string\": [{array}] }}")),
            );
            directories.insert(PathBuf::from(&dir).join("base/element"));
        }
        build_index(
            &ResourceInputs {
                roots: roots.to_vec(),
                files,
                directories,
                degraded: Vec::new(),
                sys: None,
            },
            &ResourceLimits::default(),
        )
    }

    fn string_id(name: &str) -> ResourceId {
        ResourceId::new(ResourceKind::String, name)
    }

    // ------------------------------------------------------ the merge order

    #[test]
    fn the_merge_order_is_the_module_then_dependencies_by_distance_then_appscope() {
        let mut view = Frozen::default();
        hsp(&mut view, "entry", &["library"]);
        hsp(&mut view, "library", &["shared"]);
        view.listing(
            &format!("{ROOT}/entry/oh_modules"),
            &["/p/entry/oh_modules/@ohos"],
        );
        view.listing(
            &format!("{ROOT}/entry/oh_modules/@ohos"),
            &["/p/entry/oh_modules/@ohos/ui"],
        );
        let project = project(vec![
            module("entry", &["@ohos/ui"]),
            module("library", &[]),
            module("shared", &[]),
        ]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let index = index_of(
            &[
                root("/p/entry", module_scope("entry")),
                root("/p/library", module_scope("library")),
                root("/p/shared", module_scope("shared")),
                root("/p/AppScope", ResourceScope::AppScope),
                root("/p/entry/oh_modules/@ohos/ui", package_scope("@ohos/ui")),
            ],
            &[
                ("/p/entry", "from_entry"),
                ("/p/library", "from_library"),
                ("/p/shared", "from_shared"),
                ("/p/AppScope", "from_app"),
                ("/p/entry/oh_modules/@ohos/ui", "from_package"),
            ],
        );

        let visibility = ResourceVisibility::new(&index, &dependencies, Some("entry"), &limits());
        assert_eq!(
            visibility.scopes(),
            [
                module_scope("entry"),
                module_scope("library"),
                package_scope("@ohos/ui"),
                module_scope("shared"),
                ResourceScope::AppScope,
            ],
            "distance first, then HSP before HAR, then name; AppScope last"
        );
        assert!(visibility.is_complete(), "{:?}", visibility.completeness());
        for name in [
            "from_entry",
            "from_library",
            "from_shared",
            "from_app",
            "from_package",
        ] {
            assert!(
                visibility.resolve(&string_id(name)).is_some(),
                "{name} is visible from entry"
            );
        }
    }

    #[test]
    fn the_merge_order_does_not_depend_on_the_order_the_manifests_declare() {
        let mut forward = Frozen::default();
        hsp(&mut forward, "entry", &["library", "shared"]);
        let mut backward = Frozen::default();
        backward.file(
            &format!("{ROOT}/entry/src/main/module.json5"),
            "{ \"name\": \"entry\", \"dependencies\": [\
             { \"moduleName\": \"shared\" }, { \"moduleName\": \"library\" }] }",
        );
        let project = project(vec![
            module("entry", &[]),
            module("library", &[]),
            module("shared", &[]),
        ]);
        assert_eq!(
            ResourceDependencies::of(&project, &forward),
            ResourceDependencies::of(&project, &backward),
            "the map is sorted, not document order"
        );
    }

    #[test]
    fn a_package_dependency_needs_no_module_of_its_own() {
        let mut view = Frozen::default();
        view.listing(
            &format!("{ROOT}/entry/oh_modules"),
            &["/p/entry/oh_modules/@ohos"],
        );
        view.listing(
            &format!("{ROOT}/entry/oh_modules/@ohos"),
            &["/p/entry/oh_modules/@ohos/ui"],
        );
        let project = project(vec![module("entry", &["@ohos/ui"])]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let edges = dependencies.of_module("entry");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].kind, ResourceDependencyKind::Package);
        assert_eq!(
            edges[0].resource_root,
            Some(PathBuf::from(
                "/p/entry/oh_modules/@ohos/ui/src/main/resources"
            )),
            "a HAR package's resources sit under the installed module layout"
        );
        assert_eq!(edges[0].scope(), package_scope("@ohos/ui"));
    }

    // ---------------------------------------------------------- shadowing

    #[test]
    fn the_nearest_scope_wins_and_the_shadowed_declarations_are_named() {
        let mut view = Frozen::default();
        hsp(&mut view, "entry", &["library"]);
        let project = project(vec![module("entry", &[]), module("library", &[])]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let index = index_of(
            &[
                root("/p/entry", module_scope("entry")),
                root("/p/library", module_scope("library")),
                root("/p/AppScope", ResourceScope::AppScope),
            ],
            &[
                ("/p/entry", "title"),
                ("/p/library", "title"),
                ("/p/AppScope", "title"),
            ],
        );
        let visibility = ResourceVisibility::new(&index, &dependencies, Some("entry"), &limits());
        let resolved = visibility
            .resolve(&string_id("title"))
            .expect("a declaration");
        assert_eq!(resolved.scope, module_scope("entry"));
        assert_eq!(
            resolved.file,
            PathBuf::from("/p/entry/base/element/string.json")
        );
        let shadowed: Vec<String> = visibility
            .shadowed(&string_id("title"))
            .iter()
            .map(|declaration| declaration.file.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            shadowed
                .iter()
                .map(|path| path.replace('\\', "/"))
                .collect::<Vec<_>>(),
            [
                "/p/library/base/element/string.json".to_string(),
                "/p/AppScope/base/element/string.json".to_string()
            ],
            "the dependency and the app scope are both shadowed, in merge order"
        );
        assert!(
            index.duplicate_declarations().is_empty(),
            "the same identity in two scopes is a merge, not a conflict"
        );
    }

    #[test]
    fn the_shadow_does_not_follow_the_order_the_index_read_the_files_in() {
        // The same three declarations, published in the opposite root order:
        // the answer must not move with it.
        let mut view = Frozen::default();
        hsp(&mut view, "entry", &["library"]);
        let project = project(vec![module("entry", &[]), module("library", &[])]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let forwards = index_of(
            &[
                root("/p/entry", module_scope("entry")),
                root("/p/library", module_scope("library")),
                root("/p/AppScope", ResourceScope::AppScope),
            ],
            &[
                ("/p/entry", "title"),
                ("/p/library", "title"),
                ("/p/AppScope", "title"),
            ],
        );
        let backwards = index_of(
            &[
                root("/p/AppScope", ResourceScope::AppScope),
                root("/p/library", module_scope("library")),
                root("/p/entry", module_scope("entry")),
            ],
            &[
                ("/p/AppScope", "title"),
                ("/p/library", "title"),
                ("/p/entry", "title"),
            ],
        );
        let resolve = |index: &ResourceIndex| {
            ResourceVisibility::new(index, &dependencies, Some("entry"), &limits())
                .resolve(&string_id("title"))
                .map(|declaration| declaration.file.clone())
        };
        assert_eq!(
            resolve(&forwards),
            Some(PathBuf::from("/p/entry/base/element/string.json"))
        );
        assert_eq!(resolve(&forwards), resolve(&backwards));
    }

    #[test]
    fn a_source_set_root_overlays_the_base_root_of_the_same_module() {
        // Two roots of **one** module scope: the caller's root order is the
        // layer order, so the source set listed first overlays `src/main`. The
        // paths sort the other way (`src/main` < `src/tablet`), so a path sort
        // would resolve the base layer and lose the product's declaration —
        // which is exactly why `variants` preserves the published root order
        // instead of re-sorting.
        let index = index_of(
            &[
                root("/p/entry/src/tablet/resources", module_scope("entry")),
                root("/p/entry/src/main/resources", module_scope("entry")),
            ],
            &[
                ("/p/entry/src/tablet/resources", "title"),
                ("/p/entry/src/main/resources", "title"),
            ],
        );
        let visibility = ResourceVisibility::new(
            &index,
            &ResourceDependencies::default(),
            Some("entry"),
            &limits(),
        );
        assert_eq!(
            visibility
                .variants(&string_id("title"))
                .iter()
                .map(|declaration| declaration.file.clone())
                .collect::<Vec<_>>(),
            [
                PathBuf::from("/p/entry/src/tablet/resources/base/element/string.json"),
                PathBuf::from("/p/entry/src/main/resources/base/element/string.json"),
            ],
            "the source set's variant comes before the base layer's"
        );
        assert_eq!(
            visibility
                .resolve(&string_id("title"))
                .map(|declaration| declaration.file.clone()),
            Some(PathBuf::from(
                "/p/entry/src/tablet/resources/base/element/string.json"
            )),
            "the nearer root wins"
        );
    }

    #[test]
    fn a_farther_scope_declaring_only_a_qualifier_never_beats_the_nearer_base() {
        let mut view = Frozen::default();
        hsp(&mut view, "entry", &["library"]);
        let project = project(vec![module("entry", &[]), module("library", &[])]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let files = BTreeMap::from([
            (
                PathBuf::from("/p/library/en_US/element/string.json"),
                Arc::from("{ \"string\": [ { \"name\": \"title\", \"value\": \"q\" } ] }"),
            ),
            (
                PathBuf::from("/p/entry/base/element/string.json"),
                Arc::from("{ \"string\": [ { \"name\": \"title\", \"value\": \"b\" } ] }"),
            ),
        ]);
        let index = build_index(
            &ResourceInputs {
                roots: vec![
                    root("/p/entry", module_scope("entry")),
                    root("/p/library", module_scope("library")),
                ],
                files,
                directories: BTreeSet::new(),
                degraded: Vec::new(),
                sys: None,
            },
            &ResourceLimits::default(),
        );
        let visibility = ResourceVisibility::new(&index, &dependencies, Some("entry"), &limits());
        let resolved = visibility
            .resolve(&string_id("title"))
            .expect("a declaration");
        assert!(
            resolved.is_base(),
            "the nearer scope's base declaration wins over the farther scope's qualifier"
        );
    }

    // ------------------------------------------------------ incompleteness

    /// Coverage of the query's own scope is reported by the completion account,
    /// not by [`ResourceVisibility::completeness`]: the merge cannot tell "the
    /// load never observed this module" from "this module has no resources", so
    /// an unobserved origin stays `Complete`.
    #[test]
    fn an_unobserved_origin_is_not_visibility_incompleteness() {
        let index = index_of(
            &[root("/p/entry", module_scope("entry"))],
            &[("/p/entry", "a")],
        );
        let visibility = ResourceVisibility::new(
            &index,
            &ResourceDependencies::default(),
            Some("ghost"),
            &limits(),
        );
        assert_eq!(visibility.scope_coverage(), ScopeCoverage::Unobserved);
        assert!(
            visibility.is_complete(),
            "completeness checks declared dependencies, not origin coverage"
        );
    }

    #[test]
    fn a_dependency_the_index_never_saw_is_incomplete() {
        let mut view = Frozen::default();
        hsp(&mut view, "entry", &["missing"]);
        let project = project(vec![module("entry", &[]), module("missing", &[])]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let index = index_of(
            &[root("/p/entry", module_scope("entry"))],
            &[("/p/entry", "a")],
        );
        let visibility = ResourceVisibility::new(&index, &dependencies, Some("entry"), &limits());
        assert!(
            !visibility.is_complete(),
            "a declared dependency that contributed nothing is a gap, not an empty set"
        );
        let reasons = visibility.completeness().reasons();
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains("module missing") && reason.contains("not observed")),
            "{reasons:?}"
        );
        assert_eq!(visibility.completeness().token(), "incomplete");
    }

    #[test]
    fn a_declared_package_that_is_not_installed_is_incomplete() {
        let mut view = Frozen::default();
        view.listing(&format!("{ROOT}/entry/oh_modules"), &[]);
        let project = project(vec![module("entry", &["@ohos/absent"])]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let index = index_of(
            &[root("/p/entry", module_scope("entry"))],
            &[("/p/entry", "a")],
        );
        let visibility = ResourceVisibility::new(&index, &dependencies, Some("entry"), &limits());
        assert!(!visibility.is_complete());
        let reasons = visibility.completeness().reasons();
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains("har @ohos/absent")),
            "{reasons:?}"
        );
    }

    #[test]
    fn a_cycle_terminates_and_is_reported_instead_of_walked_forever() {
        let mut view = Frozen::default();
        hsp(&mut view, "entry", &["library"]);
        hsp(&mut view, "library", &["entry"]);
        let project = project(vec![module("entry", &[]), module("library", &[])]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let index = index_of(
            &[
                root("/p/entry", module_scope("entry")),
                root("/p/library", module_scope("library")),
            ],
            &[("/p/entry", "a"), ("/p/library", "b")],
        );
        let visibility = ResourceVisibility::new(&index, &dependencies, Some("entry"), &limits());
        assert_eq!(
            visibility.scopes(),
            [
                module_scope("entry"),
                module_scope("library"),
                ResourceScope::AppScope
            ]
        );
        let reasons = visibility.completeness().reasons();
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains("dependency cycle")),
            "{reasons:?}"
        );
        assert!(!visibility.is_complete());
    }

    #[test]
    fn a_diamond_is_not_a_cycle() {
        let mut view = Frozen::default();
        hsp(&mut view, "entry", &["library", "feature"]);
        hsp(&mut view, "library", &["shared"]);
        hsp(&mut view, "feature", &["shared"]);
        let project = project(vec![
            module("entry", &[]),
            module("library", &[]),
            module("feature", &[]),
            module("shared", &[]),
        ]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let index = index_of(
            &[
                root("/p/entry", module_scope("entry")),
                root("/p/library", module_scope("library")),
                root("/p/feature", module_scope("feature")),
                root("/p/shared", module_scope("shared")),
            ],
            &[
                ("/p/entry", "a"),
                ("/p/library", "b"),
                ("/p/feature", "c"),
                ("/p/shared", "d"),
            ],
        );
        let visibility = ResourceVisibility::new(&index, &dependencies, Some("entry"), &limits());
        assert_eq!(
            visibility.scopes(),
            [
                module_scope("entry"),
                module_scope("feature"),
                module_scope("library"),
                module_scope("shared"),
                ResourceScope::AppScope,
            ],
            "the shared scope is reached once, at its nearest distance; two \
             dependencies of one module sort by name, not by traversal order"
        );
        assert!(visibility.is_complete(), "{:?}", visibility.completeness());
    }

    #[test]
    fn an_exhausted_scope_budget_is_incomplete_and_stops_the_walk() {
        let mut view = Frozen::default();
        hsp(&mut view, "entry", &["library", "feature"]);
        let project = project(vec![
            module("entry", &[]),
            module("library", &[]),
            module("feature", &[]),
        ]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let index = index_of(
            &[
                root("/p/entry", module_scope("entry")),
                root("/p/library", module_scope("library")),
                root("/p/feature", module_scope("feature")),
            ],
            &[("/p/entry", "a"), ("/p/library", "b"), ("/p/feature", "c")],
        );
        let bounded = ResourceLimits {
            max_dependency_scopes: 1,
            ..ResourceLimits::default()
        };
        let visibility = ResourceVisibility::new(&index, &dependencies, Some("entry"), &bounded);
        assert_eq!(
            visibility.scopes(),
            [
                module_scope("entry"),
                module_scope("feature"),
                ResourceScope::AppScope
            ],
            "the scope budget drops the lower-priority dependency, not the \
             first one the walk happened to reach"
        );
        assert!(!visibility.is_complete());
        let reasons = visibility.completeness().reasons();
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains("dependency scope budget")),
            "{reasons:?}"
        );
    }

    #[test]
    fn an_exhausted_depth_budget_keeps_only_the_direct_dependencies() {
        let mut view = Frozen::default();
        hsp(&mut view, "entry", &["library"]);
        hsp(&mut view, "library", &["shared"]);
        let project = project(vec![
            module("entry", &[]),
            module("library", &[]),
            module("shared", &[]),
        ]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let index = index_of(
            &[
                root("/p/entry", module_scope("entry")),
                root("/p/library", module_scope("library")),
                root("/p/shared", module_scope("shared")),
            ],
            &[("/p/entry", "a"), ("/p/library", "b"), ("/p/shared", "c")],
        );
        let direct_only = ResourceLimits {
            max_dependency_depth: 1,
            ..ResourceLimits::default()
        };
        let visibility =
            ResourceVisibility::new(&index, &dependencies, Some("entry"), &direct_only);
        assert_eq!(
            visibility.scopes(),
            [
                module_scope("entry"),
                module_scope("library"),
                ResourceScope::AppScope
            ]
        );
        assert!(
            visibility.resolve(&string_id("c")).is_none(),
            "the depth budget keeps the transitive declaration out"
        );
        let reasons = visibility.completeness().reasons();
        assert!(
            reasons
                .iter()
                .any(|reason| reason.contains("dependency depth budget")),
            "{reasons:?}"
        );
    }

    #[test]
    fn an_incomplete_index_makes_every_answer_incomplete() {
        let project = project(vec![module("entry", &[])]);
        let dependencies = ResourceDependencies::of(&project, &Frozen::default());
        // A root no load observed: the index cannot speak for it.
        let index = build_index(
            &ResourceInputs {
                roots: vec![root("/p/absent", module_scope("entry"))],
                files: BTreeMap::new(),
                directories: BTreeSet::new(),
                degraded: Vec::new(),
                sys: None,
            },
            &ResourceLimits::default(),
        );
        let visibility = ResourceVisibility::new(&index, &dependencies, Some("entry"), &limits());
        assert!(!visibility.is_complete());
        let reasons = visibility.completeness().reasons();
        assert!(
            reasons
                .iter()
                .any(|reason| reason.starts_with("resource index completeness:")),
            "{reasons:?}"
        );
    }

    // ---------------------------------------------------------- boundaries

    #[test]
    fn no_module_context_answers_app_scope_only() {
        let mut view = Frozen::default();
        hsp(&mut view, "entry", &["library"]);
        let project = project(vec![module("entry", &[]), module("library", &[])]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let index = index_of(
            &[
                root("/p/entry", module_scope("entry")),
                root("/p/library", module_scope("library")),
                root("/p/AppScope", ResourceScope::AppScope),
            ],
            &[("/p/entry", "a"), ("/p/library", "b"), ("/p/AppScope", "c")],
        );
        let visibility = ResourceVisibility::new(&index, &dependencies, None, &limits());
        assert_eq!(visibility.scopes(), [ResourceScope::AppScope]);
        assert_eq!(visibility.module(), None);
        assert!(
            visibility.resolve(&string_id("a")).is_none(),
            "a caller with no module context cannot see a module's resources"
        );
        assert!(visibility.is_complete());
    }

    #[test]
    fn a_project_with_no_declared_dependency_is_the_pre_dependency_answer() {
        let project = project(vec![module("entry", &[])]);
        let dependencies = ResourceDependencies::of(&project, &Frozen::default());
        assert!(dependencies.is_empty());
        let index = index_of(
            &[
                root("/p/entry", module_scope("entry")),
                root("/p/AppScope", ResourceScope::AppScope),
            ],
            &[("/p/entry", "a"), ("/p/AppScope", "b")],
        );
        let visibility = ResourceVisibility::new(&index, &dependencies, Some("entry"), &limits());
        assert_eq!(
            visibility.scopes(),
            [module_scope("entry"), ResourceScope::AppScope],
            "no dependency, no dependency tier"
        );
        assert!(visibility.is_complete());
    }

    #[test]
    fn a_dependency_the_project_does_not_declare_is_still_reported() {
        let mut view = Frozen::default();
        hsp(&mut view, "entry", &["elsewhere"]);
        let project = project(vec![module("entry", &[])]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let edges = dependencies.of_module("entry");
        assert_eq!(edges.len(), 1, "the declaration is kept, not dropped");
        assert_eq!(
            edges[0].resource_root, None,
            "no module of this project answers to the name"
        );
        let index = index_of(
            &[root("/p/entry", module_scope("entry"))],
            &[("/p/entry", "a")],
        );
        let visibility = ResourceVisibility::new(&index, &dependencies, Some("entry"), &limits());
        assert!(!visibility.is_complete());
    }

    #[test]
    fn the_project_wide_src_path_spelling_resolves_to_the_same_module() {
        let mut view = Frozen::default();
        hsp_by_path(&mut view, "entry", &["library"]);
        let project = project(vec![module("entry", &[]), module("library", &[])]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let edges = dependencies.of_module("entry");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].kind, ResourceDependencyKind::Module);
        assert_eq!(
            edges[0].resource_root,
            Some(PathBuf::from("/p/library/src/main/resources"))
        );
    }

    #[test]
    fn a_src_path_that_escapes_the_project_resolves_to_nothing_and_says_so() {
        let mut view = Frozen::default();
        view.file(
            &format!("{ROOT}/build-profile.json5"),
            "{ \"modules\": [{ \"name\": \"entry\", \"srcPath\": \"./entry\", \
             \"dependencies\": [{ \"srcPath\": \"../../outside\" }] }] }",
        );
        let project = project(vec![module("entry", &[])]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let edges = dependencies.of_module("entry");
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].resource_root, None);
    }

    #[test]
    fn the_names_of_a_kind_are_the_visible_ones_in_name_order() {
        let mut view = Frozen::default();
        hsp(&mut view, "entry", &["library"]);
        let project = project(vec![
            module("entry", &[]),
            module("library", &[]),
            module("sibling", &[]),
        ]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let index = index_of(
            &[
                root("/p/entry", module_scope("entry")),
                root("/p/library", module_scope("library")),
                root("/p/sibling", module_scope("sibling")),
            ],
            &[
                ("/p/entry", "zulu"),
                ("/p/entry", "alpha"),
                ("/p/library", "mike"),
                ("/p/sibling", "unrelated"),
            ],
        );
        let visibility = ResourceVisibility::new(&index, &dependencies, Some("entry"), &limits());
        assert_eq!(
            visibility.names_of(ResourceKind::String),
            vec![
                ("alpha".to_string(), 1),
                ("mike".to_string(), 1),
                ("zulu".to_string(), 1)
            ],
            "a sibling module's name is not visible without a declared dependency"
        );
        let declared: Vec<&str> = visibility
            .visible_declarations()
            .iter()
            .map(|declaration| declaration.id.name.as_str())
            .collect();
        assert_eq!(declared, ["alpha", "mike", "zulu"]);
    }

    /// The duplicate half is the visible scopes' duplicates only:
    /// the index's own list is module-agnostic, and one file's resource half
    /// must never publish another module's duplicate as a fact about it.
    #[test]
    fn the_duplicate_half_is_the_visible_scopes_only() {
        let mut view = Frozen::default();
        hsp(&mut view, "entry", &["library"]);
        let project = project(vec![
            module("entry", &[]),
            module("library", &[]),
            module("sibling", &[]),
        ]);
        let dependencies = ResourceDependencies::of(&project, &view);
        let index = index_of(
            &[
                root("/p/entry", module_scope("entry")),
                root("/p/library", module_scope("library")),
                root("/p/sibling", module_scope("sibling")),
                root("/p/AppScope", ResourceScope::AppScope),
            ],
            &[
                ("/p/entry", "own"),
                ("/p/entry", "own"),
                ("/p/library", "dep"),
                ("/p/library", "dep"),
                ("/p/sibling", "sibling"),
                ("/p/sibling", "sibling"),
                ("/p/AppScope", "app"),
                ("/p/AppScope", "app"),
            ],
        );
        assert_eq!(
            index.duplicate_declarations().len(),
            4,
            "the raw index view holds every scope's duplicate, reachable or not"
        );
        let visibility = ResourceVisibility::new(&index, &dependencies, Some("entry"), &limits());
        let visible: Vec<&str> = visibility
            .duplicate_declarations()
            .iter()
            .map(|declaration| declaration.id.name.as_str())
            .collect();
        assert_eq!(
            visible,
            ["app", "dep", "own"],
            "the current module, the declared dependency and AppScope — never the sibling"
        );
        let no_module = ResourceVisibility::new(&index, &dependencies, None, &limits());
        let app_only: Vec<&str> = no_module
            .duplicate_declarations()
            .iter()
            .map(|declaration| declaration.id.name.as_str())
            .collect();
        assert_eq!(
            app_only,
            ["app"],
            "no module context is AppScope alone, never a whole-index fallback"
        );
    }

    fn limits() -> ResourceLimits {
        ResourceLimits::default()
    }
}
