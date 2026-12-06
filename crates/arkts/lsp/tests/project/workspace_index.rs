//! The workspace index: the reverse-dependency + file-edge index, its coverage
//! ledger, and the host-level build/reuse contract.
//!
//! The tests below are behavioural, not structural: they assert the *answers*
//! (exact edge sets, importer sets, ledger entries, read counts, rebuild
//! counts) so a change that drops a mechanism — the reverse-edge insertion, the
//! ledger, the revision key — turns a named test red.
//!
//! # Fixture
//!
//! Most tests use a hermetic in-memory project (the one that exercises project
//! rediscovery builds its own temporary directory on disk): one ArkTS source
//! root with ten files —
//!
//! ```text
//! /wi/project/entry/src/main/ets/
//! ├── main.ets      two named imports from './lib', a namespace import of
//! │                 './util', a default import from './def', a named import
//! │                 from './sub/deep', an unresolved './nope', a bare
//! │                 (binding-less) './bare'
//! ├── second.ets    one named import from './lib'
//! ├── lib.ets       exports helper + class Box        <- two importers
//! ├── util.ets      exports utilValue                 <- namespace target
//! ├── def.ets       export default function           <- default target
//! ├── sub/deep.ets  exports deep                      <- subdirectory target
//! ├── barrel.ets    `export { helper } from './lib'` + `export * from './util'`
//! ├── cycle_a.ets   imports './cycle_b'
//! ├── cycle_b.ets   imports './cycle_a'               <- cyclic pair
//! └── orphan.ets    no imports, no importers
//! ```
//!
//! Individual tests register extra files of their own — a self-importing file,
//! a consumer that resolves a name through the barrel, a consumer that resolves
//! a name through an import-forwarded barrel, a file whose import
//! carries an explicit `.ets` extension, a non-source file reached through the
//! import closure, a `.txt` buffer the client declared as ArkTS, and a
//! non-canonical URI spelling — without changing this shared table.
//!
//! # Coverage
//!
//! Success (exact forward edges and reverse sets, an authoritative verdict after
//! a preload, zero provider reads), boundary (an indexed but unimported file vs.
//! a path absent from the table; the cyclic pair; namespace, barrel, self-import,
//! non-source-buffer and non-canonical spellings), failure (a table file without
//! parser inputs, a non-source closure file, a truncated load, an unanswerable
//! provider and an unobserved disk file each ledger or fail closed without
//! inventing entries), cleanup/ownership (a captured index keeps answering while
//! the host moves on; retained bytes do not grow with source bodies) and host (N
//! repeated lookups build once, an unrelated edit rebuilds exactly once, a moved
//! completeness claim moves the revision, and observations that change nothing
//! leave it alone).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::analysis::item_tree::ImportedName;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::analysis::snapshot::InputCompleteness;
use arkts_lsp::analysis::workspace_index::{
    ImportEdge, PathStatus, SkipReason, SkippedFile, WorkspaceIndex,
};
use arkts_lsp::base_db::{
    DEFAULT_DIR_ENTRY_LIMIT, DirAnswer, InputError, InputTransaction, InputView, LoaderIo,
    MemLoaderIo, SeamView, SourceRootConfig,
};
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::references;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::{LanguageMode, SyntaxFeatureSet};
use arkts_lsp::text::{Document, LanguageKind, TextRange, path_to_uri};
use arkts_lsp_test_support::coords::position_after;
use arkts_lsp_test_support::protocol::path_uri as uri;

// ---------------------------------------------------------------- fixture

const ROOT: &str = "/wi/project";
const ETS: &str = "/wi/project/entry/src/main/ets";
const MAIN: &str = "/wi/project/entry/src/main/ets/main.ets";
const SECOND: &str = "/wi/project/entry/src/main/ets/second.ets";
const LIB: &str = "/wi/project/entry/src/main/ets/lib.ets";
const UTIL: &str = "/wi/project/entry/src/main/ets/util.ets";
const DEF: &str = "/wi/project/entry/src/main/ets/def.ets";
const DEEP: &str = "/wi/project/entry/src/main/ets/sub/deep.ets";
const BARREL: &str = "/wi/project/entry/src/main/ets/barrel.ets";
const CYCLE_A: &str = "/wi/project/entry/src/main/ets/cycle_a.ets";
const CYCLE_B: &str = "/wi/project/entry/src/main/ets/cycle_b.ets";
const ORPHAN: &str = "/wi/project/entry/src/main/ets/orphan.ets";
const NOTES: &str = "/wi/project/entry/src/main/ets/notes.json5";
const DATA: &str = "/wi/project/entry/src/main/ets/data.json";
const GHOST: &str = "/wi/elsewhere/ghost.ets";
/// A second, single-file fixture (see the self-import test): the file imports
/// its own module path.
const SELF_IMPORTING: &str = "/wi/project/entry/src/main/ets/self_importing.ets";
/// A file that resolves a name through `barrel.ets`; it exists only in the
/// barrel test's own fixture.
const THROUGH: &str = "/wi/project/entry/src/main/ets/through.ets";
/// A barrel that forwards an *imported* binding (`import { helper } …;
/// export { helper };` — the `@kit.*` shape) and a consumer that imports the
/// name through it; they exist only in the import-forwarding test's fixture.
const FORWARD_BARREL: &str = "/wi/project/entry/src/main/ets/forward_barrel.ets";
const FORWARD_THROUGH: &str = "/wi/project/entry/src/main/ets/forward_through.ets";
/// A `.txt` buffer a client declares as ArkTS; it is never enumerated, only
/// published into the input table by the test that declares it.
const SCRATCH: &str = "/wi/project/entry/src/main/ets/scratch.txt";
/// Extra source files the ledger and revision tests register on top of the
/// shared fixture.
const DELTA: &str = "/wi/project/entry/src/main/ets/delta.ets";
const FRESH: &str = "/wi/project/entry/src/main/ets/fresh.ets";
/// The normalized spelling of the file the non-canonical-URI test opens under a
/// path that still contains `..`.
const ODD: &str = "/wi/project/entry/src/main/ets/odd.ets";

const MAIN_TEXT: &str = "import { helper, Box as Boxed } from './lib';\n\
                         import * as util from './util';\n\
                         import thing from './def';\n\
                         import { deep } from './sub/deep';\n\
                         import { gone } from './nope';\n\
                         import './bare';\n\
                         export const total = helper;\n";
const SECOND_TEXT: &str = "import { helper } from './lib';\n\
                           export const second = helper;\n";
const LIB_TEXT: &str = "export const helper = 1;\n\
                        export class Box {}\n";
const UTIL_TEXT: &str = "export const utilValue = 1;\n";
const DEF_TEXT: &str = "export default function thing() {\n\
                            return 1;\n\
                        }\n";
const DEEP_TEXT: &str = "export const deep = 1;\n";
const BARREL_TEXT: &str = "export { helper } from './lib';\n\
                           export * from './util';\n";
const CYCLE_A_TEXT: &str = "import { b } from './cycle_b';\n\
                            export const a = 1;\n";
const CYCLE_B_TEXT: &str = "import { a } from './cycle_a';\n\
                            export const b = 1;\n";
const ORPHAN_TEXT: &str = "export const orphan = 1;\n";
/// The self-importing fixture file: its one import resolves to itself.
const SELF_IMPORTING_TEXT: &str = "import { alpha } from './self_importing';\n\
                                   export const alpha = 1;\n";
/// The text `orphan.ets` is opened with in the rebuild test: it now imports
/// `./lib`, so the edit is observable in the reverse map.
const ORPHAN_IMPORTING_TEXT: &str = "import { helper } from './lib';\n\
                                     export const orphan = helper;\n";
/// The two non-source bodies the ledger tests publish into the input table.
const DATA_TEXT: &str = "{ \"kind\": \"data\" }\n";
const NOTES_TEXT: &str = "{ \"name\": \"entry\" }\n";
/// A consumer whose one binding resolves through the barrel to `lib.ets`.
const THROUGH_TEXT: &str = "import { helper } from './barrel';\n\
                            export const viaBarrel = helper;\n";
/// A barrel that forwards the *imported* binding `helper`: one import edge of
/// its own onto `lib.ets`, and one import-forwarded export row.
const FORWARD_BARREL_TEXT: &str = "import { helper } from './lib';\n\
                                   export { helper };\n";
/// A consumer whose binding resolves through the import-forwarded barrel.
const FORWARD_THROUGH_TEXT: &str = "import { helper } from './forward_barrel';\n\
                                    export const viaForward = helper;\n";
/// A `.txt` buffer declared as ArkTS: its import is indexed like any other.
const SCRATCH_TEXT: &str = "import { helper } from './lib';\n\
                            export const scratch = helper;\n";
/// A source file whose relative import reaches the non-source `notes.json5`
/// through the preload's own import closure.
const DELTA_NON_SOURCE_TEXT: &str = "import { data } from './notes.json5';\n\
                                     export const delta = 1;\n";
/// A source file whose import carries the explicit `.ets` extension.
const DELTA_EXPLICIT_TEXT: &str = "import { helper } from './lib.ets';\n\
                                   export const delta = helper;\n";
/// A source file with no imports of its own.
const FRESH_TEXT: &str = "export const fresh = 1;\n";
/// The text the non-canonical-URI test opens: its `./lib` would resolve if the
/// spelling were owned by the source root.
const ODD_TEXT: &str = "import { helper } from './lib';\n\
                        export const odd = helper;\n";

/// Every fixture file, sorted by path (the order `files()` must return).
const ALL_FILES: &[&str] = &[
    BARREL, CYCLE_A, CYCLE_B, DEF, LIB, MAIN, ORPHAN, SECOND, DEEP, UTIL,
];

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "r3-workspace-index".to_string(),
    })
}

/// The hermetic disk: ten source files under one source root.
fn fixture() -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT)
        .add_file(SECOND, SECOND_TEXT)
        .add_file(LIB, LIB_TEXT)
        .add_file(UTIL, UTIL_TEXT)
        .add_file(DEF, DEF_TEXT)
        .add_file(DEEP, DEEP_TEXT)
        .add_file(BARREL, BARREL_TEXT)
        .add_file(CYCLE_A, CYCLE_A_TEXT)
        .add_file(CYCLE_B, CYCLE_B_TEXT)
        .add_file(ORPHAN, ORPHAN_TEXT);
    io
}

// divergence: the signature differs from arkts_lsp_test_support::snapshot::host_with (arity or return type).
fn host_with(io: &Arc<MemLoaderIo>) -> AnalysisHost {
    AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io.clone())
}

// divergence: the signature differs from arkts_lsp_test_support::snapshot::preloaded_host (arity or return type).
/// A host whose project preload published the whole fixture: the state every
/// "authoritative answer" test starts from.
fn preloaded_host(io: &Arc<MemLoaderIo>) -> AnalysisHost {
    let mut host = host_with(io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty() && !load.report.truncated,
        "the fixture preload is clean: {:?}",
        load.report
    );
    assert_eq!(load.targets.len(), ALL_FILES.len(), "{:?}", load.targets);
    assert!(
        host.project_inputs_complete(),
        "the fixture load enumerated every target: {:?}",
        host.input_completeness()
    );
    host
}

