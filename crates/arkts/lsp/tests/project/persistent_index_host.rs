//! Host lifecycle for the persistent public-surface index.
//!
//! The batches below are the slice's contract:
//!
//! * **success** — a published generation is a warm load on the next
//!   observation, answered without a build, and its shape is reported;
//! * **boundary** — observing the same snapshot twice is a no-op, and a changed
//!   generation is updated in place rather than rebuilt;
//! * **failure** — a missing store and a corrupt file are both refusals that
//!   trigger an exact rebuild, never a stale generation;
//! * **cleanup** — a rebuilt store replaces the corrupt directory rather than
//!   leaving it in place.
//!
//! Nothing here asserts wall time. The gates are the wrapper's own counters and
//! the live catalog's comparable rows.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::imports::catalog::CatalogModule;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::FsLoaderIo;
use arkts_lsp::index::identity::IndexIdentity;
use arkts_lsp::index::persistent::{IndexUnusable, SurfaceIndex};
use arkts_lsp::index::{IndexRefresh, PersistentIndex};
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp_test_support::replay::{Corpus, CorpusSpec};
use arkts_lsp_test_support::sdk_fixture::SdkFixture;

struct Fixture {
    root: PathBuf,
    _temp: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Fixture {
        let corpus = Corpus::generate(CorpusSpec {
            modules: 2,
            files_per_module: 3,
            damaged: 0,
        });
        let temp = tempfile::TempDir::new().expect("temporary project directory");
        let root = temp.path().to_path_buf();
        corpus.write(&root).expect("write the synthetic project");
        Fixture { root, _temp: temp }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        let project = Arc::new(ProjectModel::discover(&self.root).expect("discover the project"));
        let mut host = AnalysisHost::new(project, Arc::new(SdkModel::empty()));
        host.preload_project();
        host.snapshot()
    }
}

/// A compact comparable projection of a module list.
fn summary(modules: &[CatalogModule]) -> Vec<(String, usize, bool)> {
    modules
        .iter()
        .map(|module| {
            (
                module.target.display().to_string(),
                module.exports.len(),
                module.complete,
            )
        })
        .collect()
}

fn live_modules(snapshot: &AnalysisSnapshot) -> Vec<CatalogModule> {
    snapshot.import_catalog().modules().to_vec()
}

fn published(root: &Path, snapshot: &AnalysisSnapshot) -> SurfaceIndex {
    let index = SurfaceIndex::build(snapshot).index;
    index
        .publish(root)
        .expect("the fixture generation publishes");
    index
}

#[test]
fn a_published_generation_is_a_warm_load_and_reports_its_shape() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    let live = summary(&live_modules(&snapshot));
    let store = tempfile::TempDir::new().expect("temporary index store");
    let published = published(store.path(), &snapshot);
    let modules = published.module_count();

    let mut index = PersistentIndex::new(store.path().to_path_buf());
    assert_eq!(index.observe(&snapshot), IndexRefresh::Warm);
    let stats = index.stats();
    assert!(stats.available);
    assert_eq!(stats.warm_hits, 1);
    assert_eq!(stats.rebuilds, 0);
    assert_eq!(stats.unusable, 0);
    assert_eq!(stats.modules, modules);
    assert!(
        stats.mapped_bytes > 0,
        "a warm load is file-backed: {stats:?}"
    );
    assert!(stats.resident_bytes > 0, "the query index is resident");
    assert_eq!(
        summary(index.index().expect("held").catalog().modules()),
        live,
        "the warm generation answers the live catalog's rows"
    );
}

