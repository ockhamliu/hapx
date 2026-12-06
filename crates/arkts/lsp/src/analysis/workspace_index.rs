//! Workspace index: the reverse-dependency and file-edge index
//! over one frozen [`AnalysisSnapshot`], with an explicit coverage ledger.
//!
//! # What this is
//!
//! [`ModuleGraph::reverse_dependencies`] answers "which files import this
//! target" by walking the snapshot's whole file table per call and running a
//! full module load for every known path, so a rename or project-wide reference
//! request re-scans and re-lowers once *per query*. [`WorkspaceIndex`] does the
//! work **once per snapshot** and keeps only the answer:
//!
//! * forward edges — file → its resolved imports (specifier as spelled, the
//!   binding's name, the resolved target path);
//! * reverse edges — target path → importing files, sorted and deduped;
//! * the indexed file set plus a [`CoverageLedger`] naming every table file the
//!   index could not load and whether the load behind the table was complete.
//!
//! # One resolution semantics, one deliberate superset
//!
//! The index resolves nothing itself: it builds a [`ModuleGraph`] over the
//! snapshot and calls its public [`load`](ModuleGraph::load) and
//! [`resolve_binding`](ModuleGraph::resolve_binding), so edges exist on the same
//! terms the graph's queries use (same ladders, export/re-export chains,
//! open-document precedence, and "unresolved binds nothing").
//!
//! Its reverse answer is nevertheless a **superset** of
//! [`ModuleGraph::reverse_dependencies`]: that query `continue`s past
//! `path == target`, while the index resolves every binding of every file and so
//! reports a file that imports **itself** (a real import edge a rename consumer
//! must rewrite). For every other target the two agree edge-for-edge;
//! `tests/project/workspace_index.rs` pins both halves. A consumer that wants
//! exactly the graph's narrower question filters `importers_of(path)` by
//! `!= path`.
//!
//! # The coverage ledger, and what "complete" means
//!
//! A reverse answer is only as good as the table, which has two independent
//! holes:
//!
//! 1. **table files that could not be indexed** — listed one by one in
//!    [`CoverageLedger::skipped`] with a [`SkipReason`], never dropped silently.
//!    Today's reachable case is [`SkipReason::NoParserInputs`] (a published
//!    `oh-package.json5`, a scratch `.txt` buffer); [`SkipReason::Unreadable`]
//!    classifies a path with parser inputs but no text, which the input layer
//!    cannot currently produce.
//! 2. **files that never reached the table** — no load enumerated them and no
//!    editor opened them, which the table cannot detect, so the snapshot's own
//!    [`InputCompleteness`] is folded into [`CoverageLedger::complete`].
//!
//! `complete` is the **fail-closed** conjunction: every table file indexed and
//! the project load complete
//! ([`AnalysisSnapshot::project_inputs_complete`]). A caller that must not miss
//! an importer (project-wide rename, workspace references) must fail closed on
//! `false`; one answering inside an open document may ignore it. The index
//! claims nothing about files outside the table, and a resolved edge into such a
//! file does not index that file's own imports.
//!
//! # Negative probes have explicit semantics
//!
//! An empty `importers_of` is **not** "nothing imports this path".
//! [`WorkspaceIndex::status_of`] separates [`PathStatus::Indexed`] (an empty
//! reverse list is a real answer, modulo completeness), [`PathStatus::Skipped`]
//! (in the table, not loaded) and [`PathStatus::Unknown`] (not in the table at
//! all).
//!
//! # Zero IO after a preload
//!
//! The build reads through the snapshot like any loading query: frozen inputs
//! first, the provider only on a miss, counted by
//! [`AnalysisSnapshot::provider_reads`]. After
//! [`AnalysisHost::preload_project`](crate::analysis::host::AnalysisHost::preload_project)
//! the table and every probed listing are inputs, so building and using the
//! index performs **zero** provider reads. [`WorkspaceIndexStats::seam_reads`]
//! reports what the build itself did, so a host that never preloaded reports the
//! real number instead of hiding it.
//!
//! # Determinism and retained data
//!
//! `known_paths` is sorted by path, forward edges keep source order, reverse
//! lists are sorted and deduped, and every map is a `BTreeMap`: equal content
//! produces equal answers whatever order the provider enumerates directories in.
//!
//! The index retains paths, specifier/binding strings and spans only; the
//! [`ModuleGraph`] (and every `Arc<LoadedModule>`, with its text, trees, scopes
//! and DefMaps) is dropped before `build` returns, and
//! [`WorkspaceIndexStats::retained_bytes`] estimates what is kept. The host's
//! parse cache is not index memory: building the index warms it like any other
//! loading query, changing no answer.
//!
//! # Residuals (registered, not silently implied)
//!
//! * the **occurrence** index is not here: declarations/references/rename still
//!   compute occurrence sets per request;
//! * **incremental** rebuilds are not here: one revision costs one whole rebuild
//!   ([`AnalysisHost::workspace_index`](crate::analysis::host::AnalysisHost::workspace_index));
//! * **re-export edges** are not here: `export { x } from` / `export * from` are
//!   export-table entries, not import bindings, so a barrel is not an importer
//!   (today's `reverse_dependencies` boundary);
//! * **out-of-table targets are not importers**: a package entry or SDK
//!   declaration is an edge *target*, but its own imports are not read;
//! * **no budget, LRU or persistence**: the host keeps one per revision;
//! * **the self-import divergence** described above;
//! * **no feature integration**: nothing production reads the index yet
//!   (`R2-RENAME-INDEX-FIRST` consumes it).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::analysis::item_tree::ImportedName;
use crate::analysis::module_graph::ModuleGraph;
use crate::analysis::snapshot::{AnalysisSnapshot, InputCompleteness};
use crate::text::TextRange;