/// [`preloaded_host`] for a fixture that registers files of its own: the same
/// clean-load checks, with the caller stating how many targets it expects.
fn preloaded_host_with_extra_targets(io: &Arc<MemLoaderIo>, targets: usize) -> AnalysisHost {
    let mut host = host_with(io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty() && !load.report.truncated,
        "the fixture preload is clean: {:?}",
        load.report
    );
    assert_eq!(load.targets.len(), targets, "{:?}", load.targets);
    assert!(
        host.project_inputs_complete(),
        "the fixture load enumerated every target: {:?}",
        host.input_completeness()
    );
    host
}

fn open(host: &mut AnalysisHost, path: &str, version: i32, text: &str) {
    host.open(Document::from_path(
        uri(path),
        Path::new(path),
        version,
        text,
    ));
}

fn paths(paths: &[&str]) -> Vec<PathBuf> {
    paths.iter().map(PathBuf::from).collect()
}

/// The byte range of `token` on the fixture line that spells `anchor`.
///
/// The anchor is the specifier, which the import clause spells *after* the
/// names, so the line start is found by walking back from the anchor rather
/// than by taking the anchor's own offset.
fn range_in_line(text: &str, anchor: &str, token: &str) -> TextRange {
    let at = text.find(anchor).expect("anchor in the fixture text");
    let line_start = text[..at].rfind('\n').map_or(0, |offset| offset + 1);
    let line_end = text[line_start..]
        .find('\n')
        .map_or(text.len(), |offset| line_start + offset);
    let line = &text[line_start..line_end];
    let found = line.find(token).expect("token on the anchored line") + line_start;
    TextRange::new((found as u32).into(), ((found + token.len()) as u32).into())
}

/// A named-import edge, with both spans read off the fixture text.
fn named_edge(specifier: &str, binding: &str, imported: &str, target: &str) -> ImportEdge {
    ImportEdge {
        target: PathBuf::from(target),
        target_uri: uri(target),
        specifier: specifier.to_string(),
        binding: binding.to_string(),
        binding_range: range_in_line(MAIN_TEXT, specifier, binding),
        imported: ImportedName::Named {
            name: imported.to_string(),
            name_range: range_in_line(MAIN_TEXT, specifier, imported),
        },
    }
}

fn default_edge(specifier: &str, binding: &str, target: &str) -> ImportEdge {
    ImportEdge {
        target: PathBuf::from(target),
        target_uri: uri(target),
        specifier: specifier.to_string(),
        binding: binding.to_string(),
        binding_range: range_in_line(MAIN_TEXT, specifier, binding),
        imported: ImportedName::Default,
    }
}

fn namespace_edge(specifier: &str, binding: &str, target: &str) -> ImportEdge {
    ImportEdge {
        target: PathBuf::from(target),
        target_uri: uri(target),
        specifier: specifier.to_string(),
        binding: binding.to_string(),
        binding_range: range_in_line(MAIN_TEXT, specifier, binding),
        imported: ImportedName::Namespace,
    }
}

/// `main.ets`'s resolved edges, in source order: the exact set the index must
/// hold. `./nope` resolves to nothing and the bare `./bare` import binds no
/// name, so neither produces an edge.
fn main_edges() -> Vec<ImportEdge> {
    vec![
        named_edge("./lib", "helper", "helper", LIB),
        named_edge("./lib", "Boxed", "Box", LIB),
        namespace_edge("./util", "util", UTIL),
        default_edge("./def", "thing", DEF),
        named_edge("./sub/deep", "deep", "deep", DEEP),
    ]
}

/// The whole index rendered deterministically: files in path order, each
/// file's edges in source order, each file's importers in path order. Used for
/// the determinism test (an exact literal, so a reordering across builds or
/// runs fails here).
fn render(index: &WorkspaceIndex) -> String {
    let mut out = String::new();
    for path in index.files() {
        out.push_str(&format!("file {}\n", rendered_path(path)));
        for edge in index.imports_of(path) {
            out.push_str(&format!(
                "  import {} -> {} as {} ({})\n",
                edge.specifier,
                rendered_path(&edge.target),
                edge.binding,
                edge.imported_name().unwrap_or("<module>"),
            ));
        }
        let importers = index.importers_of(path);
        if !importers.is_empty() {
            let names: Vec<String> = importers.iter().map(|path| rendered_path(path)).collect();
            out.push_str(&format!("  importers {}\n", names.join(", ")));
        }
    }
    out
}

fn rendered_path(path: &Path) -> String {
    path.display().to_string().replace('\\', "/")
}

/// The two pieces of host state a snapshot exposes that a memoized reader keys
/// on: the revision and the completeness claim. Two snapshots sharing the first
/// must agree on the second.
fn claim_stamp(host: &AnalysisHost) -> (u64, InputCompleteness) {
    (host.revision(), host.input_completeness())
}

fn render_locations(locations: &[lsp_types::Location]) -> Vec<String> {
    locations
        .iter()
        .map(|location| {
            format!(
                "{}:{}:{}",
                location.uri.as_str(),
                location.range.start.line,
                location.range.start.character
            )
        })
        .collect()
}

// ---------------------------------------------------------------- success

/// The acceptance test: after a project preload the index holds exactly the
/// fixture's edges and reverse sets, calls the table complete, and performs no
/// provider read while building or answering.
#[test]
fn a_preloaded_project_indexes_every_table_file_with_zero_provider_reads() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let reads = io.read_count();
    let log = io.log().len();

    let index = host.workspace_index();
    assert_eq!(
        index.files(),
        paths(ALL_FILES),
        "every table file is indexed"
    );
    assert_eq!(index.stats().files, ALL_FILES.len());
    assert_eq!(
        index.stats().edges,
        8,
        "5 in main, 1 each in second and the cycle"
    );
    assert_eq!(
        index.stats().targets,
        6,
        "lib, util, def, sub/deep and the two cycle halves"
    );
    assert_eq!(index.stats().peak_modules, ALL_FILES.len());
    assert!(index.stats().retained_bytes > 0);

    // Every target is an indexed file that was loaded exactly once.
    let coverage = index.coverage();
    assert!(coverage.skipped.is_empty(), "{:?}", coverage.skipped);
    assert_eq!(coverage.table_files, ALL_FILES.len());
    assert_eq!(coverage.indexed_files, ALL_FILES.len());
    assert!(
        coverage.complete,
        "a fully enumerated, fully indexed table is authoritative: {:?}",
        coverage.input_completeness
    );
    assert!(coverage.input_completeness.is_complete());

    // The zero-IO contract: build and use, with the provider untouched.
    assert_eq!(index.stats().seam_reads, 0, "the frozen inputs answered");
    assert_eq!(
        io.read_count(),
        reads,
        "no provider read during build or queries"
    );
    assert_eq!(
        io.log().len(),
        log,
        "and the provider log did not move either"
    );
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    assert_eq!(
        graph.seam_reads(),
        0,
        "and the same snapshot answers the graph"
    );
}

/// The exact forward edges of the interesting file, and the reverse sets they
/// produce: one entry per binding, one importer per file.
#[test]
fn the_edge_sets_are_exact_and_reverse_sets_are_sorted_and_deduped() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let index = host.workspace_index();

    assert_eq!(index.imports_of(Path::new(MAIN)), main_edges().as_slice());
    assert_eq!(
        index.imports_of(Path::new(SECOND)).len(),
        1,
        "second.ets imports only ./lib"
    );

    // Two of main.ets's bindings land on lib.ets; the reverse set holds the
    // importing *file* once per file, sorted.
    assert_eq!(
        index.importers_of(Path::new(LIB)),
        paths(&[MAIN, SECOND]),
        "deduped by importer and sorted by path"
    );
    assert_eq!(index.importers_of(Path::new(UTIL)), paths(&[MAIN]));
    assert_eq!(index.importers_of(Path::new(DEF)), paths(&[MAIN]));
    assert_eq!(index.importers_of(Path::new(DEEP)), paths(&[MAIN]));
    assert_eq!(
        index.targets().cloned().collect::<Vec<PathBuf>>(),
        paths(&[CYCLE_A, CYCLE_B, DEF, LIB, DEEP, UTIL]),
        "targets are sorted by path"
    );

    // Every reverse entry is an indexed file, and every edge target is a key.
    for source in index.files() {
        for edge in index.imports_of(source) {
            assert!(
                index.importers_of(&edge.target).contains(source),
                "{} is missing from the reverse set of {}",
                source.display(),
                edge.target.display()
            );
        }
    }
}

/// The index agrees with today's `ModuleGraph` reverse query on the same
/// snapshot, probe by probe: it re-implements no resolution semantics of its
/// own.
///
/// The fixture holds no self-importing file, which is the one case the two
/// answers deliberately differ on (the index is a superset — see
/// `a_self_import_is_an_edge_here_and_the_graph_reverse_query_omits_it`). The
/// probe set and the number of cross-checked entries are asserted, so an empty
/// or truncated index cannot pass this test by never entering the loop.
#[test]
fn the_index_agrees_with_the_module_graph_reverse_query() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let index = host.workspace_index();
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    let mut probes: Vec<PathBuf> = index.files().to_vec();
    probes.extend(index.targets().cloned());
    probes.sort();
    probes.dedup();
    assert_eq!(
        probes,
        paths(ALL_FILES),
        "the probe set is the whole table: the loop below is not vacuous"
    );
    assert!(index.targets().count() > 0, "and it has targets to compare");

    let mut checked = 0usize;
    let mut with_importers = 0usize;
    for probe in &probes {
        let mut from_graph: Vec<PathBuf> = graph
            .reverse_dependencies(probe)
            .into_iter()
            .map(|importer| importer.file.path.clone())
            .collect();
        from_graph.sort();
        from_graph.dedup();
        checked += from_graph.len();
        if !from_graph.is_empty() {
            with_importers += 1;
        }
        assert_eq!(
            index.importers_of(probe),
            from_graph.as_slice(),
            "the index and the graph disagree about {}",
            probe.display()
        );
    }
    assert_eq!(
        checked, 7,
        "every reverse entry was cross-checked: lib 2, util/def/sub-deep/cycle_a/cycle_b 1 each"
    );
    assert_eq!(
        with_importers, 6,
        "six probes answer a non-empty reverse set"
    );
    assert_eq!(graph.seam_reads(), 0, "the agreement check reads nothing");
}