#[test]
fn a_second_observation_of_an_unchanged_generation_reuses_it() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    let store = tempfile::TempDir::new().expect("temporary index store");
    published(store.path(), &snapshot);
    let mut index = PersistentIndex::new(store.path().to_path_buf());
    assert_eq!(index.observe(&snapshot), IndexRefresh::Warm);
    // Repeated observation is allowed (the state owner calls it once per
    // publication, but a caller may repeat one). It must reuse the generation,
    // not load it again: the warm count stays one and no cold rebuild runs.
    assert_eq!(index.observe(&snapshot), IndexRefresh::Updated);
    assert_eq!(index.stats().warm_hits, 1);
    assert_eq!(index.stats().rebuilds, 0);
    assert_eq!(index.stats().updates, 1);
}

#[test]
fn a_missing_store_is_an_exact_rebuild() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    let live = summary(&live_modules(&snapshot));
    let store = tempfile::TempDir::new().expect("temporary index store");
    let mut index = PersistentIndex::new(store.path().to_path_buf());
    assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);
    let stats = index.stats();
    assert!(stats.available);
    assert_eq!(stats.rebuilds, 1);
    assert_eq!(stats.unusable, 1);
    assert!(
        stats.last_failure.as_deref() == Some("no generation is published"),
        "the missing store is named: {stats:?}"
    );
    assert_eq!(
        summary(index.index().expect("held").catalog().modules()),
        live,
        "the rebuild is exact"
    );
    assert!(
        index
            .root()
            .join(index.index().unwrap().identity().generation_name())
            .is_dir(),
        "the rebuilt generation was published for the next process"
    );
}

#[test]
fn a_corrupt_generation_is_refused_and_rebuilt_exactly() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    let live = summary(&live_modules(&snapshot));
    let store = tempfile::TempDir::new().expect("temporary index store");
    let published = published(store.path(), &snapshot);
    let directory = published.directory(store.path());
    let shard = std::fs::read_dir(&directory)
        .expect("read the generation directory")
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("shard-"))
        })
        .expect("the generation has a shard");
    std::fs::write(&shard, b"not an index shard").expect("corrupt the shard");

    let mut index = PersistentIndex::new(store.path().to_path_buf());
    assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);
    let stats = index.stats();
    assert_eq!(stats.unusable, 1, "the corrupt load was counted: {stats:?}");
    assert_eq!(stats.rebuilds, 1);
    assert!(stats.available);
    assert!(
        stats.last_failure.as_deref().is_some_and(
            |reason| reason.contains("shard") && reason.contains("not the one recorded")
        ),
        "the refusal names the corrupt shard: {stats:?}"
    );
    assert_eq!(
        summary(index.index().expect("held").catalog().modules()),
        live,
        "the rebuild is exact, not a partial reuse"
    );
    // The directory now loads cleanly: the rebuild replaced, not shadowed, the
    // corrupt generation.
    let reloaded = SurfaceIndex::load(store.path(), &IndexIdentity::for_snapshot(&snapshot))
        .expect("the replaced generation loads");
    assert!(reloaded.mapped_bytes() > 0);
    // This is the stronger evidence the rebuild wrote a *usable* generation:
    // a fresh handle maps and decodes the replacement from disk, and its
    // catalog equals the live one. The in-memory comparison above can only
    // show the rebuild recomputed the same snapshot; this one shows the bytes
    // a later process will read also carry the same rows.
    assert_eq!(
        summary(reloaded.catalog().modules()),
        live,
        "the disk-decoded replacement answers the live catalog"
    );
}