/// One resolved import edge of one indexed file: what the file spells, what it
/// binds, and where that resolved.
///
/// `specifier`/`binding`/`binding_range`/`imported` are copied verbatim from the
/// file's [`ImportBinding`](crate::analysis::item_tree::ImportBinding), and
/// `target`/`target_uri` from the graph's
/// [`ResolvedDeclaration`](crate::analysis::module_graph::ResolvedDeclaration),
/// so an edge carries the same spelling and the same target the module graph
/// answers with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportEdge {
    /// The resolved target file: the same path
    /// [`ModuleGraph::resolve_binding`] returns.
    pub target: PathBuf,
    /// The target's URI spelling, as the resolution produced it.
    pub target_uri: String,
    /// The module specifier as spelled in the importing file (quotes
    /// stripped), e.g. `./lib`.
    pub specifier: String,
    /// The local name the import binds in the importing file.
    pub binding: String,
    /// Span of the alias token in the importing file.
    pub binding_range: TextRange,
    /// Which exported name of the target the binding pulls (or, for a
    /// namespace import, the whole module).
    pub imported: ImportedName,
}

impl ImportEdge {
    /// The exported name this edge pulls: `Some("default")` for a default
    /// import, `Some(name)` for a named one, `None` for a namespace import
    /// (which pulls the whole module and binds no exported name).
    pub fn imported_name(&self) -> Option<&str> {
        match &self.imported {
            ImportedName::Named { name, .. } => Some(name),
            ImportedName::Default => Some("default"),
            ImportedName::Namespace => None,
        }
    }

    /// Whether the edge pulls the whole target module (`import * as ns`).
    pub fn is_namespace(&self) -> bool {
        matches!(self.imported, ImportedName::Namespace)
    }
}

/// Why a file in the snapshot's table is not in the index.
///
/// Reachability today (see the module docs): [`NoParserInputs`](Self::NoParserInputs)
/// is the one a real snapshot produces; [`Unreadable`](Self::Unreadable) is
/// the defensive classification for a table path that has parser inputs but no
/// text, which the current input layer cannot produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipReason {
    /// The snapshot derives no parser inputs for the path: no language for it
    /// (an input that is not source text — `oh-package.json5`, a `.txt`
    /// buffer), so there is nothing to parse it as.
    NoParserInputs,
    /// The path has parser inputs but no text: neither the open-document
    /// overlay nor the frozen inputs nor the provider answered for it.
    Unreadable,
}

impl SkipReason {
    /// The stable human-readable spelling of this reason.
    pub const fn as_str(self) -> &'static str {
        match self {
            SkipReason::NoParserInputs => "no parser inputs for this path",
            SkipReason::Unreadable => "no text for this path",
        }
    }
}

impl std::fmt::Display for SkipReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One file the snapshot's table holds and the index could not load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedFile {
    pub path: PathBuf,
    pub reason: SkipReason,
}