/// A self-import is a real edge and the index keeps it: a file that imports
/// its own module path is its own importer, and a rename consumer must rewrite
/// the specifier it spells.
///
/// `ModuleGraph::reverse_dependencies` answers the narrower question — the
/// *other* files that reference the target — so it skips `path == target` and
/// reports nothing here. This is the index's one deliberate superset over that
/// query, and the graph's empty answer must not be read as "nothing imports
/// this file".
#[test]
fn a_self_import_is_an_edge_here_and_the_graph_reverse_query_omits_it() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(SELF_IMPORTING, SELF_IMPORTING_TEXT);
    let mut host = host_with(&io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty() && !load.report.truncated,
        "{load:?}"
    );
    assert!(
        host.project_inputs_complete(),
        "{:?}",
        host.input_completeness()
    );

    let index = host.workspace_index();
    assert_eq!(index.files(), paths(&[SELF_IMPORTING]));
    assert_eq!(index.stats().files, 1);
    assert_eq!(index.stats().edges, 1);
    assert_eq!(index.stats().targets, 1);
    assert_eq!(index.stats().peak_modules, 1);
    assert!(index.coverage().complete);
    assert_eq!(
        index.importers_of(Path::new(SELF_IMPORTING)),
        paths(&[SELF_IMPORTING]),
        "the file imports itself"
    );
    assert_eq!(index.imports_of(Path::new(SELF_IMPORTING)).len(), 1);
    assert_eq!(
        index.imports_of(Path::new(SELF_IMPORTING))[0].target,
        PathBuf::from(SELF_IMPORTING)
    );

    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    assert!(
        graph
            .reverse_dependencies(Path::new(SELF_IMPORTING))
            .is_empty(),
        "the graph's query is about *other* files: it skips the target itself"
    );
}

// --------------------------------------------------------------- boundary

/// The index's reverse answer is a deliberate superset of
/// `ModuleGraph::reverse_dependencies`: the one extra element is the target's
/// own self-import edge (a rename must rewrite the specifier a file spells for
/// itself). For every probe the index knows, filtering `importers_of(path)` by
/// `!= path` reproduces the graph's narrower question exactly — including the
/// self-importing file, where the raw answers differ.
#[test]
fn a_consumer_that_filters_the_self_edge_reproduces_the_graph_exactly() {
    let io = fixture();
    io.add_file(SELF_IMPORTING, SELF_IMPORTING_TEXT);
    let mut host = preloaded_host_with_extra_targets(&io, ALL_FILES.len() + 1);
    let index = host.workspace_index();
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);

    // The raw answers differ on exactly the self-importing file.
    assert_eq!(
        index.importers_of(Path::new(SELF_IMPORTING)),
        paths(&[SELF_IMPORTING]),
        "the index keeps the file's own edge"
    );
    let selfish_from_graph: Vec<PathBuf> = graph
        .reverse_dependencies(Path::new(SELF_IMPORTING))
        .into_iter()
        .map(|importer| importer.file.path.clone())
        .collect();
    assert!(
        selfish_from_graph.is_empty(),
        "the graph's query is the other files, so it skips the target itself"
    );

    // For every probe, the documented filter reproduces the graph exactly.
    let mut probes: Vec<PathBuf> = index.files().to_vec();
    probes.extend(index.targets().cloned());
    probes.sort();
    probes.dedup();
    assert_eq!(
        probes,
        paths(&[
            BARREL,
            CYCLE_A,
            CYCLE_B,
            DEF,
            LIB,
            MAIN,
            ORPHAN,
            SECOND,
            SELF_IMPORTING,
            DEEP,
            UTIL,
        ]),
        "the probe set is the whole table, built before any answer is read"
    );

    let mut with_a_self_edge = 0usize;
    for probe in &probes {
        let filtered: Vec<PathBuf> = index
            .importers_of(probe)
            .iter()
            .filter(|importer| importer.as_path() != probe.as_path())
            .cloned()
            .collect();
        let mut from_graph: Vec<PathBuf> = graph
            .reverse_dependencies(probe)
            .into_iter()
            .map(|importer| importer.file.path.clone())
            .collect();
        from_graph.sort();
        from_graph.dedup();
        assert_eq!(
            filtered,
            from_graph,
            "the filtered index answer disagrees with the graph about {}",
            probe.display()
        );
        if index.importers_of(probe).len() != filtered.len() {
            with_a_self_edge += 1;
        }
    }
    assert_eq!(
        with_a_self_edge, 1,
        "exactly one probe has a self-edge for a consumer to filter out"
    );
    assert_eq!(graph.seam_reads(), 0, "the check reads nothing");
}

/// An indexed file nobody imports answers an empty reverse set **and** says
/// `Indexed`; a path the table never held says `Unknown`. That distinction is
/// the negative-probe contract.
///
/// The empty answers are paired with non-empty ones from the same index, so
/// "empty" is a specific answer here, not the only answer an implementation
/// could give.
#[test]
fn a_file_with_no_importers_is_indexed_while_a_path_off_the_table_is_unknown() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let index = host.workspace_index();

    assert_eq!(index.status_of(Path::new(ORPHAN)), PathStatus::Indexed);
    assert!(index.is_indexed(Path::new(ORPHAN)));
    assert!(index.in_file_table(Path::new(ORPHAN)));
    assert_eq!(
        index.importers_of(Path::new(ORPHAN)),
        Vec::<PathBuf>::new(),
        "nobody imports orphan.ets"
    );
    assert_eq!(
        index.imports_of(Path::new(ORPHAN)),
        Vec::<ImportEdge>::new(),
        "and orphan.ets imports nothing"
    );
    assert!(index.coverage().complete);
    // Positive controls: the same index answers the same two questions with
    // content for files that do have edges.
    assert_eq!(index.importers_of(Path::new(LIB)), paths(&[MAIN, SECOND]));
    assert_eq!(index.imports_of(Path::new(MAIN)), main_edges().as_slice());

    assert_eq!(index.status_of(Path::new(GHOST)), PathStatus::Unknown);
    assert!(!index.is_indexed(Path::new(GHOST)));
    assert!(!index.in_file_table(Path::new(GHOST)));
    assert_eq!(index.importers_of(Path::new(GHOST)), Vec::<PathBuf>::new());
    assert_eq!(index.imports_of(Path::new(GHOST)), Vec::<ImportEdge>::new());
    assert_eq!(index.coverage().skipped_reason(Path::new(GHOST)), None);
}

/// A cyclic import pair terminates and answers both directions.
#[test]
fn a_cyclic_import_pair_indexes_both_directions() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let index = host.workspace_index();

    assert_eq!(index.importers_of(Path::new(CYCLE_A)), paths(&[CYCLE_B]));
    assert_eq!(index.importers_of(Path::new(CYCLE_B)), paths(&[CYCLE_A]));
    assert_eq!(index.imports_of(Path::new(CYCLE_A)).len(), 1);
    assert_eq!(index.imports_of(Path::new(CYCLE_B)).len(), 1);
    assert_eq!(
        index.imports_of(Path::new(CYCLE_A))[0].target,
        PathBuf::from(CYCLE_B)
    );
    assert_eq!(
        index.imports_of(Path::new(CYCLE_B))[0].target,
        PathBuf::from(CYCLE_A)
    );
    assert_eq!(index.status_of(Path::new(CYCLE_A)), PathStatus::Indexed);
}

/// The barrel boundary, stated as a negative assertion: `export ... from` is
/// an export-table entry, not an import binding, so a barrel is not an importer
/// — and the module graph agrees, which is what "the index answers the same
/// question as today's graph" means. A consumer that treats this index as
/// complete through a barrel would need re-export edges.
///
/// Both "is not in the list" claims are stated against a list that is known to
/// be non-empty (the positive control below), so an index that answered nothing
/// for anything could not pass by satisfying the absences alone.
#[test]
fn a_barrel_reexport_is_not_an_import_edge_and_the_graph_agrees() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let index = host.workspace_index();

    assert_eq!(index.status_of(Path::new(BARREL)), PathStatus::Indexed);
    assert_eq!(
        index.imports_of(Path::new(BARREL)),
        Vec::<ImportEdge>::new(),
        "a re-export binds no local name"
    );
    // Positive control: the reverse sets the barrel is absent from do hold the
    // real importers.
    assert_eq!(index.importers_of(Path::new(LIB)), paths(&[MAIN, SECOND]));
    assert_eq!(index.importers_of(Path::new(UTIL)), paths(&[MAIN]));
    assert!(
        !index
            .importers_of(Path::new(LIB))
            .contains(&PathBuf::from(BARREL)),
        "the barrel is not in lib.ets's reverse set"
    );
    assert!(
        !index
            .importers_of(Path::new(UTIL))
            .contains(&PathBuf::from(BARREL)),
        "and not in util.ets's either"
    );

    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    for (target, expected) in [(LIB, paths(&[MAIN, SECOND])), (UTIL, paths(&[MAIN]))] {
        let mut from_graph: Vec<PathBuf> = graph
            .reverse_dependencies(Path::new(target))
            .into_iter()
            .map(|importer| importer.file.path.clone())
            .collect();
        from_graph.sort();
        from_graph.dedup();
        assert_eq!(
            from_graph, expected,
            "the graph answers its own non-empty list for {target}"
        );
        assert!(
            !from_graph.contains(&PathBuf::from(BARREL)),
            "the graph's own answer omits the barrel too ({target})"
        );
    }
}

/// The sharper half of the barrel boundary: a binding that resolves *through* a
/// barrel is an edge onto the **declaration site**, not onto the barrel. A
/// rename consumer therefore sees `through -> lib` and never learns that the
/// pair goes through `barrel.ets`; only the spelling still names the barrel.
#[test]
fn a_binding_resolved_through_a_barrel_points_at_the_declaration_site() {
    let io = fixture();
    io.add_file(THROUGH, THROUGH_TEXT);
    let mut host = preloaded_host_with_extra_targets(&io, ALL_FILES.len() + 1);
    let index = host.workspace_index();

    let edges = index.imports_of(Path::new(THROUGH));
    assert_eq!(edges.len(), 1);
    assert_eq!(
        edges[0].specifier, "./barrel",
        "the spelling stays the barrel"
    );
    assert_eq!(
        edges[0].target,
        PathBuf::from(LIB),
        "but the target is where the name is declared"
    );
    assert_eq!(edges[0].binding, "helper");
    assert_eq!(edges[0].imported_name(), Some("helper"));
    assert_eq!(
        index.importers_of(Path::new(LIB)),
        paths(&[MAIN, SECOND, THROUGH])
    );
    assert_eq!(
        index.importers_of(Path::new(BARREL)),
        Vec::<PathBuf>::new(),
        "the barrel is nobody's target"
    );
}