/// A generation is invisible to every identity component that moved.
///
/// This is the cross-version contract: an upgrade that changes the
/// build, the SDK, the parse configuration or the source structure must not
/// find the previous generation, let alone answer from it. The store names a
/// generation by a digest of all components, so a reader whose identity moved
/// looks in a directory that does not exist and rebuilds exactly; the older
/// generation stays on disk for the older binary and is never partially reused.
#[test]
fn a_generation_is_invisible_to_any_moved_identity_component() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    let live = summary(&live_modules(&snapshot));
    let store = tempfile::TempDir::new().expect("temporary index store");
    let published = published(store.path(), &snapshot);
    let current = published.identity().clone();

    for (component, moved) in [
        ("build", {
            let mut moved = current.clone();
            moved.build = "arkts-lsp 0.0.0-old-build".to_owned();
            moved
        }),
        ("sdk", {
            let mut moved = current.clone();
            moved.sdk = "sdk-moved".to_owned();
            moved
        }),
        ("config", {
            let mut moved = current.clone();
            moved.config = "config-moved".to_owned();
            moved
        }),
        ("project", {
            let mut moved = current.clone();
            moved.project = "project-moved".to_owned();
            moved
        }),
        ("schema", {
            let mut moved = current.clone();
            moved.schema += 1;
            moved
        }),
        ("semantics", {
            let mut moved = current.clone();
            moved.semantics += 1;
            moved
        }),
    ] {
        assert_eq!(
            current.first_difference(&moved),
            Some(component),
            "the test varies exactly one identity component"
        );
        assert!(
            !current.matches(&moved),
            "a moved {component} identity must not match the published generation"
        );
        let refusal = SurfaceIndex::load(store.path(), &moved)
            .expect_err("a moved identity must not load the published generation");
        assert_eq!(
            refusal,
            IndexUnusable::Missing,
            "the generation directory is named by the full identity, so a moved \
             {component} cannot even find the old generation to reuse"
        );
    }

    // The control: the recorded identity still loads the same rows, so the
    // refusals above are identity sensitivity, not a broken fixture.
    let reloaded = SurfaceIndex::load(store.path(), &current).expect("the recorded identity loads");
    assert_eq!(summary(reloaded.catalog().modules()), live);
}

#[test]
fn a_changed_snapshot_updates_the_held_generation() {
    let fixture = Fixture::new();
    let first = fixture.snapshot();
    let store = tempfile::TempDir::new().expect("temporary index store");
    published(store.path(), &first);
    let mut index = PersistentIndex::new(store.path().to_path_buf());
    assert_eq!(index.observe(&first), IndexRefresh::Warm);
    let first_modules = index.stats().modules;

    // A new declaration in one module is a surface change: the identity stays
    // the same (content is deliberately absent from it), so the update is the
    // incremental path, not a cold rebuild.
    let target = fixture.root.join("common/src/main/ets/unit_0_001.ets");
    let original = std::fs::read_to_string(&target).expect("read the target");
    std::fs::write(
        &target,
        format!("{original}\nexport const added_after_warm = 1;\n"),
    )
    .expect("write the changed file");
    let second = fixture.snapshot();
    assert_eq!(index.observe(&second), IndexRefresh::Updated);
    let stats = index.stats();
    assert_eq!(stats.updates, 1);
    assert_eq!(stats.warm_hits, 1);
    assert_eq!(stats.rebuilds, 0);
    assert!(stats.available);
    assert_eq!(
        index.stats().modules,
        first_modules,
        "the same module set is still indexed"
    );
    assert_eq!(
        summary(index.index().expect("held").catalog().modules()),
        summary(&live_modules(&second)),
        "the updated generation answers the current snapshot"
    );
}

/// A host over the `@kit` fixture, with the project preloaded so an
/// observation runs against a real snapshot.
struct SdkProject {
    materialized: arkts_lsp_test_support::sdk_fixture::Materialized,
    host: AnalysisHost,
}

impl SdkProject {
    fn new() -> SdkProject {
        let materialized = SdkFixture::kit_import()
            .materialize()
            .expect("materialize the fixture");
        let host = host_over(&materialized);
        SdkProject { materialized, host }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }
}

/// A fresh host (and therefore a fresh parse cache) over a materialized
/// fixture — the state a new process starts from.
fn host_over(materialized: &arkts_lsp_test_support::sdk_fixture::Materialized) -> AnalysisHost {
    let project =
        Arc::new(ProjectModel::discover(&materialized.project_root).expect("discover the project"));
    let sdk = Arc::new(SdkModel::load(&FsLoaderIo, materialized.sdk_root.clone()));
    let mut host = AnalysisHost::new(project, sdk);
    host.preload_project();
    host
}