/// What the index can say about one path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathStatus {
    /// The path is in the snapshot's file table and in the index: its own
    /// imports were read, and an empty [`WorkspaceIndex::importers_of`] answer
    /// for it is a real answer (subject to [`CoverageLedger::complete`]).
    Indexed,
    /// The path is in the file table but could not be loaded: it appears in
    /// [`CoverageLedger::skipped`] with the reason, and no answer about its
    /// imports exists.
    Skipped,
    /// The path is not in the file table at all: the index holds no answer
    /// about it, and an empty reverse list means nothing about the project.
    Unknown,
}

/// The index's coverage ledger: what it indexed, what it could not, and what
/// the snapshot's file table claims about the whole project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageLedger {
    /// Files the snapshot's table holds (indexed plus skipped).
    pub table_files: usize,
    /// Files the index holds.
    pub indexed_files: usize,
    /// Table files the index could not load, sorted by path, each with the
    /// reason it was skipped. Never silently dropped.
    pub skipped: Vec<SkippedFile>,
    /// The snapshot's own completeness record, unchanged (it is a claim about
    /// the last project observation, not about this index).
    pub input_completeness: InputCompleteness,
    /// Whether a project-wide answer may be trusted: the file table is the
    /// whole project's check targets, the SDK's ambient declaration surface was
    /// completely observed, and every file in it is indexable. Fail closed on
    /// `false`.
    ///
    /// The SDK term matters because a project-wide answer can depend on an
    /// ambient/global declaration the index never saw: with an incomplete
    /// ambient surface, a name that resolves to nothing may be *unknown* rather
    /// than absent, and an index-complete claim over it would be exactly the
    /// false completeness this ledger exists to prevent.
    pub complete: bool,
}

impl CoverageLedger {
    /// Why `path` was skipped, when it was: the ledger lookup a caller does
    /// after [`WorkspaceIndex::status_of`] answers
    /// [`PathStatus::Skipped`].
    pub fn skipped_reason(&self, path: &Path) -> Option<SkipReason> {
        self.skipped
            .iter()
            .find(|skipped| skipped.path == path)
            .map(|skipped| skipped.reason)
    }
}

/// What one index build cost and holds. Measurement state: no query answer
/// depends on it, and reading it never changes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkspaceIndexStats {
    /// Files in the index: the forward map's domain, and the reverse map's
    /// importer set. Skipped table files are counted by
    /// [`skipped`](Self::skipped) instead.
    pub files: usize,
    /// Resolved import edges across all indexed files, one per binding.
    pub edges: usize,
    /// Distinct targets at least one edge resolved to (the reverse map's
    /// keys). A target may be outside the file table — a package entry, an
    /// SDK declaration — in which case it is an edge target but not an
    /// indexed importer.
    pub targets: usize,
    /// Table files that were skipped (see [`CoverageLedger::skipped`]).
    pub skipped: usize,
    /// Estimated bytes the index retains (see the module docs; this is an
    /// estimate over owned strings, paths and per-entry overhead, not an
    /// allocator measurement).
    pub retained_bytes: usize,
    /// The most modules the build held at once: the distinct modules the
    /// graph loaded, since its memo never evicts during one build. Modules
    /// reached through re-export chains count; none survive the build.
    pub peak_modules: usize,
    /// Provider reads the build itself performed (the snapshot's
    /// `provider_reads` delta). Zero after a project preload.
    pub seam_reads: usize,
    /// [`CoverageLedger::complete`], repeated here so one `stats()` call
    /// carries the verdict beside the numbers.
    pub complete: bool,
}

/// The reverse-dependency and file-edge index of one snapshot (see the module
/// docs). Built by [`WorkspaceIndex::build`], owned by
/// [`AnalysisHost::workspace_index`](crate::analysis::host::AnalysisHost::workspace_index)
/// and rebuilt whole per host revision.
#[derive(Debug)]
pub struct WorkspaceIndex {
    /// Indexed files, sorted by path.
    files: Vec<PathBuf>,
    /// Forward edges, keyed by importing file, in source order per file. A
    /// file with no resolved import has no entry (the same answer as an empty
    /// slice, without the allocation).
    imports: BTreeMap<PathBuf, Vec<ImportEdge>>,
    /// Reverse edges: target path → importing files, sorted and deduped.
    importers: BTreeMap<PathBuf, Vec<PathBuf>>,
    ledger: CoverageLedger,
    stats: WorkspaceIndexStats,
}

