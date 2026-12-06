//! Import-catalog completeness over projects whose modules carry an
//! `oh-package.json5`.
//!
//! # The contract
//!
//! `ImportCatalog::build` walks every path the snapshot's table holds and
//! indexes the modules among them. A project manifest is published as an input
//! (the workspace-package ladder reads the module's name from it) but has no
//! source language, so it is **not a module candidate**: it must not be counted
//! as project surface, must not become [`CoverageGap::ModuleUnreadable`], and
//! must not make the catalog incomplete, while a real source module the graph
//! cannot load must still be reported.
//!
//! The success and boundary tests drive the production path end to end over a
//! hermetic temporary project materialized on disk and discovered by
//! `ProjectModel::discover`, so every module's `oh-package.json5` reaches the
//! input table exactly as it does in a real DevEco workspace. The failure test
//! injects the one shape that makes a published module candidate unreadable —
//! a published input the snapshot's identity map cannot answer — and asserts
//! the gap names the source file, never the manifest published beside it.
//!
//! Coverage:
//! * success — a two-module on-disk project with a manifest per module loads
//!   with a complete catalog and a complete auto-import answer;
//! * boundary — a manifest-only corpus indexes no module and adds no gap (the
//!   empty project is incomplete only for the pre-existing empty-target
//!   policy), and a mixed corpus indexes the sources and still ignores the
//!   manifests;
//! * failure — a source module candidate the graph cannot load is still a
//!   `ModuleUnreadable` gap;
//! * cleanup — the fixture's temporary project is reclaimed, and a repeated
//!   load answers identically.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::imports::CoverageGap;
use arkts_lsp::analysis::snapshot::{
    AnalysisSnapshot, InputCompleteness, InputObservation, LoadGeneration, SnapshotIdentity,
    SnapshotInputs,
};
use arkts_lsp::base_db::{InputTransaction, Inputs, Vfs};
use arkts_lsp::features::completion::completion_outcome;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::position_at;

// ------------------------------------------------------------------ fixture

/// The page an editor opens: an unbound name whose candidate must be offered,
/// and whose answer is only complete when the catalog is.
const PAGE_REL: &str = "entry/src/main/ets/pages/Index.ets";
const PAGE: &str = "const probe = TopNav;\n";
/// The sibling module's declaration the auto-import candidate comes from.
const DECLARATION_REL: &str = "common/src/main/ets/common/TopNavigationData.ets";
const DECLARATION: &str = "export class TopNavigationData {\n  value: number = 1;\n}\n";

/// A temporary DevEco-shaped project root: `build-profile.json5`, and per module
/// a `src/main/module.json5`, an `oh-package.json5` and its source root.
struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
}