/// The import-forwarded export is the same identity as the direct re-export: a
/// barrel that writes `import { helper } …; export { helper };` forwards its
/// own binding, so a consumer importing through it is an edge onto the
/// **declaration file** while the spelling still names the barrel. The barrel's
/// own import clause is an edge onto the same declaration, so the barrel is a
/// real importer — the difference from
/// [`a_barrel_reexport_is_not_an_import_edge_and_the_graph_agrees`], where the
/// `export … from` form binds no local name.
#[test]
fn an_import_forwarded_export_points_the_consumer_at_the_declaration_site() {
    let io = fixture();
    io.add_file(FORWARD_BARREL, FORWARD_BARREL_TEXT)
        .add_file(FORWARD_THROUGH, FORWARD_THROUGH_TEXT);
    let mut host = preloaded_host_with_extra_targets(&io, ALL_FILES.len() + 2);
    let index = host.workspace_index();

    let edges = index.imports_of(Path::new(FORWARD_THROUGH));
    assert_eq!(edges.len(), 1, "one binding, one edge");
    assert_eq!(
        edges[0].specifier, "./forward_barrel",
        "the spelling stays the barrel"
    );
    assert_eq!(
        edges[0].target,
        PathBuf::from(LIB),
        "but the target is where the name is declared"
    );
    assert_eq!(edges[0].binding, "helper");
    assert_eq!(edges[0].imported_name(), Some("helper"));

    // The barrel's own import clause is an edge onto the same declaration.
    let barrel_edges = index.imports_of(Path::new(FORWARD_BARREL));
    assert_eq!(barrel_edges.len(), 1);
    assert_eq!(barrel_edges[0].specifier, "./lib");
    assert_eq!(barrel_edges[0].target, PathBuf::from(LIB));
    assert_eq!(
        index.importers_of(Path::new(LIB)),
        paths(&[FORWARD_BARREL, FORWARD_THROUGH, MAIN, SECOND]),
        "both the forwarding barrel and its consumer are importers of lib.ets"
    );
}

/// The namespace import is one edge onto the whole target module: the binding
/// is the alias, and `imported_name()` says "no exported name".
#[test]
fn a_namespace_import_is_one_edge_onto_the_whole_module() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let index = host.workspace_index();
    let edge = index
        .imports_of(Path::new(MAIN))
        .iter()
        .find(|edge| edge.binding == "util")
        .expect("the namespace import");
    assert_eq!(edge.specifier, "./util");
    assert_eq!(edge.target, PathBuf::from(UTIL));
    assert_eq!(edge.target_uri, uri(UTIL));
    assert!(edge.is_namespace());
    assert_eq!(edge.imported_name(), None);
    assert_eq!(
        edge.binding_range,
        range_in_line(MAIN_TEXT, "./util", "util")
    );
    // A named import answers the exported name instead.
    let named = &index.imports_of(Path::new(MAIN))[0];
    assert_eq!(named.imported_name(), Some("helper"));
    assert!(!named.is_namespace());
}

/// A file that is not a check target at all — a `.txt` buffer the client
/// declared as ArkTS — is indexed like any other source file, and the verdict
/// stays `complete`: `complete` means "authoritative over the table", not "the
/// table is exactly the enumerated targets".
#[test]
fn a_declared_non_source_table_file_is_indexed_and_the_verdict_stays_complete() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    assert!(host.declare_language(Path::new(SCRATCH), Some(LanguageKind::ArkTs)));
    let mut transaction = InputTransaction::new();
    transaction.set_file(
        SCRATCH,
        Arc::from(SCRATCH_TEXT),
        None,
        Some(LanguageKind::ArkTs),
    );
    host.apply(transaction);

    let index = host.workspace_index();
    assert_eq!(index.status_of(Path::new(SCRATCH)), PathStatus::Indexed);
    let edges = index.imports_of(Path::new(SCRATCH));
    assert_eq!(edges.len(), 1, "the scratch buffer's own import is indexed");
    assert_eq!(edges[0].target, PathBuf::from(LIB));
    assert_eq!(
        index.importers_of(Path::new(LIB)),
        paths(&[MAIN, SCRATCH, SECOND]),
        "and it is a real importer of lib.ets"
    );
    assert!(index.coverage().skipped.is_empty());
    assert!(
        index.coverage().complete,
        "a fully indexed table is authoritative even when it is not the target set"
    );
}

/// The index's keys are the **spellings** the input table holds. A document
/// opened under a URI with a redundant `..` is indexed under that spelling,
/// answers `Unknown` under the normalized one, and resolves none of its
/// bindings — because the source-root test compares the raw path. The graph is
/// blind in the same way, so this is the input policy the index inherits rather
/// than a divergence: a caller must ask with the snapshot's spelling.
#[test]
fn a_non_canonical_uri_spelling_is_indexed_under_its_spelling_only() {
    let io = fixture();
    io.add_file(ODD, ODD_TEXT);
    let mut host = host_with(&io);
    let spelled = "/wi/project/entry/src/../src/main/ets/odd.ets";
    open(&mut host, spelled, 1, ODD_TEXT);

    let index = host.workspace_index();
    assert_eq!(
        index.files(),
        paths(&[spelled]),
        "the snapshot keeps the spelling it was given"
    );
    assert_eq!(index.status_of(Path::new(spelled)), PathStatus::Indexed);
    assert_eq!(
        index.status_of(Path::new(ODD)),
        PathStatus::Unknown,
        "the normalized spelling is not a key of this index"
    );
    assert_eq!(
        index.imports_of(Path::new(spelled)),
        Vec::<ImportEdge>::new(),
        "and the file resolves nothing under a spelling no source root owns"
    );
    assert_eq!(index.importers_of(Path::new(LIB)), Vec::<PathBuf>::new());

    // The graph's reverse query over the same snapshot is equally blind, so the
    // index and today's answer agree — the boundary is upstream of both.
    let snapshot = host.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let from_graph: Vec<PathBuf> = graph
        .reverse_dependencies(Path::new(LIB))
        .into_iter()
        .map(|importer| importer.file.path.clone())
        .collect();
    assert!(
        from_graph.is_empty(),
        "the graph reports no importer either: {from_graph:?}"
    );
}

// ---------------------------------------------------------------- failure

/// A table file the platform cannot parse is **ledgered**, not dropped, and
/// the verdict fails closed even though the project enumeration itself is
/// complete: the two facts are independent, which is exactly why the ledger
/// exists. Two such files make the ledger's own ordering (by path) visible.
#[test]
fn a_table_file_with_no_parser_inputs_is_ledgered_and_the_verdict_fails_closed() {
    let io = fixture();
    io.add_file(NOTES, NOTES_TEXT).add_file(DATA, DATA_TEXT);
    let mut host = preloaded_host(&io);
    assert!(
        host.project_inputs_complete(),
        "the source enumeration is untouched by a non-source file"
    );

    // Publish the non-source files into the table, exactly as a caller that
    // read a manifest would.
    let mut transaction = InputTransaction::new();
    transaction.set_file(DATA, Arc::from(DATA_TEXT), None, None);
    transaction.set_file(NOTES, Arc::from(NOTES_TEXT), None, None);
    host.apply(transaction);

    let index = host.workspace_index();
    let coverage = index.coverage();
    assert_eq!(
        coverage.skipped,
        vec![
            SkippedFile {
                path: PathBuf::from(DATA),
                reason: SkipReason::NoParserInputs,
            },
            SkippedFile {
                path: PathBuf::from(NOTES),
                reason: SkipReason::NoParserInputs,
            },
        ],
        "the skipped files are named with their reason, sorted by path"
    );
    assert_eq!(
        coverage.skipped_reason(Path::new(NOTES)),
        Some(SkipReason::NoParserInputs)
    );
    assert_eq!(coverage.table_files, ALL_FILES.len() + 2);
    assert_eq!(coverage.indexed_files, ALL_FILES.len());
    assert_eq!(index.stats().skipped, 2);
    assert!(
        !index.files().contains(&PathBuf::from(NOTES)),
        "a skipped file is not indexed"
    );

    // The two verdicts are not the same question.
    assert!(
        index.coverage().input_completeness.is_complete(),
        "the project load itself is still complete"
    );
    assert!(
        !coverage.complete,
        "but the index is not authoritative over the table: one file was skipped"
    );
    assert_eq!(
        index.status_of(Path::new(NOTES)),
        PathStatus::Skipped,
        "the path is in the table but not in the index"
    );
    assert!(index.in_file_table(Path::new(NOTES)));
    assert!(!index.is_indexed(Path::new(NOTES)));

    // The rest of the index is unaffected, and still readable.
    assert_eq!(index.importers_of(Path::new(LIB)), paths(&[MAIN, SECOND]));
}

/// A load the budget cut short is reported as incomplete without inventing
/// ledger entries: files the load never read are not table files at all, so
/// the *completeness record* is what reports them, and the index answers only
/// about what it has.
#[test]
fn a_truncated_project_load_reports_incomplete_without_inventing_skips() {
    let io = fixture();
    let mut host = host_with(&io).with_load_budget(LoadBudget {
        max_files: 3,
        max_dirs: 1024,
        max_rounds: 4,
        ..LoadBudget::default()
    });
    let load = host.preload_project();
    assert!(load.report.truncated, "the budget cut the walk: {load:?}");
    assert_eq!(load.targets.len(), ALL_FILES.len());

    let index = host.workspace_index();
    let coverage = index.coverage();
    assert!(
        !coverage.complete,
        "a prefix of the project is not authoritative"
    );
    assert!(coverage.input_completeness.truncated);
    assert!(
        coverage.input_completeness.loaded < coverage.input_completeness.targets,
        "{:?}",
        coverage.input_completeness
    );
    assert!(
        coverage.skipped.is_empty(),
        "files the load never read are absent, not skipped: {:?}",
        coverage.skipped
    );
    assert_eq!(
        index.files(),
        paths(&[BARREL, CYCLE_A, CYCLE_B]),
        "the table holds exactly the reads the budget allowed, in target order"
    );
    assert_eq!(
        index.files().len(),
        coverage.input_completeness.loaded,
        "the index holds exactly what the table holds"
    );
}

/// A file the *preload's own import closure* drags into the table — a relative
/// import of a non-source file — is ledgered by the index while the **load
/// itself stays complete**. The two verdicts are independent evidence:
/// [`InputCompleteness`] is complete (the closure read everything the
/// enumeration asked for) and [`CoverageLedger::complete`] is `false` (the table
/// holds a file the index cannot parse).
#[test]
fn a_non_source_file_reached_through_the_import_closure_is_ledgered() {
    let io = fixture();
    io.add_file(DELTA, DELTA_NON_SOURCE_TEXT)
        .add_file(NOTES, NOTES_TEXT);
    let mut host = host_with(&io);
    let load = host.preload_project();
    assert!(!load.report.truncated);
    assert_eq!(load.targets.len(), ALL_FILES.len() + 1);
    assert_eq!(
        load.report.failures,
        Vec::<(PathBuf, InputError)>::new(),
        "the closure read everything it needed: a non-source target is not a failure"
    );
    assert!(host.project_inputs_complete());

    let index = host.workspace_index();
    let coverage = index.coverage();
    assert!(
        coverage.input_completeness.is_complete(),
        "the load's own record is complete: {:?}",
        coverage.input_completeness
    );
    assert_eq!(
        coverage.skipped,
        vec![SkippedFile {
            path: PathBuf::from(NOTES),
            reason: SkipReason::NoParserInputs,
        }],
        "the closure pulled delta.ets's non-source target into the table"
    );
    assert!(
        !coverage.complete,
        "and the *ledger* is the only thing that fails the verdict closed"
    );
    assert_eq!(index.status_of(Path::new(DELTA)), PathStatus::Indexed);
    assert_eq!(
        index.status_of(Path::new(NOTES)),
        PathStatus::Skipped,
        "a table file the index cannot parse is Skipped, not Unknown"
    );
    assert_eq!(
        index.imports_of(Path::new(DELTA)),
        Vec::<ImportEdge>::new(),
        "a specifier that resolves to an unparseable file binds nothing"
    );
    assert_eq!(index.stats().edges, 8);
    assert_eq!(index.stats().files, ALL_FILES.len() + 1);
    assert!(!index.files().contains(&PathBuf::from(NOTES)));
}

