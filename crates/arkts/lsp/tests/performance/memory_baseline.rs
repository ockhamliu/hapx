//! R2-MEMORY-BENCH baseline: the deterministic half of
//! `examples/replay_bench.rs`, pinned so it cannot drift silently.
//!
//! `docs/arkts-lsp.md` fixes the direction — *correct
//! input dependencies → measurable query invalidation → bounded cache →
//! mmap/persistent index* — and this baseline pins the automated invalidation
//! matrix with an explainable recomputation set, and nothing else:
//!
//! * the synthetic corpus is the pinned project (size, damage kinds, bytes on
//!   disk, the files the edit phases target);
//! * a project preload publishes every enumerated target, performs real
//!   provider reads while doing it, and the diagnostics entry then answers
//!   **every** published `FileId` with **zero** provider reads;
//! * the diagnostic count and the `(file, code)` projection of each
//!   [`CheckProfile`] are stable across repeated runs and repeated snapshots;
//! * a single-character edit and a body-only edit in an open document move
//!   exactly one `file_revision` and **no** `input_revision`;
//! * a `build-profile.json5` edit and a `module.json5` edit move **no** input
//!   or file revision while moving exactly the expected `ParseConfig` set —
//!   which is why a query cache cannot key on input revisions alone.
//!
//! # This is not a performance promise
//!
//! The corpus is **synthetic** and this baseline was taken on **one machine**
//! (macOS, aarch64, the developer's host). Nothing here asserts a wall time,
//! and nothing here may be read as one: `examples/replay_bench.rs` prints the
//! timings, and they are informational. What is pinned is the *shape* of the
//! database's answers and the *precise invalidation sets* a future
//! `R2-QUERY-CACHE` must reproduce. A pinned count that moves is a deliberate
//! diagnostic change to be reviewed and flipped, not a regression signal on
//! its own.
//!
//! The corpus definition is shared with the harness through
//! `arkts-lsp-test-support`, so there is no second copy of the
//! synthetic project to drift.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use arkts_lsp::analysis::check::{CheckProfile, diagnostics as check_diagnostics};
use arkts_lsp::analysis::diagnostics::Diagnostic;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::ProjectLoad;
use arkts_lsp::analysis::query::QueryKind;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};

use arkts_lsp_test_support::replay;
use arkts_lsp_test_support::replay::{
    BODY_ONLY_EDIT, Corpus, CorpusSpec, DEFAULT_MODULES, Damage, SINGLE_CHAR_EDIT, apply_lsp_edit,
    changed_file_revisions, changed_input_revisions, changed_parse_configs, diagnose_all,
    published_files, same_results, total_diagnostics,
};

// ------------------------------------------------------------------ the pins

/// Files [`CorpusSpec::DEFAULT`] generates: four modules of 64 `.ets` files.
const PINNED_FILES: usize = 256;
/// The inputs a preload of that corpus **gathers**: the [`PINNED_FILES`]
/// generated sources, plus every module's `oh-package.json5` and
/// `module.json5`, plus the project's one `build-profile.json5`. The manifests
/// are project input — an `oh-package.json5` names its module as a *package*,
/// which is what a sibling module's import specifier resolves through (issue
/// and the other two carry the **declared HSP dependency graph** the
/// resource visibility query resolves against — so the load reads and
/// publishes them alongside the sources it walks. Only the *gathered* count
/// moves: `load.targets` stays [`PINNED_FILES`], because the source-root plan
/// enumerates sources and the manifests are extra reads it did not plan.
/// The corpus also carries the project `hvigor/hvigor-config.json5`, which the
/// configuration-descriptor pass publishes as an input; the trailing `+ 2` is
/// the project package manifest plus that file.
const PINNED_GATHERED_INPUTS: usize = PINNED_FILES + 2 * DEFAULT_MODULES + 2;
/// The default corpus' damaged files: the last file of each of the four
/// modules, one per [`Damage`] kind.
const PINNED_DAMAGED: usize = 4;
/// Diagnostics over the whole corpus at [`CheckProfile::SyntaxOnly`]: the
/// unterminated string (1002) and the unclosed body (1005).
const PINNED_SYNTAX: usize = 2;
/// At [`CheckProfile::Semantic`]: the two lexical/syntax ones plus the type
/// mismatch (2322) and the unresolved import (4002).
const PINNED_SEMANTIC: usize = 4;
/// At [`CheckProfile::Full`]. Full adds the unused-local warning for the
/// deliberately mistyped module binding; the ArkUI stage stays quiet.
const PINNED_FULL: usize = 5;
/// `(project-relative path, code)` of every [`CheckProfile::Full`] diagnostic,
/// in the deterministic file order [`diagnose_all`] returns.
const PINNED_FULL_PROJECTION: [(&str, u32); 5] = [
    ("common/src/main/ets/unit_0_063.ets", 1002),
    ("feature1/src/main/ets/unit_1_063.ets", 1005),
    ("feature2/src/main/ets/unit_2_063.ets", 6133),
    ("feature2/src/main/ets/unit_2_063.ets", 2322),
    ("feature3/src/main/ets/unit_3_063.ets", 4002),
];

