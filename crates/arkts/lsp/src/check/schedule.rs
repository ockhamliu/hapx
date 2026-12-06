//! The batch checker's **module-SCC schedule** (architecture §13).
//!
//! Architecture §13 requires a module-SCC schedule with bounded parallelism and
//! per-SCC body/inference release, without keeping the whole project's CST
//! resident. This module owns the schedule half and hands it to
//! [`crate::check::batch`], which owns the bounded-parallel execution.
//!
//! # The graph
//!
//! One node per **check target** ([`ProjectLoad::targets`], the project's own
//! source files). One directed edge `A → B` when target `A` imports target
//! `B`, resolved through the snapshot's own module graph
//! ([`ModuleGraph::imports_of`] + [`ModuleGraph::resolve_specifier_from`]): the
//! same resolution the semantic stages use, so the schedule and the diagnostics
//! agree about what depends on what. The graph is **restricted to the check
//! targets**: an import that lands in the SDK tree or in an `oh_modules`
//! package is an analysis input, never a target, and never becomes a node or
//! an edge. A specifier that does not resolve, and a target the snapshot
//! cannot answer for, contribute no edges.
//!
//! [`ProjectLoad::targets`]: crate::analysis::loader::ProjectLoad::targets
//!
//! # The order: dependency-first, ties by path
//!
//! Groups are emitted in a **dependency-first** order over the condensation of
//! the target graph: if a target of group `G` imports a target of group `H`,
//! and `G ≠ H`, then `H` is emitted **before** `G`. Ties — groups that do not
//! depend on each other, and so may run in either order — are broken by the
//! **path** of the group's first target (the smallest path it contains), then
//! by the group's discovery index. Because the target list itself is the
//! loader's normalized, sorted enumeration, "first target" is a stable
//! function of the disk, not of any hash map: two runs over the same disk
//! produce the same group list, byte for byte.
//!
//! **A cycle is legal, and it is the point.** The whole reason the schedule is
//! an SCC schedule rather than a topological sort is that real ArkTS projects
//! import in cycles, and a cycle has no topological order at all. Every member
//! of a cycle belongs to one group, so "dependency-first" is never asked to
//! order two targets that depend on each other: within a cyclic group the only
//! order is the path order of its members, and the group as a whole is emitted
//! only after every group it depends on. That is exactly what makes the group
//! the unit of *release*: when a group completes, every target in it (and
//! every group it depended on) has been checked, so nothing its members
//! derived has to stay alive for the rest of the run.
//!
//! # Planning is chunked, so no full-project CST is ever resident
//!
//! Reading the graph costs a read of each target's **import bindings**, and a
//! [`ModuleGraph`] memoizes every one it reads. Planning the whole project in
//! one graph would therefore hold the entire project's import tables alive at
//! once, which is the thing §13 forbids. So planning walks the targets in
//! chunks of [`PLANNING_CHUNK_TARGETS`]; each chunk builds its own graph,
//! records the chunk's **edges only** (pairs of target indices, a few hundred
//! bytes each) and drops the graph. [`Schedule::peak_planning_modules`] is the
//! high-water mark of targets resident at once, and it is observable through
//! [`CheckSession::peak_planning_modules`].
//!
//! Planning reads those imports **imports-only**
//! ([`ModuleGraph::imports_of`]): the parse is the snapshot's single parse entry
//! point, counted like every other parse and keyed so any later reader of the
//! file may be served from the host's parse cache, and nothing else of the
//! file is lowered — no ItemTree, no DefMap, no binder, no scope. That is the
//! whole of what the schedule needs: an edge exists when a target imports a
//! target, so planning reads import specifiers and nothing more
//! (`R5-CHECK-PLANNING-LOAD-COST`; a full [`ModuleGraph::load`] per target was
//! the regression that task measured). Whether a later reader *is* served is
//! the cache's policy talking, not planning's: a **closed** file's parse is
//! admitted probationary, so an over-budget sweep churns that class and the
//! reader re-parses, while a parse whose text is an open document's overlay —
//! or one a hit already promoted — is protected and survives the sweep **while
//! the budget can hold the protected share** (three quarters of it; below
//! `4/3 · entry` it is demoted first, which costs a re-parse, never an answer)
//! (`R2-QUERY-CACHE-POLICY`; the over-budget churn the older note recorded as
//! `R2-QUERY-CACHE-EVICTION-THRASH` is now confined to the probationary class).
//! What planning did is observable per
//! query kind at the planning boundary
//! ([`CheckSession::planning_stat`]).
//!
//! Planning never invents dependency information for a target the snapshot
//! cannot answer for, and it reads **only** what the load itself read. Two
//! gates hold that: a target is planned only when the load published its text
//! ([`answers_for`]) — the same condition the checker's own per-target read
//! uses — and each target contributes edges only for the specifiers the load's
//! own extraction reported ([`ModuleImports::planner_specifiers`]), the ones
//! whose probe ladders the load therefore published. A target the bounded load
//! left unpublished (a budget stop) is skipped without a read, and a clause the
//! load never followed — `import x = require('…')`, `import type X from '…'`,
//! which the outline marks malformed and records no specifier for — creates no
//! edge and no read.
//!
//! That is what [`CheckSession::planning_provider_reads`] measures, and it is
//! not a promise that the number is always zero: a **package** specifier whose
//! entry probe needs a directory listing the load's *directory* budget refused
//! still reads, because there the load's inputs are incomplete rather than the
//! planner's gate (`tests/checker/planning.rs` characterizes that shape and
//! pins the untruncated baseline at zero). When
//! the load published nothing at all — a budget-truncated or empty load — there
//! is nothing to plan from, so the module graph is not built at all: the
//! schedule degrades to the flat, deterministic path order, one group per
//! target. That keeps the load's "one atomic input transaction" claim honest
//! for the case where the transaction published nothing.
//!
//! [`CheckSession::peak_planning_modules`]: crate::check::CheckSession::peak_planning_modules
//! [`CheckSession::planning_stat`]: crate::check::CheckSession::planning_stat
//! [`CheckSession::planning_provider_reads`]: crate::check::CheckSession::planning_provider_reads

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::analysis::module_graph::ModuleGraph;
use crate::analysis::snapshot::AnalysisSnapshot;
use crate::cancel::CancelToken;
use crate::text::TextRange;