/// An import that carries the explicit `.ets` extension makes the candidate
/// ladder probe `<file>/index.ets`, and a file read as a directory is
/// **absence** — not an unanswerable read. The load records no failure, the
/// completeness record is complete, and the edge still binds the file the
/// specifier names (never a `lib.ets/index.*` candidate).
#[test]
fn an_explicit_extension_import_binds_and_leaves_the_load_complete() {
    let io = fixture();
    io.add_file(DELTA, DELTA_EXPLICIT_TEXT);

    assert_eq!(
        io.read_dir(Path::new(LIB), DEFAULT_DIR_ENTRY_LIMIT).err(),
        Some(InputError::not_found(LIB)),
        "a registered file read as a directory is NotFound, not an unanswerable read"
    );
    let io_view: &dyn LoaderIo = io.as_ref();
    assert_eq!(
        SeamView::new(io_view).answer_dir(Path::new(LIB)),
        DirAnswer::Missing,
        "so the `<file>/index.ets` probe publishes absence, not a failure"
    );

    let mut host = host_with(&io);
    let load = host.preload_project();
    assert!(!load.report.truncated);
    assert_eq!(
        load.report.failures,
        Vec::<(PathBuf, InputError)>::new(),
        "a healthy project's explicit-extension import is not a load failure"
    );
    assert!(host.input_completeness().is_complete());
    assert!(host.project_inputs_complete());

    let index = host.workspace_index();
    assert_eq!(index.status_of(Path::new(DELTA)), PathStatus::Indexed);
    let edges = index.imports_of(Path::new(DELTA));
    assert_eq!(edges.len(), 1, "the edge still resolves: {edges:?}");
    assert_eq!(edges[0].specifier, "./lib.ets");
    assert_eq!(
        edges[0].target,
        PathBuf::from(LIB),
        "and binds the file the specifier names, not a `<file>/index.*` candidate"
    );
    assert_eq!(edges[0].binding, "helper");
    assert_eq!(edges[0].imported_name(), Some("helper"));
    assert!(
        index.coverage().skipped.is_empty(),
        "nothing was skipped: both files parsed"
    );
    assert!(
        index.coverage().complete,
        "and the verdict is authoritative: the loader has no failure to report"
    );
}

/// The negative direction of the absence classification, stated so a provider
/// cannot buy "no spurious failures" by calling everything absent: a path the
/// provider genuinely could not answer still answers `Unreadable`, still lands
/// in the load's `failures`, and still leaves the table incomplete.
///
/// The sharpest control is the injected *file* failure: the very path that is
/// `NotFound` when the store holds it as a healthy file must be `Unreadable`
/// when the store was told that reading it fails. The two answers differ for
/// one path, so the classification is a statement about the provider's
/// knowledge, not a blanket "files are absent".
#[test]
fn a_provider_that_could_not_answer_still_fails_the_load_closed() {
    // (a) An injected file read failure: Unreadable, and a real load failure.
    let file_io = fixture();
    file_io.fail(LIB, "injected read failure");
    assert!(
        matches!(
            file_io
                .read_dir(Path::new(LIB), DEFAULT_DIR_ENTRY_LIMIT)
                .err(),
            Some(InputError::Unreadable { .. })
        ),
        "an injected failure outranks the file-is-absent classification"
    );
    let io_view: &dyn LoaderIo = file_io.as_ref();
    assert!(
        matches!(
            SeamView::new(io_view).answer_dir(Path::new(LIB)),
            DirAnswer::Unavailable(_)
        ),
        "so the ladder must not read the absence as knowledge"
    );
    let mut host = host_with(&file_io);
    host.preload_project();
    assert!(!host.project_inputs_complete(), "the load fails closed");
    assert!(host.input_completeness().failures >= 1);
    let index = host.workspace_index();
    assert!(!index.coverage().complete);
    assert!(
        index.coverage().skipped.is_empty(),
        "the failed file was never published, so it is absent from the table \
         rather than a `Skipped` entry"
    );
    assert_eq!(index.status_of(Path::new(LIB)), PathStatus::Unknown);

    // (b) An injected listing failure for a directory: Unavailable, failure.
    let dir_io = fixture();
    dir_io.fail(ETS, "injected listing failure");
    let io_view: &dyn LoaderIo = dir_io.as_ref();
    assert!(matches!(
        SeamView::new(io_view).answer_dir(Path::new(ETS)),
        DirAnswer::Unavailable(_)
    ));
    let mut host = host_with(&dir_io);
    let load = host.preload_project();
    assert_eq!(load.report.failures.len(), 1, "{:?}", load.report.failures);
    assert_eq!(load.report.failures[0].0, PathBuf::from(ETS));
    assert_eq!(
        host.input_completeness().targets,
        0,
        "nothing could be enumerated, and that is not a complete empty project"
    );
    assert!(!host.project_inputs_complete());

    // (c) A directory budget of zero: the walk stops, and that is `truncated`,
    // never a silently empty project.
    let budget_io = fixture();
    let mut host = host_with(&budget_io).with_load_budget(LoadBudget {
        max_files: 1024,
        max_dirs: 0,
        max_rounds: 4,
        ..LoadBudget::default()
    });
    let load = host.preload_project();
    assert!(load.report.truncated, "{load:?}");
    assert!(host.input_completeness().truncated);
    assert!(!host.project_inputs_complete());
    assert!(
        host.workspace_index().coverage().skipped.is_empty(),
        "a truncated walk has no table files to skip"
    );
}

/// After a clean preload, a source file created on disk with **no observation**
/// is invisible to the table. The ledger is empty, `complete` is `true`, and the
/// new file's import has no reverse entry — the index is authoritative over the
/// *table*, and the table is not the project. A consumer must fail closed on the
/// verdict; only a watcher/invalidation entry point can move it.
#[test]
fn an_unobserved_disk_file_leaves_the_ledger_empty_and_the_verdict_true() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let before = host.workspace_index();
    assert!(before.coverage().complete);

    io.add_file(FRESH, FRESH_TEXT);
    let after = host.workspace_index();

    assert!(
        Arc::ptr_eq(&before, &after),
        "no observation moved the revision, so the index is not rebuilt"
    );
    assert!(after.coverage().skipped.is_empty(), "nothing was skipped");
    assert!(
        after.coverage().complete,
        "and the verdict is still `true` although fresh.ets was never indexed"
    );
    assert_eq!(after.status_of(Path::new(FRESH)), PathStatus::Unknown);
    assert_eq!(
        after.importers_of(Path::new(LIB)),
        paths(&[MAIN, SECOND]),
        "fresh.ets is an importer nobody can see yet"
    );
    assert!(
        host.project_inputs_complete(),
        "the snapshot's own claim is the one that has the hole"
    );
}

// ------------------------------------------- open/closed and determinism

/// The same content produces the same index entries whether the file is open
/// or came from the preload, and a *newer* open text wins over the published
/// input.
#[test]
fn open_and_closed_texts_produce_identical_entries_and_the_newer_open_text_wins() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let closed = host.workspace_index();
    let closed_render = render(&closed);

    open(&mut host, MAIN, 2, MAIN_TEXT);
    let opened = host.workspace_index();
    assert_eq!(
        opened.imports_of(Path::new(MAIN)),
        closed.imports_of(Path::new(MAIN)),
        "open and closed entries are identical, ranges included"
    );
    assert_eq!(render(&opened), closed_render, "down to the full render");
    assert_eq!(opened.coverage(), closed.coverage());
    assert_eq!(opened.stats(), closed.stats());

    // The open document's newer text is what the index reads.
    let newer = "import { helper } from './lib';\nexport const total = helper;\n";
    open(&mut host, MAIN, 3, newer);
    let edited = host.workspace_index();
    assert_eq!(
        edited.imports_of(Path::new(MAIN)).len(),
        1,
        "only the import the newer text spells"
    );
    assert_eq!(edited.importers_of(Path::new(UTIL)), Vec::<PathBuf>::new());
    assert_eq!(edited.importers_of(Path::new(DEF)), Vec::<PathBuf>::new());
    assert_eq!(edited.importers_of(Path::new(LIB)), paths(&[MAIN, SECOND]));
}

/// A re-read that fails for one target is an observation even though it
/// publishes nothing: the failed file keeps its last published text, so the
/// transaction is empty, while `failures` moves `input_completeness` to
/// incomplete. The claim is snapshot-visible state, so the host invariant "two
/// snapshots sharing one revision do not disagree" makes that a revision move —
/// without it a memoized index keeps answering `coverage.complete == true` for
/// a host that has just failed closed.
#[test]
fn a_failed_re_read_moves_the_claim_and_the_revision_so_no_stale_verdict_is_served() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let before_revision = host.revision();
    let before = host.workspace_index();
    assert!(before.coverage().complete);
    let before_snapshot = host.snapshot();

    io.fail(LIB, "transient read failure");
    let load = host.preload_project();
    assert_eq!(
        load.report.failures.len(),
        1,
        "the re-read failed: {load:?}"
    );
    assert!(
        !host.project_inputs_complete(),
        "the host's own claim moved to incomplete"
    );

    // (b) The claim moved, so the revision cannot stand still: a snapshot that
    // saw the old claim and one that sees the new claim never share a revision.
    assert_ne!(
        host.revision(),
        before_revision,
        "a moved completeness claim is a revision move"
    );
    let after_snapshot = host.snapshot();
    assert_ne!(after_snapshot.revision, before_snapshot.revision);
    assert!(
        before_snapshot.project_inputs_complete(),
        "the older snapshot keeps the claim it captured"
    );
    assert!(!after_snapshot.project_inputs_complete());
    // ... and the same-revision direction holds directly: two snapshots that
    // share a revision agree about the claim.
    let same_revision = host.snapshot();
    assert_eq!(same_revision.revision, after_snapshot.revision);
    assert_eq!(
        same_revision.input_completeness(),
        after_snapshot.input_completeness()
    );

    // (a) The memoized index is rebuilt, so the stale `complete` is gone.
    let after = host.workspace_index();
    assert!(!Arc::ptr_eq(&before, &after), "a new claim is a new index");
    assert!(
        !after.coverage().complete,
        "the cached index must not keep answering `complete` for a snapshot that is not"
    );
    assert_eq!(
        after.coverage().input_completeness,
        host.input_completeness()
    );
    assert!(!after.coverage().input_completeness.is_complete());
    // The *answers* do not move: the store kept the unreadable file's last
    // published text, so only the verdict fails closed.
    assert_eq!(after.files(), before.files());
    assert_eq!(render(&after), render(&before));

    // The claim can move back: a later successful load is a revision move too.
    let incomplete_revision = host.revision();
    io.add_file(LIB, LIB_TEXT);
    let recovered = host.preload_project();
    assert!(recovered.report.failures.is_empty(), "{recovered:?}");
    assert!(host.project_inputs_complete(), "the claim is restored");
    assert_ne!(
        host.revision(),
        incomplete_revision,
        "the move back is a revision move as well"
    );
    let recovered_index = host.workspace_index();
    assert!(recovered_index.coverage().complete);
    assert_eq!(render(&recovered_index), render(&before));
}