impl WorkspaceIndex {
    /// Build the index over `snapshot`.
    ///
    /// One [`ModuleGraph`] serves the whole build: every file the table holds
    /// is loaded once, and the graph's own memo keeps a module reached twice
    /// (a target of several importers, a re-export chain) to one load. The
    /// graph — and with it every loaded module — is dropped when this function
    /// returns; only paths, spellings and spans survive.
    pub fn build(snapshot: &AnalysisSnapshot) -> WorkspaceIndex {
        let reads_before = snapshot.provider_reads();
        let mut files: Vec<PathBuf> = Vec::new();
        let mut imports: BTreeMap<PathBuf, Vec<ImportEdge>> = BTreeMap::new();
        let mut importers: BTreeMap<PathBuf, BTreeSet<PathBuf>> = BTreeMap::new();
        let mut skipped: Vec<SkippedFile> = Vec::new();
        let peak_modules;
        {
            let graph = ModuleGraph::new(snapshot);
            // `known_paths()` is sorted by path, so `files` and `skipped` are
            // too and the build is deterministic.
            for path in snapshot.known_paths() {
                let Some(module) = graph.load(&path) else {
                    // Not silent: every table file that refused to load is
                    // named, with the reason the snapshot itself gives.
                    let reason = skip_reason(snapshot, &path);
                    skipped.push(SkippedFile { path, reason });
                    continue;
                };
                let mut edges: Vec<ImportEdge> = Vec::new();
                for binding in &module.tree.imports {
                    // Unresolved bindings bind nothing (a missing file, a
                    // builtin specifier, a name the target does not export):
                    // they produce no edge, exactly like the graph's reverse
                    // query.
                    let Some(resolved) = graph.resolve_binding(&module, binding) else {
                        continue;
                    };
                    importers
                        .entry(resolved.path.clone())
                        .or_default()
                        .insert(path.clone());
                    edges.push(ImportEdge {
                        target: resolved.path,
                        target_uri: resolved.uri,
                        specifier: binding.specifier.clone(),
                        binding: binding.binding.clone(),
                        binding_range: binding.binding_range,
                        imported: binding.imported.clone(),
                    });
                }
                if !edges.is_empty() {
                    imports.insert(path.clone(), edges);
                }
                files.push(path);
            }
            peak_modules = graph.loaded_count();
        }
        let importers: BTreeMap<PathBuf, Vec<PathBuf>> = importers
            .into_iter()
            .map(|(target, importers)| (target, importers.into_iter().collect()))
            .collect();
        let edges = imports.values().map(Vec::len).sum();
        let retained_bytes = retained_bytes(&files, &imports, &importers, &skipped);
        let ledger = CoverageLedger {
            table_files: files.len() + skipped.len(),
            indexed_files: files.len(),
            complete: snapshot.project_inputs_complete()
                && snapshot.sdk_ambient_complete()
                && skipped.is_empty(),
            input_completeness: snapshot.input_completeness(),
            skipped,
        };
        let stats = WorkspaceIndexStats {
            files: files.len(),
            edges,
            targets: importers.len(),
            skipped: ledger.skipped.len(),
            retained_bytes,
            peak_modules,
            seam_reads: snapshot.provider_reads().saturating_sub(reads_before),
            complete: ledger.complete,
        };
        WorkspaceIndex {
            files,
            imports,
            importers,
            ledger,
            stats,
        }
    }

    /// Every indexed file, sorted by path. Files the table held but the build
    /// could not load are **not** here; they are in
    /// [`CoverageLedger::skipped`].
    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    /// The resolved import edges of `path`, in source order; an empty slice
    /// when the file has no resolved import **or** when the path is not
    /// indexed at all — ask [`status_of`](Self::status_of) to tell those
    /// apart.
    pub fn imports_of(&self, path: &Path) -> &[ImportEdge] {
        self.imports.get(path).map(Vec::as_slice).unwrap_or(&[])
    }

    /// The indexed files whose imports resolve into `path`, sorted by path and
    /// deduped (one entry per importing file, however many of its bindings
    /// land on the target).
    ///
    /// An empty slice is a real answer for an [`PathStatus::Indexed`] target
    /// only when [`CoverageLedger::complete`] holds: an importer outside the
    /// file table is invisible to this index. For a
    /// [`PathStatus::Skipped`] or [`PathStatus::Unknown`] path the empty slice
    /// carries no information at all.
    pub fn importers_of(&self, path: &Path) -> &[PathBuf] {
        self.importers.get(path).map(Vec::as_slice).unwrap_or(&[])
    }