/// How many check targets one planning chunk may hold.
///
/// This is the bound on how much of the project's import tables the planner
/// holds at once: a chunk's [`ModuleGraph`] is dropped before the next chunk's
/// is built, so at most this many targets — and the edges collected so far —
/// are alive at any moment of planning. The value is deliberately a module
/// constant rather than a knob: it is a memory bound, not a policy, and a
/// project small enough to fit under it is planned in one chunk.
pub const PLANNING_CHUNK_TARGETS: usize = 32;

/// One strongly-connected component of the module dependency graph, restricted
/// to the check targets: the unit of scheduling, of bounded parallelism and of
/// state release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleGroup {
    /// The group's targets, sorted by path. A single-entry group is an
    /// acyclic target (or one whose only import edge is a self-import); a
    /// multi-entry group is a real import cycle.
    targets: Vec<PathBuf>,
    /// Whether the component has an internal edge, i.e. whether its members
    /// genuinely depend on each other (a multi-entry group always does; a
    /// single-entry group does when it imports itself).
    cyclic: bool,
}

impl ScheduleGroup {
    /// The group's check targets, in path order.
    pub fn targets(&self) -> &[PathBuf] {
        &self.targets
    }

    /// How many targets the group holds.
    pub fn len(&self) -> usize {
        self.targets.len()
    }

    /// Whether the group holds no target (never produced by [`plan`]: every
    /// target belongs to exactly one group).
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    /// Whether the group's members depend on each other: more than one target
    /// in the component, or one target that imports itself.
    pub fn is_cyclic(&self) -> bool {
        self.cyclic
    }
}

/// The result of planning: the groups in schedule order, plus what planning
/// cost and retained.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Schedule {
    /// The groups, in the documented dependency-first order.
    pub(crate) groups: Vec<ScheduleGroup>,
    /// The high-water mark of targets a single planning graph held at once.
    /// Zero when the snapshot published nothing to plan from.
    pub(crate) peak_planning_modules: usize,
    /// How many planning chunks ran. Zero when planning was skipped.
    pub(crate) planning_chunks: usize,
}