/// A generated project in its own temporary directory, with a preloaded host.
///
/// The tree is deleted with the fixture; nothing is read outside it.
struct Fixture {
    corpus: Corpus,
    root: PathBuf,
    host: AnalysisHost,
    /// The preload report the fixture's host produced; the database tests pin
    /// the enumeration and the provider reads it took.
    load: ProjectLoad,
    /// Dropped last: the host and the project model hold no file handles, so
    /// the tree can go when the test ends.
    _tempdir: tempfile::TempDir,
}

/// A fresh preloaded host over an existing project tree: a genuinely repeated
/// run, with none of the first host's state.
fn host_over(root: &Path) -> (AnalysisHost, ProjectLoad) {
    let project = Arc::new(ProjectModel::discover(root).expect("discover the project"));
    let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
    let load = host.preload_project();
    (host, load)
}

impl Fixture {
    fn new() -> Fixture {
        let corpus = Corpus::generate(CorpusSpec::DEFAULT);
        let tempdir = tempfile::TempDir::new().expect("create a temporary project directory");
        let root = tempdir.path().to_path_buf();
        corpus.write(&root).expect("write the synthetic project");
        let (host, load) = host_over(&root);
        Fixture {
            corpus,
            root,
            host,
            load,
            _tempdir: tempdir,
        }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }

    fn source_path(&self, module: usize, index: usize) -> PathBuf {
        self.corpus.source_path(&self.root, module, index)
    }

    /// Open one corpus file as an editor document and return its URI and id.
    fn open(&mut self, module: usize, index: usize) -> (String, arkts_lsp::base_db::FileId) {
        let path = self.source_path(module, index);
        let uri = path_to_uri(&path);
        let snapshot = self.host.snapshot();
        let file_id = snapshot
            .file_id_for_path(&path)
            .expect("the preload published the file");
        let text = snapshot
            .text(file_id)
            .expect("the published input has text");
        self.host
            .open_document(Document::from_path(uri.clone(), &path, 1, text.to_string()));
        (uri, file_id)
    }
}