    /// Every target at least one resolved edge points at, sorted by path.
    /// Includes targets outside the file table (package entries, SDK
    /// declarations), which are edge targets but not indexed importers.
    pub fn targets(&self) -> impl Iterator<Item = &PathBuf> {
        self.importers.keys()
    }

    /// What the index can say about `path` (see [`PathStatus`]): the explicit
    /// semantics a negative probe needs.
    pub fn status_of(&self, path: &Path) -> PathStatus {
        if holds(&self.files, path) {
            PathStatus::Indexed
        } else if self.ledger.skipped_reason(path).is_some() {
            PathStatus::Skipped
        } else {
            PathStatus::Unknown
        }
    }

    /// [`PathStatus::Indexed`] for `path`: the path is in the file table and
    /// its own imports were read.
    pub fn is_indexed(&self, path: &Path) -> bool {
        self.status_of(path) == PathStatus::Indexed
    }

    /// Whether the snapshot's file table holds `path` at all (indexed or
    /// skipped), as distinct from [`is_indexed`](Self::is_indexed).
    pub fn in_file_table(&self, path: &Path) -> bool {
        self.status_of(path) != PathStatus::Unknown
    }

    /// The coverage ledger: table size, indexed count, every skipped file with
    /// its reason, the snapshot's input completeness, and the fail-closed
    /// `complete` verdict.
    pub fn coverage(&self) -> &CoverageLedger {
        &self.ledger
    }

    /// What the build holds and cost (see [`WorkspaceIndexStats`]).
    pub fn stats(&self) -> WorkspaceIndexStats {
        self.stats
    }
}

/// Why the snapshot cannot load `path`, read off the snapshot's own answers in
/// the order [`AnalysisSnapshot::parse_file`] asks them: no parser inputs for
/// the path means there is nothing to parse it as, and parser inputs with no
/// text means the text could not be read.
///
/// The classifier asks the snapshot — never the provider — so it can never
/// disagree with the load that just failed, and it cannot change an answer.
fn skip_reason(snapshot: &AnalysisSnapshot, path: &Path) -> SkipReason {
    if snapshot.parse_config_for_path(path).is_none() {
        SkipReason::NoParserInputs
    } else {
        SkipReason::Unreadable
    }
}

/// Whether a path-sorted slice holds `path`.
fn holds(sorted: &[PathBuf], path: &Path) -> bool {
    sorted
        .binary_search_by(|candidate| candidate.as_path().cmp(path))
        .is_ok()
}

/// Fixed bytes the estimate charges per retained path entry, on top of the
/// path's own bytes: the owned `PathBuf`/`String` handle plus the map slot
/// that holds it.
const PATH_ENTRY_OVERHEAD: usize =
    std::mem::size_of::<PathBuf>() + 2 * std::mem::size_of::<usize>();

/// Fixed bytes the estimate charges per retained edge, on top of the edge's
/// string payloads.
const EDGE_ENTRY_OVERHEAD: usize = std::mem::size_of::<ImportEdge>() + std::mem::size_of::<usize>();

/// The bytes an [`ImportedName`] retains beyond its fixed size.
fn imported_name_bytes(imported: &ImportedName) -> usize {
    match imported {
        ImportedName::Named { name, .. } => name.len(),
        ImportedName::Default | ImportedName::Namespace => 0,
    }
}