/// Build the schedule of `targets` over `snapshot`'s module graph.
///
/// Deterministic for a given snapshot and target list; see the module docs for
/// the order and for why the planner is chunked.
///
/// `cancel` is observed at the **chunk** boundary, before a chunk's graph is
/// built — never inside one, because a chunk is the unit of work the planner
/// owns and a chunk's graph is what has to be dropped before the next one
/// ([`PLANNING_CHUNK_TARGETS`]). The returned schedule is then the groups the
/// chunks planned so far, which is exactly the dependency information the
/// checker would have had if the load had published only those chunks.
pub(crate) fn plan(
    snapshot: &AnalysisSnapshot,
    targets: &[PathBuf],
    cancel: &CancelToken,
) -> Schedule {
    let count = targets.len();
    let index_of: BTreeMap<&Path, usize> = targets
        .iter()
        .enumerate()
        .map(|(index, path)| (path.as_path(), index))
        .collect();
    let mut adjacency: Vec<Vec<usize>> = vec![Vec::new(); count];
    let mut peak_planning_modules = 0usize;
    let mut planning_chunks = 0usize;

    // Planning reads the *frozen* inputs; a target the load never published
    // has no imports to read and no graph to read them from. When the load
    // published nothing at all there is nothing to plan from, and building a
    // graph would perform reads of its own — so it is not built.
    if targets.iter().any(|path| answers_for(snapshot, path)) {
        for start in (0..count).step_by(PLANNING_CHUNK_TARGETS) {
            // A cancelled run stops planning at the chunk boundary: the graph
            // is not built, no read is performed, and the groups planned so far
            // are what the checker below schedules.
            if cancel.is_cancelled() {
                break;
            }
            let end = (start + PLANNING_CHUNK_TARGETS).min(count);
            planning_chunks += 1;
            // One graph per chunk: the graph memoizes every target's imports,
            // so its lifetime is the bound on how much planning holds.
            let graph = ModuleGraph::new(snapshot);
            let mut chunk_edges: BTreeSet<(usize, usize)> = BTreeSet::new();
            for (offset, path) in targets[start..end].iter().enumerate() {
                let from = start + offset;
                // Published text only: a target the bounded load left
                // unpublished (a budget stop) is not planned and, crucially,
                // is not read either — the planner never reaches the provider
                // behind the load's budget (`R1-NO-QUERY-IO`).
                if !answers_for(snapshot, path) {
                    continue;
                }
                let Some(imports) = graph.imports_of(path) else {
                    continue;
                };
                // The load's specifier set, not the clause walk's: every
                // specifier here is one the load probed and published, so the
                // resolution below stays inside the frozen inputs. A clause the
                // load's own extraction never reported contributes no edge —
                // the load followed nothing there, and the planner models the
                // load's dependencies.
                for specifier in imports.planner_specifiers() {
                    let Some(resolved) = graph.resolve_specifier_from(
                        imports.path(),
                        specifier,
                        TextRange::empty(0u32.into()),
                    ) else {
                        continue;
                    };
                    if let Some(&to) = index_of.get(resolved.as_path()) {
                        chunk_edges.insert((from, to));
                    }
                }
            }
            peak_planning_modules = peak_planning_modules.max(graph.imports_count());
            drop(graph);
            for (from, to) in chunk_edges {
                adjacency[from].push(to);
            }
        }
    }
    for list in &mut adjacency {
        list.sort_unstable();
    }

    let components = strongly_connected(count, &adjacency);
    let groups = condensation_order(targets, &adjacency, components);
    Schedule {
        groups,
        peak_planning_modules,
        planning_chunks,
    }
}

/// Whether the snapshot holds published text for `path`: the condition under
/// which a planning read can be answered from frozen inputs.
///
/// It is the planner's per-target gate and its outer gate, and it is
/// deliberately the same condition the checker's own per-target read applies
/// a target this answers `false` for is a target the
/// report will call unreadable, and planning neither reads it nor invents an
/// edge from it.
fn answers_for(snapshot: &AnalysisSnapshot, path: &Path) -> bool {
    snapshot
        .file_id_for_path(path)
        .is_some_and(|file_id| snapshot.text(file_id).is_some())
}

/// The published source inputs a dependency relation has to consider: every
/// file input the loader published as text the checker parses.
///
/// A declared non-source input (a manifest, a lock, a resource, a
/// configuration file) is not here: it carries no module specifier, so no
/// target's diagnosis reads another file's surface through it.
pub(crate) fn published_sources(snapshot: &AnalysisSnapshot) -> Vec<PathBuf> {
    snapshot
        .inputs()
        .file_paths()
        .filter(|path| {
            snapshot
                .file_input(path)
                .is_some_and(|input| input.language.is_some())
        })
        .cloned()
        .collect()
}