/// A transaction that changes nothing moves no revision and rebuilds nothing;
/// a transaction that changes something rebuilds once. The cache key really is
/// the host revision.
#[test]
fn an_empty_transaction_moves_nothing_and_a_real_one_rebuilds_once() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let first = host.workspace_index();
    let revision = host.revision();

    let delta = host.apply(InputTransaction::new());
    assert!(delta.is_empty());
    assert_eq!(
        host.revision(),
        revision,
        "an empty transaction moves nothing"
    );
    assert!(Arc::ptr_eq(&first, &host.workspace_index()));
    assert_eq!(host.workspace_index_builds(), 1);

    let mut transaction = InputTransaction::new();
    transaction.set_file(DATA, Arc::from(DATA_TEXT), None, None);
    let delta = host.apply(transaction);
    assert!(!delta.is_empty());
    assert_eq!(host.revision(), revision + 1);
    let after = host.workspace_index();
    assert_eq!(host.workspace_index_builds(), 2);
    assert!(!Arc::ptr_eq(&first, &after));
    assert_eq!(after.stats().skipped, 1);
    assert!(!after.coverage().complete);
}

/// A source-root config move changes every file's parse configuration while
/// moving **no** input revision; it must still move the host revision, so the
/// index is rebuilt rather than answering under the old config.
#[test]
fn a_source_root_config_move_rebuilds_the_index() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let first = host.workspace_index();
    let snapshot = host.snapshot();
    let root = snapshot
        .source_root_for_path(Path::new(MAIN))
        .expect("the fixture's source root");
    let input_revision = snapshot.input_revision(Path::new(MAIN));
    let revision = host.revision();

    host.set_source_root_config(
        root,
        SourceRootConfig {
            default_language_mode: LanguageMode::ArkTs,
            api_level: Some(12),
            syntax_features: SyntaxFeatureSet::NONE,
        },
    );
    assert_eq!(
        host.revision(),
        revision + 1,
        "the config move is a revision"
    );
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.input_revision(Path::new(MAIN)),
        input_revision,
        "while no input revision moved"
    );
    let after = host.workspace_index();
    assert_eq!(host.workspace_index_builds(), 2);
    assert!(!Arc::ptr_eq(&first, &after));
    assert_eq!(render(&after), render(&first), "and the edges do not move");
}

/// The watcher path records a rediscovered project's completeness claim through
/// the same load-recording step as a preload. A manifest event that leaves the
/// source-root plan alone publishes nothing at all; when the plan
/// does move and one target's re-read fails, the published inputs stay the ones
/// the store holds while the completeness claim moves, and that claim move must
/// move the revision. Without that, a watched-file change would still reach a
/// stale fail-open verdict.
#[test]
fn a_watcher_rediscovery_that_moves_the_claim_moves_the_revision() {
    let temp = tempfile::tempdir().expect("tempdir");
    let root = temp.path().to_path_buf();
    let ets = root.join("entry/src/main/ets");
    std::fs::create_dir_all(&ets).expect("source root");
    std::fs::write(
        root.join("build-profile.json5"),
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n",
    )
    .expect("build profile");
    std::fs::write(
        root.join("entry/src/main/module.json5"),
        "{\n  \"name\": \"entry\",\n  \"type\": \"entry\"\n}\n",
    )
    .expect("module manifest");
    let manifest = root.join("entry/oh-package.json5");
    let manifest_text = "{ \"name\": \"entry\", \"version\": \"1.0.0\" }\n";
    std::fs::write(&manifest, manifest_text).expect("oh-package");

    let source = ets.join("main.ets");
    let lib = ets.join("lib.ets");
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(
        &source,
        "import { helper } from './lib';\nexport const main = helper;\n",
    )
    .add_file(&lib, "export const helper = 1;\n")
    .add_file(&manifest, manifest_text);

    let project = Arc::new(ProjectModel::discover_with_error(&root).expect("discover"));
    let mut host = AnalysisHost::with_loader_io(project, Arc::new(SdkModel::empty()), io.clone());
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty() && !load.report.truncated,
        "{load:?}"
    );
    assert!(host.project_inputs_complete());
    assert_eq!(load.targets.len(), 2, "{:?}", load.targets);

    // Publish the manifest (declared ArkTS, so it is indexable rather than a
    // skip) so the event's own re-read of it is byte-identical.
    assert!(host.declare_language(&manifest, Some(LanguageKind::ArkTs)));
    let mut transaction = InputTransaction::new();
    transaction.set_file(
        &manifest,
        Arc::from(manifest_text),
        None,
        Some(LanguageKind::ArkTs),
    );
    host.apply(transaction);
    let index = host.workspace_index();
    assert!(index.coverage().complete, "{:?}", index.coverage());
    let before_the_event = host.revision();

    // The preload already published the manifest **and its parent listing**: the
    // workspace-package probe that follows the walk reads `entry/` to look for a
    // module-root entry. So this event's re-read is byte-identical
    // and its rediscovery publishes nothing new — it is not an observation at
    // all. The *same* event a second time is the isolation control for the
    // failure below.
    let first =
        host.apply_watched_changes(&[WatchedChange::new(&manifest, WatchedChangeKind::Changed)]);
    assert!(first.manifest, "{first:?}");
    assert!(first.manifest_error.is_none(), "{first:?}");
    assert!(first.load.failures.is_empty(), "{first:?}");
    assert!(host.project_inputs_complete());
    assert_eq!(
        host.revision(),
        before_the_event,
        "the preload's workspace-package probe already published the manifest's \
         parent listing, so the event is not an observation"
    );
    let settled = host.revision();
    let quiet =
        host.apply_watched_changes(&[WatchedChange::new(&manifest, WatchedChangeKind::Changed)]);
    assert!(quiet.manifest, "{quiet:?}");
    assert_eq!(
        host.revision(),
        settled,
        "the same manifest event twice is one observation"
    );
    assert!(host.input_completeness().is_complete());
    let index = host.workspace_index();
    assert!(index.coverage().complete, "{:?}", index.coverage());
    assert!(Arc::ptr_eq(&index, &host.workspace_index()));

    // One target's re-read fails during a rediscovery that **does** re-enumerate
    // (the plan gains a second module, so its target set moved —:
    // a manifest change that leaves the source roots where they are does not
    // re-read a single file). The batch publishes nothing for the existing
    // targets — the enumeration, the listings and the manifest are unchanged,
    // and the failed file keeps its published text — so the claim is a move
    // no path names, and it must move the revision too.
    let manifest_revision = host.snapshot().input_revision(&manifest);
    let source_revision = host.snapshot().input_revision(&source);
    let feature_ets = root.join("feature/src/main/ets");
    std::fs::create_dir_all(&feature_ets).expect("feature source root");
    io.add_dir(&feature_ets);
    std::fs::write(
        root.join("build-profile.json5"),
        "{\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] },\n    { \"name\": \"feature\", \"srcPath\": \"./feature\", \"targets\": [{ \"name\": \"default\" }] }\n  ]\n}\n",
    )
    .expect("build profile");
    io.fail(&source, "transient read failure");
    let report =
        host.apply_watched_changes(&[WatchedChange::new(&manifest, WatchedChangeKind::Changed)]);
    assert!(report.manifest, "{report:?}");
    assert_eq!(report.load.failures.len(), 1, "{report:?}");
    assert_eq!(host.input_completeness().failures, 1);
    assert!(
        !host.project_inputs_complete(),
        "the rediscovery failed closed"
    );
    assert_eq!(
        host.snapshot().input_revision(&manifest),
        manifest_revision,
        "nothing was published for the manifest"
    );
    assert_eq!(
        host.snapshot().input_revision(&source),
        source_revision,
        "and the failed target kept its last published input"
    );
    assert!(
        host.revision() > settled,
        "the watcher path's plan/claim move is a revision move too"
    );
    let after = host.workspace_index();
    assert!(!Arc::ptr_eq(&index, &after), "so the index is rebuilt");
    assert!(
        !after.coverage().complete,
        "and the verdict follows the claim"
    );
    assert_eq!(
        after.files(),
        index.files(),
        "while the published answers stay the ones the store holds"
    );
}

/// A **claim-only** load moves the revision exactly once: a same-project
/// re-observation whose only move is the completeness claim (one target's
/// re-read failed, nothing was published) is one snapshot-visible change, not a
/// "the revision moved at least" bound.
#[test]
fn a_claim_only_load_moves_the_revision_exactly_once() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let settled = host.revision();
    io.fail(MAIN, "transient read failure");
    let load = host.preload_project();
    assert_eq!(load.report.failures.len(), 1, "{load:?}");
    assert!(!host.project_inputs_complete());
    assert_eq!(
        host.revision(),
        settled + 1,
        "the claim move is the only revision move of a load that published nothing"
    );
}

/// No spurious revision moves: an observation that changes nothing a snapshot
/// can see — an identical re-enumeration, an empty watcher batch, and a watcher
/// event that re-reads byte-identical content — must leave the revision, the
/// claim and the memoized index exactly where they were.
#[test]
fn observations_that_change_nothing_move_no_revision() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let index = host.workspace_index();
    let revision = host.revision();
    let claim = host.input_completeness();

    // (a) An identical re-enumeration: every read repeats, nothing is new.
    let again = host.preload_project();
    assert!(again.report.failures.is_empty() && !again.report.truncated);
    assert_eq!(
        host.revision(),
        revision,
        "an identical re-enumeration is not a revision"
    );
    assert_eq!(host.input_completeness(), claim, "and not a claim move");
    assert!(Arc::ptr_eq(&index, &host.workspace_index()));
    assert_eq!(host.workspace_index_builds(), 1);

    // (b) An empty watcher batch: explicitly not an observation at all.
    let report = host.apply_watched_changes(&[]);
    assert_eq!(report.events, 0);
    assert_eq!(report.revision, revision);
    assert_eq!(host.revision(), revision);
    assert_eq!(host.input_completeness(), claim);
    assert!(Arc::ptr_eq(&index, &host.workspace_index()));

    // (c) A watched-file event whose re-read returns identical content.
    let report =
        host.apply_watched_changes(&[WatchedChange::new(MAIN, WatchedChangeKind::Changed)]);
    assert_eq!(report.events, 1);
    assert_eq!(report.revision, revision, "{report:?}");
    assert_eq!(host.revision(), revision, "the file did not change");
    assert_eq!(host.input_completeness(), claim);
    assert!(Arc::ptr_eq(&index, &host.workspace_index()));
    assert_eq!(host.workspace_index_builds(), 1);
}