impl Fixture {
    fn new() -> Fixture {
        let temp = tempfile::tempdir().expect("create a temporary project");
        let root = temp.path().join("workspace");
        std::fs::create_dir_all(&root).expect("create the project root");
        Fixture { _temp: temp, root }
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn write(&self, rel: &str, text: &str) -> &Fixture {
        let path = self.path(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create the file's parent");
        }
        std::fs::write(&path, text).expect("write the fixture file");
        self
    }

    /// Materialize one module of the project. `sources` are relative to the
    /// module's `src/main/ets` source root; an empty list leaves that root in
    /// place but empty, so the module has a manifest and no source module.
    fn module(&self, name: &str, package: &str, sources: &[(&str, &str)]) -> &Fixture {
        self.write(
            &format!("{name}/oh-package.json5"),
            &package_manifest(package),
        )
        .write(
            &format!("{name}/src/main/module.json5"),
            &module_manifest(name),
        );
        std::fs::create_dir_all(self.path(&format!("{name}/src/main/ets")))
            .expect("create the module's source root");
        for (rel, text) in sources {
            self.write(&format!("{name}/src/main/ets/{rel}"), text);
        }
        self
    }

    /// The production host over the materialized project: discovery reads the
    /// real `build-profile.json5`, and every load read goes to the real
    /// filesystem.
    fn host(&self) -> AnalysisHost {
        let project =
            Arc::new(ProjectModel::discover(&self.root).expect("the fixture project discovers"));
        AnalysisHost::new(project, Arc::new(SdkModel::empty()))
    }
}

/// The project's `build-profile.json5` naming `modules` in the given order.
fn build_profile(modules: &[&str]) -> String {
    let entries: Vec<String> = modules
        .iter()
        .map(|name| {
            format!(
                "    {{ \"name\": \"{name}\", \"srcPath\": \"./{name}\", \
                 \"targets\": [ {{ \"name\": \"default\" }} ] }}"
            )
        })
        .collect();
    format!("{{\n  \"modules\": [\n{}\n  ]\n}}\n", entries.join(",\n"))
}

fn module_manifest(name: &str) -> String {
    format!("{{\n  \"name\": \"{name}\",\n  \"type\": \"har\",\n  \"language\": \"ets\"\n}}\n")
}

fn package_manifest(package: &str) -> String {
    format!(
        "{{\n  \"name\": \"{package}\",\n  \"version\": \"1.0.0\",\n  \"main\": \"\",\n  \"dependencies\": {{}}\n}}\n"
    )
}

/// The two-manifest project the success test loads: `common` declares the name
/// an importer spells, `entry` holds the page.
fn two_module_project() -> Fixture {
    let fixture = Fixture::new();
    fixture
        .write("build-profile.json5", &build_profile(&["common", "entry"]))
        .module(
            "common",
            "@ohos/common",
            &[("common/TopNavigationData.ets", DECLARATION)],
        )
        .module("entry", "entry", &[("pages/Index.ets", PAGE)]);
    fixture
}

/// The offset just past the first `needle` occurrence: the caret an
/// auto-import answer is asked at.
fn after(source: &str, needle: &str) -> usize {
    let start = source.find(needle).expect("the source spells the needle");
    start + needle.len()
}

/// The labels of the completion items that carry an import edit.
fn import_labels(items: &[lsp_types::CompletionItem]) -> Vec<&str> {
    items
        .iter()
        .filter(|item| item.additional_text_edits.is_some())
        .map(|item| item.label.as_str())
        .collect()
}

/// Whether `gaps` names `suffix` as an unreadable module.
fn unreadable(gaps: &[CoverageGap], suffix: &str) -> bool {
    gaps.iter()
        .any(|gap| matches!(gap, CoverageGap::ModuleUnreadable(path) if path.ends_with(suffix)))
}

/// A project model with no modules: enough for a hand-built snapshot, which no
/// load produced.
fn bare_project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from("/p"),
        workspace_uri: path_to_uri(Path::new("/p")),
        modules: Vec::new(),
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "catalog-module-candidates".to_string(),
    })
}

// ------------------------------------------------------------------ success

/// **A manifest per module does not make a real project incomplete.** Every
/// module of the on-disk project publishes its `oh-package.json5` as an input;
/// none of them is a module, so the catalog stays complete and a normal
/// auto-import answer is the whole candidate list.
#[test]
fn manifests_are_published_inputs_but_never_unreadable_modules() {
    let fixture = two_module_project();
    let mut host = fixture.host();
    host.preload_project();
    let page = fixture.path(PAGE_REL);
    let page_uri = path_to_uri(&page);
    host.open(Document::from_path(page_uri.clone(), &page, 1, PAGE));
    let snapshot = host.snapshot();

    // The manifests really are in the table (that is what the fix must not
    // suppress) — the defect was how the catalog read them.
    let manifests: Vec<PathBuf> = snapshot
        .known_paths()
        .into_iter()
        .filter(|path| path.ends_with("oh-package.json5"))
        .collect();
    assert_eq!(
        manifests.len(),
        2,
        "each module's manifest is a published input: {manifests:?}"
    );

    let catalog = snapshot.import_catalog();
    let coverage = catalog.coverage();
    assert!(
        snapshot.project_inputs_complete(),
        "the preload enumerated the whole project: {:?}",
        snapshot.input_completeness()
    );
    assert!(
        !unreadable(&coverage.gaps, "oh-package.json5"),
        "a manifest is not an unreadable module: {:?}",
        coverage.gaps
    );
    assert_eq!(
        coverage.project_loaded, coverage.project_files,
        "the manifests are not project surface: {:?}",
        coverage
    );
    assert!(
        coverage.module_list_complete,
        "the module list is the whole one: {coverage:?}"
    );
    assert!(
        catalog.is_complete(),
        "nothing is open on a real project whose modules all carry manifests: {coverage:?}"
    );
    assert!(
        catalog
            .modules()
            .iter()
            .all(|module| !module.target.ends_with("oh-package.json5")),
        "no manifest is indexed as a module: {:?}",
        catalog.modules()
    );
    assert!(
        catalog
            .modules()
            .iter()
            .any(|module| module.target.ends_with(DECLARATION_REL)),
        "the sibling's source module is indexed: {:?}",
        catalog.modules()
    );

    // A normal completion answer inherits that verdict, and the candidate is
    // really offered: `complete` alone would also hold for an empty list.
    let outcome = completion_outcome(
        &snapshot,
        &page_uri,
        position_at(PAGE, after(PAGE, "TopNav")),
    );
    assert!(
        outcome.complete,
        "the answer is the whole candidate list: {:?}",
        coverage.gaps
    );
    assert_eq!(
        import_labels(&outcome.items),
        ["TopNavigationData"],
        "the sibling's exported class is offered with its import edit"
    );
}