/// The import edges among `paths`, as `(importer, imported)` pairs.
///
/// This is the **load's** relation, not the planner's: every specifier the file
/// names ([`ModuleImports::named_specifiers`] — import clauses, re-export
/// clauses and literal dynamic imports) is resolved through the same ladder the
/// semantic stages use, and *every* candidate of an ambiguous relative
/// specifier becomes an edge (`./x` beside `x.ets` and `x.ts`); a relation may
/// not guess which entry a downstream rule will read. A specifier that resolves
/// to nothing contributes no edge: an unresolved import reads no file, so no
/// file's change can reach a diagnosis through it.
///
/// `None` when the snapshot cannot answer for one of `paths`: a partial
/// relation could let a caller miss a dependency, so it must fall back to
/// recomputing rather than trust one.
///
/// Chunked like [`plan`]: at most [`PLANNING_CHUNK_TARGETS`] import records are
/// alive at once and only the `(path, path)` pairs are kept.
pub(crate) fn input_edges(
    snapshot: &AnalysisSnapshot,
    paths: &[PathBuf],
) -> Option<Vec<(PathBuf, PathBuf)>> {
    let mut edges = Vec::new();
    for chunk in paths.chunks(PLANNING_CHUNK_TARGETS) {
        let graph = ModuleGraph::new(snapshot);
        for path in chunk {
            let imports = graph.imports_of(path)?;
            for specifier in imports.named_specifiers() {
                for resolved in graph.resolve_specifier_entries_from(
                    path,
                    specifier,
                    TextRange::empty(0u32.into()),
                ) {
                    edges.push((path.clone(), resolved));
                }
            }
        }
    }
    Some(edges)
}

/// Tarjan's algorithm, iteratively (a project's import chain can be deep
/// enough to matter to a recursive walk), over the nodes in index order and
/// their successors in sorted order.
///
/// The emission order is the reverse topological order of the condensation —
/// a component is emitted only after every component it can reach — but no
/// caller depends on it: [`condensation_order`] re-derives the schedule order
/// from the component sets, so the only thing this function owes its caller is
/// the set partition, which is order-free. Members are sorted by index.
fn strongly_connected(count: usize, adjacency: &[Vec<usize>]) -> Vec<Vec<usize>> {
    const UNVISITED: usize = usize::MAX;
    let mut index_of = vec![UNVISITED; count];
    let mut low = vec![0usize; count];
    let mut on_stack = vec![false; count];
    let mut stack: Vec<usize> = Vec::new();
    let mut next_index = 0usize;
    let mut components: Vec<Vec<usize>> = Vec::new();
    // The explicit call stack: one frame per node on the current path, holding
    // the node and how many of its successors have been visited.
    let mut work: Vec<(usize, usize)> = Vec::new();

    for root in 0..count {
        if index_of[root] != UNVISITED {
            continue;
        }
        index_of[root] = next_index;
        low[root] = next_index;
        next_index += 1;
        stack.push(root);
        on_stack[root] = true;
        work.push((root, 0));
        while let Some(&(node, cursor)) = work.last() {
            if cursor < adjacency[node].len() {
                let successor = adjacency[node][cursor];
                if let Some(frame) = work.last_mut() {
                    frame.1 += 1;
                }
                if index_of[successor] == UNVISITED {
                    index_of[successor] = next_index;
                    low[successor] = next_index;
                    next_index += 1;
                    stack.push(successor);
                    on_stack[successor] = true;
                    work.push((successor, 0));
                } else if on_stack[successor] {
                    low[node] = low[node].min(index_of[successor]);
                }
                continue;
            }
            work.pop();
            if low[node] == index_of[node] {
                let mut component = Vec::new();
                while let Some(member) = stack.pop() {
                    on_stack[member] = false;
                    component.push(member);
                    if member == node {
                        break;
                    }
                }
                component.sort_unstable();
                components.push(component);
            }
            if let Some(&(parent, _)) = work.last() {
                low[parent] = low[parent].min(low[node]);
            }
        }
    }
    components
}