/// A genuinely moved target **set** and a genuinely moved completeness claim
/// each move the revision exactly once — and when both move in one observation
/// they share the single move the publication step already made, because one
/// observation is at most one revision move for the claim.
#[test]
fn a_moved_target_set_and_a_moved_claim_move_the_revision_exactly_once() {
    // (a) A new source file on disk: the publication moves the revision and the
    // claim's counts move with it; the claim adds no second move.
    let io = fixture();
    let mut host = preloaded_host(&io);
    let revision = host.revision();
    io.add_file(FRESH, FRESH_TEXT);
    let load = host.preload_project();
    assert_eq!(load.targets.len(), ALL_FILES.len() + 1);
    assert!(load.report.failures.is_empty());
    assert_eq!(
        host.revision(),
        revision + 1,
        "the target set moved, the claim rode it: one move, not two"
    );
    let index = host.workspace_index();
    assert!(index.files().contains(&PathBuf::from(FRESH)));
    assert!(
        index.coverage().complete,
        "a bigger complete table is complete"
    );

    // (b) A failed re-read *and* a new target in the same observation: `apply`
    // moves the revision for the new file, `failures` moves the claim, and the
    // claim does not add a second move on top.
    let io = fixture();
    let mut host = preloaded_host(&io);
    let revision = host.revision();
    io.add_file(FRESH, FRESH_TEXT);
    io.fail(LIB, "transient read failure");
    let load = host.preload_project();
    assert_eq!(load.report.failures.len(), 1, "{load:?}");
    assert!(!host.project_inputs_complete());
    assert_eq!(
        host.revision(),
        revision + 1,
        "one observation, one move, however many host facts it moved"
    );
    assert_eq!(host.input_completeness().failures, 1);
    assert_eq!(host.input_completeness().targets, ALL_FILES.len() + 1);
    assert!(
        !host.workspace_index().coverage().complete,
        "the new target does not launder the failure"
    );
}

/// The invariant the revision move rests on, asserted directly on a constructed
/// sequence: **two snapshots sharing one revision never disagree about
/// `input_completeness()`**. The sequence drives a host through every
/// observation shape that can move the claim, and also asserts the *number* of
/// steps that legitimately move the revision, so a claim that silently stopped
/// moving would fail here rather than pass vacuously.
#[test]
fn two_snapshots_at_one_revision_never_disagree_about_the_claim() {
    let io = fixture();
    let mut host = host_with(&io);
    let mut state = claim_stamp(&host);
    let mut moved = 0usize;
    let mut still = 0usize;
    macro_rules! observe {
        ($what:expr) => {{
            let next = claim_stamp(&host);
            if next.0 == state.0 {
                assert_eq!(
                    next.1, state.1,
                    "{}: two snapshots at revision {} disagree about input_completeness",
                    $what, next.0
                );
                still += 1;
            } else {
                moved += 1;
            }
            state = next;
        }};
    }

    host.preload_project();
    observe!("the first preload");
    host.apply(InputTransaction::new());
    observe!("an empty transaction");
    host.apply_watched_changes(&[]);
    observe!("an empty watcher batch");
    host.apply_watched_changes(&[WatchedChange::new(MAIN, WatchedChangeKind::Changed)]);
    observe!("a watcher event on unchanged content");
    host.preload_project();
    observe!("an identical re-enumeration");
    io.add_file(FRESH, FRESH_TEXT);
    host.preload_project();
    observe!("a load that gains a target");
    io.fail(LIB, "transient read failure");
    host.preload_project();
    observe!("a load whose read failed");
    io.add_file(LIB, LIB_TEXT);
    host.preload_project();
    observe!("a load that recovers");
    host.declare_language(Path::new(SCRATCH), Some(LanguageKind::ArkTs));
    observe!("a language declaration");
    host.open(Document::from_path(
        uri(ORPHAN),
        Path::new(ORPHAN),
        1,
        ORPHAN_IMPORTING_TEXT,
    ));
    observe!("a document open");

    assert_eq!(
        (moved, still),
        (6, 4),
        "six observations moved the revision (preload, new target, failed read, \
         recovery, declaration, open) and four changed nothing"
    );
    assert_eq!(
        state,
        claim_stamp(&host),
        "the invariant tracker ends on the host's own pair"
    );
}

/// Identical output ordering across repeated builds, asserted by an exact
/// literal: a reordering (a `HashMap`, an unsorted reverse list) fails here.
#[test]
fn repeated_builds_render_byte_identically() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let first = host.workspace_index();
    let second = WorkspaceIndex::build(&host.snapshot());
    let third = WorkspaceIndex::build(&host.snapshot());

    assert_eq!(render(&first), render(&second));
    assert_eq!(render(&second), render(&third));
    assert_eq!(render(&first), EXPECTED_RENDER);
    assert_eq!(
        first.stats(),
        second.stats(),
        "the stats are deterministic too"
    );
}

/// The exact rendering of the fixture index. Written out rather than computed
/// so an ordering change is visible in the diff; `sub/deep.ets` sorts after
/// `second.ets` because `"s" < "u"` at the leaf name, and the importers of
/// `lib.ets` are `main` before `second`.
const EXPECTED_RENDER: &str = "\
file /wi/project/entry/src/main/ets/barrel.ets
file /wi/project/entry/src/main/ets/cycle_a.ets
  import ./cycle_b -> /wi/project/entry/src/main/ets/cycle_b.ets as b (b)
  importers /wi/project/entry/src/main/ets/cycle_b.ets
file /wi/project/entry/src/main/ets/cycle_b.ets
  import ./cycle_a -> /wi/project/entry/src/main/ets/cycle_a.ets as a (a)
  importers /wi/project/entry/src/main/ets/cycle_a.ets
file /wi/project/entry/src/main/ets/def.ets
  importers /wi/project/entry/src/main/ets/main.ets
file /wi/project/entry/src/main/ets/lib.ets
  importers /wi/project/entry/src/main/ets/main.ets, /wi/project/entry/src/main/ets/second.ets
file /wi/project/entry/src/main/ets/main.ets
  import ./lib -> /wi/project/entry/src/main/ets/lib.ets as helper (helper)
  import ./lib -> /wi/project/entry/src/main/ets/lib.ets as Boxed (Box)
  import ./util -> /wi/project/entry/src/main/ets/util.ets as util (<module>)
  import ./def -> /wi/project/entry/src/main/ets/def.ets as thing (default)
  import ./sub/deep -> /wi/project/entry/src/main/ets/sub/deep.ets as deep (deep)
file /wi/project/entry/src/main/ets/orphan.ets
file /wi/project/entry/src/main/ets/second.ets
  import ./lib -> /wi/project/entry/src/main/ets/lib.ets as helper (helper)
file /wi/project/entry/src/main/ets/sub/deep.ets
  importers /wi/project/entry/src/main/ets/main.ets
file /wi/project/entry/src/main/ets/util.ets
  importers /wi/project/entry/src/main/ets/main.ets
";

// ---------------------------------------------------------- host contract

/// (a) N repeated lookups on one revision build exactly once, serve the same
/// index value, and read nothing; (b) an unrelated edit builds exactly one new
/// index — never a stale answer; (c) `provider_reads()` stays zero.
#[test]
fn repeated_lookups_build_once_and_an_edit_rebuilds_once_without_stale_answers() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let reads = io.read_count();

    let first = host.workspace_index();
    assert_eq!(host.workspace_index_builds(), 1, "the first call builds");
    for _ in 0..5 {
        let again = host.workspace_index();
        assert!(
            Arc::ptr_eq(&first, &again),
            "a repeated lookup serves the same index value"
        );
    }
    assert_eq!(host.workspace_index_builds(), 1, "five lookups, one build");
    assert_eq!(io.read_count(), reads, "no-op lookups read nothing");

    // The observable revision contract, on the snapshot the index was built
    // from: a frozen snapshot answers with no provider read at all.
    let snapshot = host.snapshot();
    assert_eq!(snapshot.provider_reads(), 0);

    // (b) One edit to a file that is not the query target.
    assert_eq!(first.importers_of(Path::new(LIB)), paths(&[MAIN, SECOND]));
    open(&mut host, ORPHAN, 1, ORPHAN_IMPORTING_TEXT);
    let after = host.workspace_index();
    assert!(
        !Arc::ptr_eq(&first, &after),
        "a new revision builds a new index"
    );
    assert_eq!(host.workspace_index_builds(), 2, "exactly one rebuild");
    assert_eq!(
        after.importers_of(Path::new(LIB)),
        paths(&[MAIN, ORPHAN, SECOND]),
        "the new edge is visible: no stale answer"
    );
    assert_eq!(after.imports_of(Path::new(ORPHAN)).len(), 1);

    // Repeating the lookups after the edit does not build again.
    let again = host.workspace_index();
    assert!(Arc::ptr_eq(&after, &again));
    assert_eq!(host.workspace_index_builds(), 2);
    assert_eq!(
        after.importers_of(Path::new(LIB)),
        paths(&[MAIN, ORPHAN, SECOND])
    );
    assert_eq!(io.read_count(), reads, "the edit and rebuild read nothing");
}