/// The retained-bytes estimate: every owned path and string the index can name,
/// plus a fixed per-entry overhead.
///
/// It is deterministic for equal content — the same input paths, spellings and
/// edges give the same number — and deliberately independent of the source
/// text: nothing the index keeps grows when a file's body grows, which is the
/// observable form of "the index retains no CSTs, ItemTrees or documents".
fn retained_bytes(
    files: &[PathBuf],
    imports: &BTreeMap<PathBuf, Vec<ImportEdge>>,
    importers: &BTreeMap<PathBuf, Vec<PathBuf>>,
    skipped: &[SkippedFile],
) -> usize {
    let mut total = 0usize;
    for path in files
        .iter()
        .chain(skipped.iter().map(|skipped| &skipped.path))
    {
        total += path.as_os_str().len() + PATH_ENTRY_OVERHEAD;
    }
    for (path, edges) in imports {
        // The forward map's key is one more owned path.
        total += path.as_os_str().len() + PATH_ENTRY_OVERHEAD;
        for edge in edges {
            total += EDGE_ENTRY_OVERHEAD
                + edge.specifier.len()
                + edge.binding.len()
                + edge.target_uri.len()
                + edge.target.as_os_str().len()
                + imported_name_bytes(&edge.imported);
        }
    }
    for (target, sources) in importers {
        total += target.as_os_str().len() + PATH_ENTRY_OVERHEAD;
        for source in sources {
            total += source.as_os_str().len() + PATH_ENTRY_OVERHEAD;
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A snapshot of an empty host: no inputs, no documents, no source roots.
    fn empty_snapshot() -> AnalysisSnapshot {
        let project = crate::project::model::ProjectModel {
            effective: Default::default(),
            root: PathBuf::from("/nowhere"),
            workspace_uri: "file:///nowhere".to_string(),
            modules: Vec::new(),
            products: Vec::new(),
            sdk: crate::project::SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "workspace-index-unit".to_string(),
        };
        crate::analysis::host::AnalysisHost::new(
            std::sync::Arc::new(project),
            std::sync::Arc::new(crate::resolution::sdk::SdkModel::empty()),
        )
        .snapshot()
    }

    /// The classifier against a real snapshot, both directions: a path the
    /// platform cannot read as source has no parser inputs, and a source path
    /// with no text has parser inputs and no text. The second case is not
    /// reachable through today's table shapes (a published file input always
    /// carries its text), so its semantics are locked here rather than
    /// mislabelled as "no parser inputs".
    #[test]
    fn the_skip_classifier_separates_a_missing_config_from_missing_text() {
        let snapshot = empty_snapshot();
        let notes = Path::new("/nowhere/notes.txt");
        let source = Path::new("/nowhere/main.ets");

        assert!(
            snapshot.parse_config_for_path(notes).is_none(),
            "a path with no source language derives no parser inputs"
        );
        assert_eq!(skip_reason(&snapshot, notes), SkipReason::NoParserInputs);

        assert!(
            snapshot.parse_config_for_path(source).is_some(),
            "a source path has parser inputs even unpublished"
        );
        assert!(
            snapshot.text_for_path(source).is_none(),
            "and no text, which is what the classification names"
        );
        assert_eq!(skip_reason(&snapshot, source), SkipReason::Unreadable);

        assert_eq!(
            SkipReason::NoParserInputs.as_str(),
            "no parser inputs for this path"
        );
        assert_eq!(
            SkipReason::Unreadable.to_string(),
            "no text for this path",
            "the reason is displayable for a report"
        );
    }

    #[test]
    fn the_path_holds_helper_binary_searches_a_sorted_slice() {
        let paths = vec![PathBuf::from("/a"), PathBuf::from("/c")];
        assert!(holds(&paths, Path::new("/a")));
        assert!(holds(&paths, Path::new("/c")));
        assert!(!holds(&paths, Path::new("/b")));
        assert!(!holds(&[], Path::new("/a")));
    }

    /// The empty index says "unknown" about everything and retains nothing:
    /// the boundary the ledger and the stats must still answer honestly.
    #[test]
    fn an_empty_snapshot_indexes_nothing_and_answers_unknown() {
        let index = WorkspaceIndex::build(&empty_snapshot());
        assert_eq!(index.files(), Vec::<PathBuf>::new());
        assert!(index.imports_of(Path::new("/nowhere/main.ets")).is_empty());
        assert!(
            index
                .importers_of(Path::new("/nowhere/main.ets"))
                .is_empty()
        );
        assert_eq!(
            index.status_of(Path::new("/nowhere/main.ets")),
            PathStatus::Unknown
        );
        assert!(!index.is_indexed(Path::new("/nowhere/main.ets")));
        assert!(!index.in_file_table(Path::new("/nowhere/main.ets")));
        assert_eq!(index.targets().count(), 0);
        let stats = index.stats();
        assert_eq!(stats.files, 0);
        assert_eq!(stats.edges, 0);
        assert_eq!(stats.targets, 0);
        assert_eq!(stats.skipped, 0);
        assert_eq!(stats.retained_bytes, 0);
        assert_eq!(stats.peak_modules, 0);
        assert_eq!(stats.seam_reads, 0, "an empty table reads nothing");
        assert!(!index.coverage().complete, "an empty table is not complete");
        assert_eq!(
            index.coverage().input_completeness,
            InputCompleteness::default()
        );
    }
}