// ----------------------------------------------------------------- boundary

/// **Only manifests, no source modules.** The manifest is not a module and not
/// a gap; the project is incomplete for the pre-existing reason an empty
/// project always is — its enumerated target set is empty — never because of
/// the manifest.
#[test]
fn a_manifest_only_project_indexes_no_module_and_adds_no_gap() {
    let fixture = Fixture::new();
    fixture
        .write("build-profile.json5", &build_profile(&["solo"]))
        .module("solo", "solo", &[]);
    let mut host = fixture.host();
    host.preload_project();
    let snapshot = host.snapshot();
    let catalog = snapshot.import_catalog();
    let coverage = catalog.coverage();

    assert!(
        catalog.modules().is_empty(),
        "a manifest is not a module: {:?}",
        catalog.modules()
    );
    assert_eq!(
        coverage.project_files, 0,
        "no source file is project surface: {coverage:?}"
    );
    assert_eq!(
        coverage.gaps,
        vec![CoverageGap::ProjectTableIncomplete],
        "the empty-target policy is the only gap; the manifest adds none: {coverage:?}"
    );
    assert!(
        !unreadable(&coverage.gaps, "oh-package.json5"),
        "the manifest is not an unreadable module: {:?}",
        coverage.gaps
    );
    assert!(!coverage.module_list_complete);
    assert!(!catalog.is_complete());
}

/// **A mixed corpus.** A manifest-only module beside a module with sources:
/// the source module is indexed, the manifests are neither modules nor gaps,
/// and the catalog is complete.
#[test]
fn a_mixed_corpus_indexes_the_sources_and_ignores_the_manifests() {
    let fixture = Fixture::new();
    fixture
        .write("build-profile.json5", &build_profile(&["entry", "solo"]))
        .module("entry", "entry", &[("pages/Index.ets", PAGE)])
        .module("solo", "solo", &[]);
    let mut host = fixture.host();
    host.preload_project();
    let snapshot = host.snapshot();
    let catalog = snapshot.import_catalog();

    assert_eq!(
        catalog.modules().len(),
        1,
        "exactly the source module is indexed: {:?}",
        catalog.modules()
    );
    assert!(
        catalog
            .modules()
            .iter()
            .any(|module| module.target.ends_with(PAGE_REL)),
        "the source module is indexed: {:?}",
        catalog.modules()
    );
    assert_eq!(
        catalog.coverage().gaps,
        Vec::new(),
        "neither manifest is a gap: {:?}",
        catalog.coverage()
    );
    assert!(catalog.is_complete());
}

// ------------------------------------------------------------------ failure