/// Every diagnostic as `(project-relative path, code)`, in result order.
fn projection(root: &Path, results: &[(PathBuf, Vec<Diagnostic>)]) -> Vec<(String, u32)> {
    results
        .iter()
        .flat_map(|(path, found)| {
            let relative = path
                .strip_prefix(root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/");
            found
                .iter()
                .map(move |diagnostic| (relative.clone(), diagnostic.code.number()))
        })
        .collect()
}

/// Every generated `.ets` file, project-relative and sorted.
fn generated_paths(corpus: &Corpus) -> Vec<String> {
    let mut paths: Vec<String> = corpus
        .entries()
        .map(|(relative, _)| relative.to_string_lossy().replace('\\', "/"))
        .collect();
    paths.sort();
    paths
}

/// The generated files of one module, project-relative and sorted.
fn generated_paths_of_module(corpus: &Corpus, module: usize) -> Vec<String> {
    let mut paths: Vec<String> = generated_paths(corpus)
        .into_iter()
        .filter(|path| path.starts_with(&format!("{}/", replay::module_dir_name(module))))
        .collect();
    paths.sort();
    paths
}

// -------------------------------------------------------------- the corpus

#[test]
fn the_corpus_is_the_pinned_synthetic_project() {
    let fixture = Fixture::new();
    let spec = fixture.corpus.spec();
    assert!(spec.is_valid());
    assert_eq!(
        spec,
        CorpusSpec {
            modules: 4,
            files_per_module: 64,
            damaged: 4,
        }
    );
    let summary = fixture.corpus.summary();
    assert_eq!(summary.files, PINNED_FILES);
    assert_eq!(summary.damaged, PINNED_DAMAGED);
    assert!(summary.source_bytes > 0);

    // The four damage kinds are all present, one slot each.
    let mut kinds = Vec::new();
    for module in 0..spec.modules {
        for index in 0..spec.files_per_module {
            if let Some(damage) = spec.damage_at(module, index) {
                kinds.push((module, index, damage));
            }
        }
    }
    assert_eq!(
        kinds
            .iter()
            .map(|(_, _, damage)| *damage)
            .collect::<Vec<_>>(),
        vec![
            Damage::UnterminatedString,
            Damage::MissingBrace,
            Damage::TypeMismatch,
            Damage::MissingImport,
        ]
    );
    assert_eq!(
        kinds
            .iter()
            .map(|(module, index, _)| (*module, *index))
            .collect::<Vec<_>>(),
        vec![(0, 63), (1, 63), (2, 63), (3, 63)]
    );

    // What is on disk is what was generated, and nothing else is.
    for (relative, text) in fixture.corpus.entries() {
        let on_disk = std::fs::read_to_string(fixture.root.join(relative)).expect("written file");
        assert_eq!(
            on_disk,
            text,
            "{} was not written verbatim",
            relative.display()
        );
    }
    assert_eq!(generated_paths(&fixture.corpus).len(), PINNED_FILES);

    // The two edit phases target undamaged files whose anchors occur once.
    for (module, index) in [
        fixture.corpus.single_char_target(),
        fixture.corpus.body_only_target(),
    ] {
        assert!(!fixture.corpus.is_damaged(module, index));
        let text = fixture.corpus.text(module, index);
        assert!(SINGLE_CHAR_EDIT.byte_range(text).is_some());
        assert!(BODY_ONLY_EDIT.byte_range(text).is_some());
    }
}

// ------------------------------------------------------------- the database

#[test]
fn the_preload_publishes_the_whole_corpus_and_queries_are_io_free() {
    let fixture = Fixture::new();
    let load = &fixture.load;
    assert_eq!(
        load.targets.len(),
        PINNED_FILES,
        "the source-root plan enumerates every generated file",
    );
    assert_eq!(load.report.files, PINNED_GATHERED_INPUTS);
    assert!(
        load.report.provider_reads() > 0,
        "the preload itself must have read the disk, or 'zero reads' below is vacuous",
    );
    assert!(fixture.host.project_inputs_complete());

    // A fresh snapshot of a preloaded host: nothing has been read *by a query*
    // yet, and the first whole-project pass must keep it that way.
    let snapshot = fixture.snapshot();
    assert_eq!(published_files(&snapshot).len(), PINNED_GATHERED_INPUTS);
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "taking a snapshot is not an observation",
    );
    let first = diagnose_all(&snapshot, CheckProfile::Full);
    assert_eq!(total_diagnostics(&first), PINNED_FULL);
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a preloaded snapshot answers every published FileId from frozen inputs",
    );

    // A second pass on the same snapshot, then a pass on a brand-new snapshot
    // of the same host: identical answers, still zero reads.
    let repeated = diagnose_all(&snapshot, CheckProfile::Full);
    assert!(
        same_results(&first, &repeated),
        "repeating a query on one snapshot must repeat its answer",
    );
    assert_eq!(snapshot.provider_reads(), 0);

    let fresh = fixture.snapshot();
    let again = diagnose_all(&fresh, CheckProfile::Full);
    assert!(
        same_results(&first, &again),
        "a new snapshot of a preloaded host must answer the same request identically",
    );
    assert_eq!(
        fresh.provider_reads(),
        0,
        "the preload froze every input, so a new snapshot still reads nothing",
    );
}