/// One SDK declaration input's accounted parse-cache bytes, read the way the
/// observation's own attribution reads them.
fn declaration_bytes(snapshot: &AnalysisSnapshot, path: &Path) -> usize {
    let config = snapshot
        .parse_config_for_path(path)
        .expect("the path has a parser configuration");
    let file = snapshot
        .parse_cache()
        .most_recent_for(path, config)
        .expect("the declaration is resident after the observation");
    arkts_lsp::analysis::query::accounted_bytes_of(&file.key, &file)
}

#[test]
fn an_observation_attributes_the_sdk_declaration_inputs_it_caused() {
    let project = SdkProject::new();
    let snapshot = project.snapshot();
    let store = tempfile::TempDir::new().expect("temporary index store");
    let mut index = PersistentIndex::new(store.path().to_path_buf());
    assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);

    let stats = index.stats();
    let kit = project
        .materialized
        .sdk_path(arkts_lsp_test_support::sdk_fixture::EXAMPLE_KIT_REL);
    let ability = project
        .materialized
        .sdk_path(arkts_lsp_test_support::sdk_fixture::ABILITY_DECLARATION_REL);
    let expected = declaration_bytes(&snapshot, &kit) + declaration_bytes(&snapshot, &ability);
    assert_eq!(
        stats.sdk_declaration_inputs, 2,
        "the kit barrel and the declaration it forwards are the SDK inputs the index read: {stats:?}"
    );
    assert_eq!(
        stats.index_parse_bytes, expected,
        "the attribution is the accounted bytes of exactly those inputs: {stats:?}"
    );
    assert!(stats.index_parse_bytes > 0);
    let cache = snapshot.parse_cache().stats().accounted_bytes;
    assert!(
        stats.index_parse_bytes < cache,
        "the project's own page is charged to the parse section, not to the index: {stats:?} cache={cache}"
    );
}

#[test]
fn a_project_without_sdk_declarations_attributes_nothing_to_the_index() {
    let fixture = Fixture::new();
    let snapshot = fixture.snapshot();
    let store = tempfile::TempDir::new().expect("temporary index store");
    let mut index = PersistentIndex::new(store.path().to_path_buf());
    assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);
    let stats = index.stats();
    assert!(stats.files > 0, "the project itself was indexed: {stats:?}");
    assert_eq!(
        stats.sdk_declaration_inputs, 0,
        "no SDK declaration input exists, so none is attributed: {stats:?}"
    );
    assert_eq!(stats.index_parse_bytes, 0, "{stats:?}");
}

#[test]
fn a_warm_load_charges_no_parse_work_it_did_not_do() {
    let first = SdkProject::new();
    let snapshot = first.snapshot();
    let store = tempfile::TempDir::new().expect("temporary index store");
    let mut index = PersistentIndex::new(store.path().to_path_buf());
    assert_eq!(index.observe(&snapshot), IndexRefresh::Rebuilt);
    assert!(index.stats().sdk_declaration_inputs > 0);

    // A second **process-shaped** session: a fresh host (and therefore a fresh
    // parse cache) over the same project roots and store. Its warm load maps
    // the generation but parses no declaration, so the attribution is zero
    // rather than a copy of the first session's figure.
    let second = host_over(&first.materialized);
    let snapshot = second.snapshot();
    let mut reloaded = PersistentIndex::new(store.path().to_path_buf());
    assert_eq!(reloaded.observe(&snapshot), IndexRefresh::Warm);
    let stats = reloaded.stats();
    assert!(stats.available && stats.mapped_bytes > 0);
    assert_eq!(
        stats.sdk_declaration_inputs, 0,
        "a warm load parsed nothing, so it charges nothing: {stats:?}"
    );
    assert_eq!(stats.index_parse_bytes, 0, "{stats:?}");
}