/// A host that never **preloaded** resolves the open document's own imports
/// entirely from the open-document overlay and the published inputs, with
/// **zero** provider reads — and the verdict is not authoritative.
///
/// The host publishes only `main.ets`'s import closure (a [`load_reachable`],
/// which proves nothing about the whole project), so the index resolves
/// `main`'s edges from the overlay plus those published targets. The provider
/// log delta across the build is measured, so the zero is real evidence: the
/// closure load's own reads happen before the index and are visible in the log,
/// while the index build adds none. `seam_reads` is checked against that log
/// delta as the honesty check. Because the closure load claims no completeness,
/// `coverage().complete` is still false.
///
/// OLD PREMISE: this test published nothing at all and asserted the index made
/// real, counted provider reads (`seam_reads > 0`, `peak_modules == files + 4`)
/// because resolution loaded the un-published targets from disk. A query has no
/// provider seam now (`R1-NO-QUERY-IO`), an unpublished target is simply not an
/// edge target, and the reads a closure needs belong to the load.
///
/// [`load_reachable`]: AnalysisHost::load_reachable
#[test]
fn a_host_that_never_preloaded_resolves_the_open_document_with_no_provider_reads() {
    let io = fixture();
    let mut host = host_with(&io);
    open(&mut host, MAIN, 1, MAIN_TEXT);
    // A closure load (not a preload): it publishes `main`'s four import targets
    // but claims nothing about the rest of the project.
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(report.failures.is_empty(), "the closure load is clean");
    assert_eq!(
        host.snapshot().inputs().file_count(),
        4,
        "the closure publishes the four targets; the open document stays in the overlay"
    );
    assert!(
        io.read_count() > 0,
        "the closure load really read the provider"
    );
    let reads = io.read_count();
    let log = io.log().len();

    let index = host.workspace_index();
    assert_eq!(
        index.files(),
        paths(&[DEF, LIB, MAIN, DEEP, UTIL]),
        "the open document plus the four published closure targets"
    );
    assert_eq!(
        index.imports_of(Path::new(MAIN)),
        main_edges().as_slice(),
        "the resolution comes from the overlay and the published inputs"
    );
    println!(
        "never-preloaded seam_reads = {}, provider log delta = {}",
        index.stats().seam_reads,
        io.read_count() - reads
    );
    assert_eq!(
        index.stats().seam_reads,
        0,
        "a query over the frozen inputs has no provider seam"
    );
    assert_eq!(
        index.stats().seam_reads,
        io.read_count() - reads,
        "the reported count is the provider log's own — and it is zero"
    );
    assert_eq!(
        io.log().len() - log,
        index.stats().seam_reads,
        "and the log's own count is the same number"
    );
    // `peak_modules` counts the modules the build loaded: one per indexed table
    // file, since every edge target is itself a published table file.
    assert_eq!(index.stats().peak_modules, index.stats().files);
    assert!(
        !index.coverage().complete,
        "a closure load is not the project"
    );
    assert!(
        !index.coverage().input_completeness.is_complete(),
        "and the snapshot never claimed otherwise"
    );
    // The index is still internally honest: what it has, it answers.
    assert_eq!(index.importers_of(Path::new(LIB)), paths(&[MAIN]));

    // Repeated asks add no read either: the same revision serves the same index
    // value, and the provider log does not move.
    let again = host.workspace_index();
    assert!(Arc::ptr_eq(&index, &again), "one revision, one index value");
    assert_eq!(
        io.read_count(),
        reads,
        "a repeated ask reads nothing: the zero is not a cold-cache accident"
    );
}

// ------------------------------------------------------- ownership/cleanup

/// The index owns its data: a captured handle keeps answering after the host
/// moved to another revision, and a fresh call answers the new one. Nothing
/// borrows the snapshot, so nothing can be served from a dropped one.
#[test]
fn a_captured_index_keeps_answering_after_the_host_moves_on() {
    let io = fixture();
    let mut host = preloaded_host(&io);
    let captured = host.workspace_index();
    let captured_render = render(&captured);

    open(&mut host, ORPHAN, 1, ORPHAN_IMPORTING_TEXT);
    let fresh = host.workspace_index();

    assert_eq!(
        render(&captured),
        captured_render,
        "the captured index still answers its own revision"
    );
    assert_ne!(render(&captured), render(&fresh));
    assert_eq!(
        captured.importers_of(Path::new(LIB)),
        paths(&[MAIN, SECOND])
    );
    assert_eq!(
        fresh.importers_of(Path::new(LIB)),
        paths(&[MAIN, ORPHAN, SECOND])
    );
}

/// Building the index is a loading query, so it also warms the host's
/// cross-request parse cache. That warmth is a **side effect, never a
/// contract**: the index is a pure function of the frozen inputs (a host whose
/// parse cache is disabled builds the identical index), and the visible form
/// of the warmth is that a second build over the same snapshot re-parses
/// nothing — it is answered by the cache the first build filled.
#[test]
fn a_second_build_over_one_snapshot_re_parses_nothing_and_the_cache_is_not_a_contract() {
    let io = fixture();
    let host = preloaded_host(&io);
    let snapshot = host.snapshot();

    let first = WorkspaceIndex::build(&snapshot);
    let executions = snapshot.query_executions(QueryKind::Parse);
    let hits = snapshot.query_hits(QueryKind::Parse);
    assert_eq!(
        executions,
        ALL_FILES.len(),
        "the first build parses each table file exactly once"
    );
    assert_eq!(hits, 0, "and hits nothing: the cache was cold");
    assert_eq!(snapshot.provider_reads(), 0);
    let shell_hits = snapshot.query_counters().module_graph_cache_hits();

    let second = WorkspaceIndex::build(&snapshot);
    assert_eq!(render(&first), render(&second));
    assert_eq!(
        snapshot.query_executions(QueryKind::Parse),
        executions,
        "the second build re-parses nothing"
    );
    assert_eq!(
        snapshot.query_hits(QueryKind::Parse),
        hits,
        "a cross-request module shell hit bypasses Parse"
    );
    assert_eq!(
        snapshot.query_counters().module_graph_cache_hits() - shell_hits,
        ALL_FILES.len(),
        "the full-module cache the first build warmed answered it"
    );
    assert_eq!(snapshot.provider_reads(), 0, "and it read nothing either");

    // The same project with the parse cache disabled: identical answers, no
    // warmth. If an answer ever depended on the cache, this comparison fails.
    let cold_io = fixture();
    let mut cold_host = host_with(&cold_io).with_parse_cache_budget(0);
    let load = cold_host.preload_project();
    assert!(!load.report.truncated && load.report.failures.is_empty());
    let cold_snapshot = cold_host.snapshot();
    let cold_first = WorkspaceIndex::build(&cold_snapshot);
    let cold_executions = cold_snapshot.query_executions(QueryKind::Parse);
    assert_eq!(
        render(&cold_first),
        render(&first),
        "the index is a function of the inputs, not of cache warmth"
    );
    assert_eq!(
        cold_snapshot.query_executions(QueryKind::Parse),
        cold_executions,
        "the first cold-parse build still fills the independent module shell cache"
    );

    // Clearing the cache between queries changes nothing either.
    host.parse_cache().clear();
    assert_eq!(
        render(&WorkspaceIndex::build(&host.snapshot())),
        render(&first)
    );
}

/// Building the index is a loading query, so it warms the host's parse cache.
/// That must never move an *answer*: `references` and `hover` are compared on
/// two identical hosts, one that never built the index and one that built it
/// first, and on a third whose cache is cleared between the two.
#[test]
fn references_and_hover_answers_do_not_depend_on_whether_the_index_was_built() {
    let bare_io = fixture();
    let mut bare = preloaded_host(&bare_io);
    open(&mut bare, MAIN, 1, MAIN_TEXT);
    let bare_snapshot = bare.snapshot();
    let position = position_after(MAIN_TEXT, "export const total = ", 0);
    let bare_references = render_locations(&references(&bare_snapshot, &uri(MAIN), position, true));
    let bare_hover = hover(&bare_snapshot, &uri(MAIN), position);

    let indexed_io = fixture();
    let mut indexed = preloaded_host(&indexed_io);
    open(&mut indexed, MAIN, 1, MAIN_TEXT);
    let _ = indexed.workspace_index();
    let indexed_snapshot = indexed.snapshot();
    let indexed_references =
        render_locations(&references(&indexed_snapshot, &uri(MAIN), position, true));
    let indexed_hover = hover(&indexed_snapshot, &uri(MAIN), position);

    assert!(
        bare_references.len() >= 2,
        "the query resolves something: {bare_references:?}"
    );
    assert_eq!(
        indexed_references, bare_references,
        "the index build must not move a references answer"
    );
    assert_eq!(
        indexed_hover, bare_hover,
        "the index build must not move a hover answer"
    );

    // The warmth the build added is invisible to the answer when it is dropped
    // again before the same query.
    indexed.parse_cache().clear();
    let cleared_snapshot = indexed.snapshot();
    assert_eq!(
        render_locations(&references(&cleared_snapshot, &uri(MAIN), position, true)),
        bare_references,
        "a cleared cache answers the same references"
    );
    assert_eq!(hover(&cleared_snapshot, &uri(MAIN), position), bare_hover);
}

/// The index is a plain owned value, not a graph and not a borrow: it is
/// `Send + Sync + 'static`, so a feature can hold one beside a snapshot on any
/// thread and it keeps answering after the host that produced it is gone. A
/// change that made it retain the `ModuleGraph` or an interior-mutability cell
/// would stop compiling here.
#[test]
fn the_index_is_a_plain_send_sync_owned_value() {
    fn assert_send_sync<T: Send + Sync + 'static>() {}
    assert_send_sync::<WorkspaceIndex>();
    assert_send_sync::<ImportEdge>();

    let io = fixture();
    let (index, render_before) = {
        let mut host = preloaded_host(&io);
        let index = host.workspace_index();
        let render_before = render(&index);
        drop(host);
        (index, render_before)
    };
    assert_eq!(render(&index), render_before, "the index outlived its host");
    assert_eq!(index.importers_of(Path::new(LIB)), paths(&[MAIN, SECOND]));
}

/// The retained-bytes estimate is independent of source bodies: growing every
/// file's body (which grows the CSTs and ItemTrees the build produced) leaves
/// the index's own footprint unchanged. This is the observable form of "the
/// index retains no CSTs, ItemTrees or documents".
#[test]
fn the_retained_footprint_does_not_grow_with_source_bodies() {
    let small = fixture();
    let mut small_host = preloaded_host(&small);
    let small_index = small_host.workspace_index();

    let body = "// padding that grows the CST and the ItemTree of every file\n".repeat(64);
    let big = fixture();
    for path in [
        MAIN, SECOND, LIB, UTIL, DEF, DEEP, BARREL, CYCLE_A, CYCLE_B, ORPHAN,
    ] {
        let text = big
            .read_text(Path::new(path))
            .expect("the fixture file is registered");
        big.set_text(path, format!("{text}{body}"));
    }
    let mut big_host = preloaded_host(&big);
    let big_index = big_host.workspace_index();

    assert_eq!(
        big_index.stats().retained_bytes,
        small_index.stats().retained_bytes,
        "the same edges retain the same bytes, whatever the bodies weigh"
    );
    assert_eq!(big_index.stats().edges, small_index.stats().edges);
    assert_eq!(render(&big_index), render(&small_index));
    // Path spellings are longer on Windows; the fixed byte count is pinned on
    // Unix, while the body-independence assertion above is platform-neutral.
    #[cfg(unix)]
    assert_eq!(small_index.stats().retained_bytes, EXPECTED_RETAINED_BYTES);
    #[cfg(windows)]
    assert!(small_index.stats().retained_bytes > 0);

    // One more edge (a new importer in an open overlay) moves the number: it is
    // a function of the index's content, not a constant.
    let mut edited = preloaded_host(&fixture());
    open(&mut edited, ORPHAN, 1, ORPHAN_IMPORTING_TEXT);
    let edited_index = edited.workspace_index();
    assert_eq!(edited_index.stats().edges, small_index.stats().edges + 1);
    assert!(
        edited_index.stats().retained_bytes > small_index.stats().retained_bytes,
        "an added edge is retained bytes: {} vs {}",
        edited_index.stats().retained_bytes,
        small_index.stats().retained_bytes
    );
}

/// The fixture's retained footprint on a 64-bit target: paths, spellings and
/// spans only. An assertion rather than a budget — it exists so an accidental
/// retention (a cloned document, a kept ItemTree) shows up as a number that
/// moved.
#[cfg(unix)]
const EXPECTED_RETAINED_BYTES: usize = 4_122;