#[test]
fn diagnostic_counts_per_profile_are_pinned_and_repeatable() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    let syntax = diagnose_all(&snapshot, CheckProfile::SyntaxOnly);
    let semantic = diagnose_all(&snapshot, CheckProfile::Semantic);
    let full = diagnose_all(&snapshot, CheckProfile::Full);

    assert_eq!(total_diagnostics(&syntax), PINNED_SYNTAX);
    assert_eq!(total_diagnostics(&semantic), PINNED_SEMANTIC);
    assert_eq!(total_diagnostics(&full), PINNED_FULL);
    assert!(
        projection(&fixture.root, &syntax).len() <= projection(&fixture.root, &semantic).len(),
        "the profiles are a prefix of the pipeline, so their results accumulate",
    );
    assert_eq!(
        projection(&fixture.root, &full),
        PINNED_FULL_PROJECTION
            .iter()
            .map(|(path, code)| ((*path).to_string(), *code))
            .collect::<Vec<_>>(),
    );
    // One entry per published file, so the per-module manifests are included
    // and contribute no diagnostic of their own (they are `.json5`
    // configuration, not ArkTS). The *diagnostic totals* below are unchanged.
    assert_eq!(syntax.len(), PINNED_GATHERED_INPUTS);
    assert_eq!(full.len(), PINNED_GATHERED_INPUTS);

    // A second host over the same tree — a genuinely repeated run, not a
    // repeated call — answers with the same counts and the same projection.
    let (second_host, second_load) = host_over(&fixture.root);
    assert_eq!(second_load.targets.len(), PINNED_FILES);
    let again = diagnose_all(&second_host.snapshot(), CheckProfile::Full);
    assert_eq!(total_diagnostics(&again), PINNED_FULL);
    assert_eq!(
        projection(&fixture.root, &again),
        projection(&fixture.root, &full)
    );
    assert!(second_host.revision() > 0);
}

// ----------------------------------------------------------- the edit phases

#[test]
fn a_single_character_edit_moves_only_the_open_document_revision() {
    let mut fixture = Fixture::new();
    let (module, index) = fixture.corpus.single_char_target();
    let path = fixture.source_path(module, index);
    let before = fixture.snapshot();
    let file_id = before.file_id_for_path(&path).expect("published");
    let text = before.text(file_id).expect("text");
    let expected = SINGLE_CHAR_EDIT.apply(&text).expect("unique anchor");

    let (uri, opened_id) = fixture.open(module, index);
    assert_eq!(opened_id, file_id);
    let opened = fixture.snapshot();
    let edited = apply_lsp_edit(&mut fixture.host, &uri, 2, &text, &SINGLE_CHAR_EDIT)
        .expect("an open document accepts the change");
    assert_eq!(
        edited.len(),
        1,
        "the single-character edit replaces exactly one byte",
    );
    let after = fixture.snapshot();
    assert_eq!(after.text(file_id).as_deref(), Some(expected.as_str()));

    // The overlay owns the edit: no *input* revision in the project moved.
    assert_eq!(
        changed_input_revisions(&before, &after),
        Vec::<PathBuf>::new()
    );
    // Exactly one file revision moved: the edited open document.
    let file_changes = changed_file_revisions(&opened, &after);
    assert_eq!(file_changes.len(), 1);
    assert_eq!(file_changes[0].0, file_id);
    assert_eq!(file_changes[0].1, path);

    // The edit stays valid ArkTS, and the whole-project pass still answers
    // from frozen inputs.
    assert_eq!(
        check_diagnostics(&after, file_id, CheckProfile::Full).len(),
        check_diagnostics(&opened, file_id, CheckProfile::Full).len(),
    );
    assert_eq!(
        total_diagnostics(&diagnose_all(&after, CheckProfile::Full)),
        PINNED_FULL
    );
    assert_eq!(after.provider_reads(), 0);
}