/// **A real source module the graph cannot load is still a gap.** The manifest
/// published beside it — equally unloadable, because it has no source language
/// — must not be the thing reported. The snapshot is built directly so the
/// module candidate's text is unreachable while the input table still holds it
/// and still claims the whole project (the shape a read-free published-inputs
/// view has); no load can produce a published input it then cannot answer,
/// because the loader never publishes a failed read.
#[test]
fn an_unloadable_source_module_is_still_a_gap() {
    const SOURCE: &str = "/p/entry/src/main/ets/page.ets";
    const MANIFEST: &str = "/p/entry/oh-package.json5";

    let mut inputs = Inputs::new();
    let mut transaction = InputTransaction::new();
    transaction.set_file(
        MANIFEST,
        Arc::from("{\n  \"name\": \"entry\"\n}\n"),
        None,
        None,
    );
    transaction.set_file(
        SOURCE,
        Arc::from("export const page = 1;\n"),
        None,
        Some(LanguageKind::ArkTs),
    );
    transaction.apply(&mut inputs);
    // The identity map answers for the manifest only: the source module is a
    // module candidate whose text the graph cannot reach, while the file table
    // itself claims to be the whole project.
    let mut vfs = Vfs::new();
    vfs.intern(path_to_uri(Path::new(MANIFEST)));
    let snapshot = AnalysisSnapshot::new(
        bare_project(),
        Arc::new(SdkModel::empty()),
        SnapshotInputs {
            inputs: Arc::new(inputs),
            vfs: Arc::new(vfs),
            ..SnapshotInputs::default()
        },
        SnapshotIdentity {
            revision: 0,
            session: 0,
        },
        InputObservation::new(
            InputCompleteness {
                targets: 2,
                loaded: 2,
                ..InputCompleteness::default()
            },
            LoadGeneration::Ready,
        ),
        HashMap::new(),
        HashMap::new(),
    );

    let catalog = snapshot.import_catalog();
    assert!(
        snapshot.project_inputs_complete(),
        "the table claims the whole project, so the only hole is the unreadable module"
    );
    assert_eq!(
        catalog.coverage().gaps,
        vec![CoverageGap::ModuleUnreadable(PathBuf::from(SOURCE))],
        "the gap names the source module, never the manifest: {:?}",
        catalog.coverage().gaps
    );
    assert!(
        !unreadable(&catalog.coverage().gaps, "oh-package.json5"),
        "the manifest published beside it is not reported"
    );
    assert!(
        !catalog.is_complete(),
        "an unreadable module keeps the catalog from claiming completeness"
    );
    assert!(
        !catalog.coverage().module_list_complete,
        "and the module list is short by that module: {:?}",
        catalog.coverage()
    );
    assert!(catalog.modules().is_empty());
}

// ------------------------------------------------------------------ cleanup

/// **A repeated load leaves no residue.** The fixture owns its temporary
/// project (dropping it reclaims the tree), and a second, independent load of
/// the same on-disk project answers exactly the same catalog.
#[test]
fn a_repeated_load_is_deterministic_and_the_temporary_project_is_reclaimed() {
    let fixture = Fixture::new();
    fixture
        .write("build-profile.json5", &build_profile(&["entry"]))
        .module("entry", "entry", &[("pages/Index.ets", PAGE)]);
    let root = fixture.root.clone();
    assert!(root.is_dir(), "the fixture materialized the project");

    let mut host = fixture.host();
    host.preload_project();
    let first = host.snapshot().import_catalog();
    let first_coverage = first.coverage().clone();
    let first_targets: Vec<PathBuf> = first
        .modules()
        .iter()
        .map(|module| module.target.clone())
        .collect();
    assert!(first.is_complete(), "{first_coverage:?}");
    drop(host);

    let mut host = fixture.host();
    host.preload_project();
    let second = host.snapshot().import_catalog();
    assert_eq!(
        second.coverage(),
        &first_coverage,
        "the second load of the untouched project answers identically"
    );
    assert_eq!(
        second
            .modules()
            .iter()
            .map(|module| module.target.clone())
            .collect::<Vec<_>>(),
        first_targets
    );
    drop(second);
    drop(host);

    drop(fixture);
    assert!(
        !root.exists(),
        "the fixture's temporary project is reclaimed with it"
    );
}