/// Order the components into the schedule: dependency-first over the
/// condensation, ties by the path of the component's first target.
///
/// Kahn's algorithm with a ready set keyed by that path, so the choice between
/// mutually independent components is a documented rule rather than an
/// accident of iteration order.
fn condensation_order(
    targets: &[PathBuf],
    adjacency: &[Vec<usize>],
    components: Vec<Vec<usize>>,
) -> Vec<ScheduleGroup> {
    let mut component_of = vec![0usize; targets.len()];
    for (id, component) in components.iter().enumerate() {
        for &member in component {
            component_of[member] = id;
        }
    }
    // `dependencies[c]`: the components `c` imports from. `dependents[d]`: the
    // components that import from `d`.
    let mut dependencies: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); components.len()];
    for (from, successors) in adjacency.iter().enumerate() {
        for &to in successors {
            let (from_component, to_component) = (component_of[from], component_of[to]);
            if from_component != to_component {
                dependencies[from_component].insert(to_component);
            }
        }
    }
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); components.len()];
    for (component, deps) in dependencies.iter().enumerate() {
        for &dependency in deps {
            dependents[dependency].push(component);
        }
    }
    for list in &mut dependents {
        list.sort_unstable();
    }

    let key = |component: usize| -> (PathBuf, usize) {
        let first = components[component].first().copied().unwrap_or_default();
        (targets[first].clone(), component)
    };
    let mut outstanding: Vec<usize> = dependencies.iter().map(BTreeSet::len).collect();
    let mut ready: BTreeSet<(PathBuf, usize)> = (0..components.len())
        .filter(|&component| outstanding[component] == 0)
        .map(key)
        .collect();
    let mut order: Vec<usize> = Vec::with_capacity(components.len());
    while let Some(entry) = ready.iter().next().cloned() {
        ready.remove(&entry);
        let component = entry.1;
        order.push(component);
        for &dependent in &dependents[component] {
            outstanding[dependent] -= 1;
            if outstanding[dependent] == 0 {
                ready.insert(key(dependent));
            }
        }
    }

    // The condensation of an SCC decomposition is acyclic, so every component
    // is reached; `order` is a permutation of `components` whatever the graph.
    order
        .into_iter()
        .map(|component| {
            let members = &components[component];
            let cyclic = members.len() > 1
                || members
                    .first()
                    .is_some_and(|&member| adjacency[member].contains(&member));
            ScheduleGroup {
                targets: members
                    .iter()
                    .map(|&member| targets[member].clone())
                    .collect(),
                cyclic,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The SCC partition of a small graph, expressed as sorted member lists so
    /// the assertion does not depend on the emission order.
    fn sccs(count: usize, edges: &[(usize, usize)]) -> Vec<Vec<usize>> {
        let mut adjacency = vec![Vec::new(); count];
        for &(from, to) in edges {
            adjacency[from].push(to);
        }
        for list in &mut adjacency {
            list.sort_unstable();
        }
        let mut components = strongly_connected(count, &adjacency);
        components.sort();
        components
    }

    #[test]
    fn an_empty_graph_has_no_component() {
        assert_eq!(sccs(0, &[]), Vec::<Vec<usize>>::new());
    }

    #[test]
    fn a_cycle_is_one_component_and_its_tail_is_not() {
        // 0 -> 1 -> 2 -> 0, and 3 -> 0 (a DAG tail onto the cycle).
        assert_eq!(
            sccs(4, &[(0, 1), (1, 2), (2, 0), (3, 0)]),
            vec![vec![0, 1, 2], vec![3]]
        );
    }

    #[test]
    fn a_self_import_is_its_own_component() {
        assert_eq!(sccs(1, &[(0, 0)]), vec![vec![0]]);
    }

    #[test]
    fn a_chain_is_five_singletons() {
        assert_eq!(
            sccs(5, &[(0, 1), (1, 2), (2, 3), (3, 4)]),
            vec![vec![0], vec![1], vec![2], vec![3], vec![4]]
        );
    }

    #[test]
    fn a_deep_chain_does_not_overflow_the_stack() {
        // 20_000 nodes in one chain: a recursive Tarjan would be at the mercy
        // of the test thread's stack; the iterative one is not.
        let count = 20_000;
        let edges: Vec<(usize, usize)> = (0..count - 1).map(|node| (node, node + 1)).collect();
        let components = sccs(count, &edges);
        assert_eq!(components.len(), count);
        assert!(components.iter().all(|component| component.len() == 1));
    }

    #[test]
    fn the_condensation_order_is_dependency_first_and_ties_by_path() {
        // Two independent roots ("/a" and "/d"), one of which ("/a", "/b")
        // forms a cycle, and a tail ("/c") that depends on the cycle.
        let targets: Vec<PathBuf> = ["/a", "/b", "/c", "/d"].iter().map(PathBuf::from).collect();
        let mut adjacency = vec![Vec::new(); 4];
        adjacency[0] = vec![1];
        adjacency[1] = vec![0];
        adjacency[2] = vec![0];
        let components = strongly_connected(4, &adjacency);
        let groups = condensation_order(&targets, &adjacency, components);
        let rendered: Vec<Vec<String>> = groups
            .iter()
            .map(|group| {
                group
                    .targets()
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect()
            })
            .collect();
        assert_eq!(
            rendered,
            vec![
                vec!["/a".to_string(), "/b".to_string()],
                vec!["/c".to_string()],
                vec!["/d".to_string()],
            ],
            "the cycle first (its path key /a ties and wins), then the tail, then the free node"
        );
        assert!(groups[0].is_cyclic(), "a two-target cycle is cyclic");
        assert!(!groups[1].is_cyclic());
        assert!(!groups[2].is_cyclic());
    }

    /// A snapshot that published nothing: no target answers, so planning has
    /// no graph to build and no read to perform.
    fn empty_snapshot() -> AnalysisSnapshot {
        let host = crate::analysis::host::AnalysisHost::new(
            std::sync::Arc::new(crate::project::model::ProjectModel {
                effective: Default::default(),
                root: PathBuf::from("/fixture/project"),
                workspace_uri: "file:///fixture/project".to_string(),
                modules: Vec::new(),
                products: Vec::new(),
                sdk: crate::project::SdkVersions::default(),
                issues: Vec::new(),
                config_digest: "cancel-fixture".to_string(),
            }),
            std::sync::Arc::new(crate::resolution::sdk::SdkModel::empty()),
        );
        host.snapshot()
    }

    /// A planning pass cancelled before it starts builds no graph, performs no
    /// read, and still answers with the flat, deterministic path order — one
    /// group per target. That is the schedule the checker below walks, so a
    /// cancelled plan is a legal plan rather than a special case.
    #[test]
    fn a_cancelled_plan_reads_nothing_and_still_schedules_every_target() {
        let snapshot = empty_snapshot();
        let targets: Vec<PathBuf> = ["/c", "/a", "/b"].iter().map(PathBuf::from).collect();
        let cancel = CancelToken::new();
        cancel.cancel();

        let cancelled = plan(&snapshot, &targets, &cancel);
        assert_eq!(cancelled.planning_chunks, 0, "no chunk ran");
        assert_eq!(
            cancelled.peak_planning_modules, 0,
            "no module graph was held"
        );
        assert_eq!(snapshot.provider_reads(), 0, "planning read nothing");
        let scheduled: Vec<Vec<String>> = cancelled
            .groups
            .iter()
            .map(|group| {
                group
                    .targets()
                    .iter()
                    .map(|path| path.display().to_string())
                    .collect()
            })
            .collect();
        assert_eq!(
            scheduled,
            vec![
                vec!["/a".to_string()],
                vec!["/b".to_string()],
                vec!["/c".to_string()],
            ],
            "the cancelled plan partitions the targets in path order"
        );
    }

    /// A token nobody cancelled plans exactly like the pass with no token at
    /// all: cancellation is not a second planner.
    #[test]
    fn an_uncancelled_plan_is_the_ordinary_plan() {
        let snapshot = empty_snapshot();
        let targets: Vec<PathBuf> = ["/a", "/b"].iter().map(PathBuf::from).collect();
        let token = plan(&snapshot, &targets, &CancelToken::new());
        let none = plan(&snapshot, &targets, &NEVER);

        assert_eq!(token.groups, none.groups);
        assert_eq!(token.planning_chunks, none.planning_chunks);
        assert_eq!(
            token.peak_planning_modules, none.peak_planning_modules,
            "the two passes are indistinguishable"
        );
    }

    /// The token the "no cancellation" case uses.
    static NEVER: CancelToken = CancelToken::from_static(&NEVER_FLAG);

    static NEVER_FLAG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
}