#[test]
fn a_body_only_edit_moves_only_the_open_document_revision() {
    let mut fixture = Fixture::new();
    let (module, index) = fixture.corpus.body_only_target();
    let path = fixture.source_path(module, index);
    let before = fixture.snapshot();
    let file_id = before.file_id_for_path(&path).expect("published");
    let text = before.text(file_id).expect("text");
    let expected = BODY_ONLY_EDIT.apply(&text).expect("unique anchor");
    assert_ne!(expected.as_str(), &*text);

    let (uri, _) = fixture.open(module, index);
    let opened = fixture.snapshot();
    let edited = apply_lsp_edit(&mut fixture.host, &uri, 2, &text, &BODY_ONLY_EDIT)
        .expect("an open document accepts the change");
    assert!(edited.end > edited.start);
    let after = fixture.snapshot();
    assert_eq!(after.text(file_id).as_deref(), Some(expected.as_str()));

    assert_eq!(
        changed_input_revisions(&before, &after),
        Vec::<PathBuf>::new()
    );
    let file_changes = changed_file_revisions(&opened, &after);
    assert_eq!(file_changes.len(), 1);
    assert_eq!(file_changes[0].0, file_id);
    assert_eq!(file_changes[0].1, path);

    // The body edit is diagnostic-neutral in today's pipeline: `return`
    // expressions are not type-checked yet, so the *only* observable movement
    // is the file revision above. Pinning the equality documents the coverage
    // gap instead of hiding it.
    // The body edit now carries a **body-local** report, which is exactly what
    // the harness's own `BODY_ONLY_EDIT` doc says it does (`return sum;`
    // becomes `return sum + 'x';`, so a `number` method returns a `string`).
    // It was invisible until, which made a class member body a
    // lowered body: before that the type stage never walked a `return` inside
    // a method, and this test pinned that coverage gap as diagnostic-neutral.
    let opened_diagnostics = check_diagnostics(&opened, file_id, CheckProfile::Full);
    let edited_diagnostics = check_diagnostics(&after, file_id, CheckProfile::Full);
    assert_eq!(
        opened_diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code.number())
            .collect::<Vec<_>>(),
        Vec::<u32>::new(),
        "the unedited target file is clean"
    );
    assert_eq!(
        edited_diagnostics
            .iter()
            .map(|diagnostic| diagnostic.code.number())
            .collect::<Vec<_>>(),
        vec![2322],
        "the return type of the edited method body is the only report"
    );
    assert_eq!(
        total_diagnostics(&diagnose_all(&after, CheckProfile::Full)),
        PINNED_FULL + 1,
        "one report more than the unedited corpus, and no other movement"
    );
    assert_eq!(after.provider_reads(), 0);
}

// ------------------------------------------------------- the manifest phases

#[test]
fn a_build_profile_edit_moves_every_parse_config_and_its_own_input_revision() {
    let mut fixture = Fixture::new();
    // One open document, so the reload's effect on an *open* file is covered
    // too: its parse config moves while its file revision does not.
    let (module, index) = fixture.corpus.single_char_target();
    fixture.open(module, index);

    let before = fixture.snapshot();
    let digest_before = before.project.config_digest.clone();
    let compile_before = before.project.sdk.compile.clone();
    let manifest = fixture.corpus.build_profile_path(&fixture.root);
    let text = std::fs::read_to_string(&manifest).expect("read the manifest");
    let edited = replay::build_profile_edit(&text);
    assert_ne!(edited, text);
    std::fs::write(&manifest, edited).expect("write the manifest");

    let project = Arc::new(ProjectModel::discover(&fixture.root).expect("rediscover"));
    assert_ne!(project.config_digest, digest_before);
    let load = fixture
        .host
        .reload_project(project, Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    assert_eq!(load.targets.len(), PINNED_FILES);
    assert!(
        load.report.provider_reads() > 0,
        "a reload re-reads the project through the provider",
    );
    assert!(fixture.host.project_inputs_complete());
    let after = fixture.snapshot();

    assert_ne!(after.project.config_digest, digest_before);
    assert_ne!(after.project.sdk.compile, compile_before);
    // No *source* content moved: every generated file's input revision is where
    // it was. The one input that did move is the manifest the edit rewrote —
    // it is a published input, so its new text is a new revision, which
    // is exactly the "the table mirrors what was observed" contract.
    let changed_inputs: Vec<String> = changed_input_revisions(&before, &after)
        .iter()
        .map(|path| {
            path.strip_prefix(&fixture.root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    assert_eq!(changed_inputs, vec!["build-profile.json5".to_string()]);
    // ...and neither did the open document's own revision, so a cache keyed
    // on revisions alone would still serve the pre-edit parse.
    assert_eq!(changed_file_revisions(&before, &after), Vec::new());
    // What moved is the parser input of every published source file.
    let mut changed: Vec<String> = changed_parse_configs(&before, &after)
        .into_iter()
        .map(|(_, path)| {
            path.strip_prefix(&fixture.root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    changed.sort();
    assert_eq!(changed, generated_paths(&fixture.corpus));

    // The pre-edit snapshot is untouched by the reload (immutable generations).
    assert_eq!(before.project.config_digest, digest_before);
    assert_eq!(before.project.sdk.compile, compile_before);
}

#[test]
fn a_module_manifest_edit_moves_only_that_modules_parse_configs() {
    let mut fixture = Fixture::new();
    let before = fixture.snapshot();
    let manifest = fixture.corpus.module_manifest_path(&fixture.root, 0);
    let text = std::fs::read_to_string(&manifest).expect("read the module manifest");
    let edited = replay::module_manifest_edit(&text);
    assert_ne!(edited, text);
    std::fs::write(&manifest, edited).expect("write the module manifest");

    let project = Arc::new(ProjectModel::discover(&fixture.root).expect("rediscover"));
    let load = fixture
        .host
        .reload_project(project, Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    assert_eq!(load.targets.len(), PINNED_FILES);
    let after = fixture.snapshot();

    // Only the manifest the edit rewrote moved as an input; every source file's
    // input revision is where it was ('s reason for publishing it).
    let changed_inputs: Vec<String> = changed_input_revisions(&before, &after)
        .iter()
        .map(|path| {
            path.strip_prefix(&fixture.root)
                .unwrap_or(path)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    assert_eq!(
        changed_inputs,
        vec!["common/src/main/module.json5".to_string()]
    );
    assert_eq!(changed_file_revisions(&before, &after), Vec::new());
    let mut changed: Vec<String> = changed_parse_configs(&before, &after)
        .into_iter()
        .map(|(_, path)| {
            path.strip_prefix(&fixture.root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect();
    changed.sort();
    assert_eq!(changed, generated_paths_of_module(&fixture.corpus, 0));

    // The config-only change is observable in the results: module 0's ArkTS
    // files lose the ArkTS syntax features, so its ArkUI structs stop parsing
    // as components. A cache keyed on input revisions would have missed this
    // entirely.
    let full = diagnose_all(&after, CheckProfile::Full);
    assert_ne!(
        total_diagnostics(&full),
        PINNED_FULL,
        "a parse-config-only manifest edit must be visible in diagnostics",
    );
    assert_eq!(after.provider_reads(), 0);
}

// ------------------------------------------- the model compatibility boundary

/// A watcher-driven reload that re-discovers the same project and SDK and
/// republishes the same inputs is a **no-op**: it must not move the revision,
/// stale an in-flight answer, rebuild the workspace index or rebuild the live
/// public-surface generation.
///
/// This is the fixed-workload measurement for that boundary. Every number below
/// is read from an existing counter (`QueryCounters`, `SemanticCacheStats`,
/// `SurfaceCounters`, `WorkspaceIndexStats`); this test adds no sampler. The
/// timings are **printed, never asserted** (the same rule as
/// `examples/replay_bench.rs`).
#[test]
fn an_unchanged_reload_reuses_every_cache_and_reports_its_work() {
    let mut fixture = Fixture::new();
    let (module, index) = fixture.corpus.body_only_target();
    let path = fixture.source_path(module, index);

    // Warm every derived stage this boundary can invalidate: one parse/body
    // map, the workspace index, and the live public-surface generation.
    let warm = fixture.snapshot();
    let file_id = warm.file_id_for_path(&path).expect("published");
    let parsed = warm.parse_id(file_id).expect("the target parses");
    let body = warm.body_map_of(&parsed);
    let _ = warm.import_catalog();
    let workspace = fixture.host.workspace_index();
    let workspace_bytes = workspace.stats().retained_bytes;
    let revision_before = fixture.host.revision();
    let workspace_builds_before = fixture.host.workspace_index_builds();
    let surface_before = warm.surface_counters();
    let semantic_before = warm.semantic_cache().stats();
    let executions_before: Vec<usize> = QueryKind::ALL
        .iter()
        .map(|kind| warm.query_executions(*kind))
        .collect();

    // The reload the watcher produces: re-discover, load, publish — the same
    // values, rebuilt from scratch.
    let project = Arc::new(ProjectModel::discover(&fixture.root).expect("rediscover"));
    let reload_started = Instant::now();
    let report = fixture
        .host
        .reload_project(project, Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    let reload_ms = reload_started.elapsed().as_secs_f64() * 1000.0;
    assert!(
        report.report.failures.is_empty(),
        "the unchanged corpus reloads: {:?}",
        report.report.failures
    );

    let after = fixture.snapshot();
    let index_started = Instant::now();
    let workspace_after = fixture.host.workspace_index();
    let index_ms = index_started.elapsed().as_secs_f64() * 1000.0;
    let parsed_after = after.parse_id(file_id).expect("the target still parses");
    let body_after = after.body_map_of(&parsed_after);
    let catalog_started = Instant::now();
    let _ = after.import_catalog();
    let catalog_ms = catalog_started.elapsed().as_secs_f64() * 1000.0;
    let surface_after = after.surface_counters();
    let semantic_after = after.semantic_cache().stats();
    let executions_after: Vec<usize> = QueryKind::ALL
        .iter()
        .map(|kind| after.query_executions(*kind))
        .collect();

    println!(
        "phase=unchanged_reload revision_before={revision_before} \
         revision_after={} revision_moved={} reload_ms={reload_ms:.3} \
         workspace_index_bytes={workspace_bytes} workspace_index_builds={} \
         workspace_index_reused={} workspace_index_ms={index_ms:.3} \
         body_map_reused={} body_builds_before={} body_builds_after={} \
         catalog_builds_before={} catalog_builds_after={} \
         module_assemblies_before={} module_assemblies_after={} \
         catalog_ms={catalog_ms:.3} semantic_resident_bytes={} \
         surface_resident_bytes_before={} surface_resident_bytes_after={} \
         surface_resident_modules_before={} surface_resident_modules_after={} \
         parse_executions_before={} parse_executions_after={}",
        fixture.host.revision(),
        fixture.host.revision() != revision_before,
        fixture.host.workspace_index_builds(),
        Arc::ptr_eq(&workspace, &workspace_after),
        Arc::ptr_eq(&body, &body_after),
        semantic_before.body_builds,
        semantic_after.body_builds,
        surface_before.catalog_builds,
        surface_after.catalog_builds,
        surface_before.module_surface_assemblies,
        surface_after.module_surface_assemblies,
        semantic_after.resident_bytes,
        surface_before.resident_bytes,
        surface_after.resident_bytes,
        surface_before.resident_modules,
        surface_after.resident_modules,
        executions_before[QueryKind::Parse.index()],
        executions_after[QueryKind::Parse.index()],
    );

    assert_eq!(
        fixture.host.revision(),
        revision_before,
        "an unchanged reload moves no revision"
    );
    assert_eq!(
        fixture.host.workspace_index_builds(),
        workspace_builds_before,
        "an unchanged reload rebuilds no workspace index"
    );
    assert!(
        Arc::ptr_eq(&workspace, &workspace_after),
        "the workspace index is the same allocation"
    );
    assert!(
        Arc::ptr_eq(&body, &body_after),
        "the body map is the same allocation"
    );
    assert_eq!(
        semantic_after.body_builds, semantic_before.body_builds,
        "no body map is rebuilt"
    );
    // Query counters are snapshot-relative: the warmed snapshot reports the
    // work that built it, and a snapshot taken after the reload starts at zero.
    // Zero executions therefore says the reload left every stage warm — asking
    // for the parse, body map and catalog below was a hit, not a rebuild.
    assert!(
        executions_after.iter().all(|&executions| executions == 0),
        "every stage is warm after the reload: {executions_before:?} built it, \
         {executions_after:?} ran after"
    );
    assert_eq!(
        surface_after.catalog_builds, surface_before.catalog_builds,
        "the live public surface is not rebuilt from source"
    );
    assert_eq!(
        surface_after.module_surface_assemblies, surface_before.module_surface_assemblies,
        "no module surface is assembled again"
    );
    assert_eq!(after.provider_reads(), 0, "the ask reads no provider");
}
