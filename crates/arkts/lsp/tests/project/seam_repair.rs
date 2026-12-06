//! Repairs for the R1-LOADER input-ization review: an unlistable parent must
//! never withdraw a file the load read (F1), the budget must bound the package
//! scan without starving seeds and must report truncation honestly (F3), and
//! `DirCache::read` must answer from its own cache (F4).
//!
//! Every fixture is hermetic (`MemLoaderIo`, whose operation log records what
//! reached the provider) except the `DirCache::read` case, which exercises the
//! production provider against a `tempfile` directory and removes it between
//! the two reads. The tests state the corrected semantics directly.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::loader::{LoadBudget, ProjectLoader};
use arkts_lsp::analysis::module_graph::ModuleGraph;
use arkts_lsp::base_db::{DirAnswer, MemLoaderIo, SeamView, path_key};
use arkts_lsp::index::memory::DirCache;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::imports::{ImportResolution, resolve_import_probed_in};
use arkts_lsp::resolution::packages::PackageIndex;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{LanguageKind, TextRange, path_to_uri};
use arkts_lsp_test_support::snapshot::host_with;

const ROOT: &str = "/repair/project";
const ETS: &str = "/repair/project/entry/src/main/ets";
const MAIN: &str = "/repair/project/entry/src/main/ets/main.ets";
const LIB: &str = "/repair/project/entry/src/main/ets/lib.ets";
const OH_MODULES: &str = "/repair/project/oh_modules";

const MAIN_TEXT: &str = "import { helper } from './lib';\nexport const total = helper;\n";
const LIB_TEXT: &str = "export const helper = 1;\n";

fn module_model(name: &str, root: &str, source_root: &str, oh_modules: &[&str]) -> ModuleModel {
    ModuleModel {
        name: name.to_string(),
        root: PathBuf::from(root),
        source_root: PathBuf::from(source_root),
        language: LanguageKind::ArkTs,
        dependencies: BTreeMap::new(),
        oh_modules_roots: oh_modules.iter().map(PathBuf::from).collect(),
        sdk: None,
    }
}

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![module_model("entry", ROOT, ETS, &[OH_MODULES])],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "seam-repair".to_string(),
    })
}

// ------------------------------------------------------------------- F1

/// F1: an unlistable parent (`MemLoaderIo::fail` on the directory; POSIX
/// `chmod 111`: `open(dir/child)` succeeds, `readdir(dir)` fails) makes every
/// candidate probe below it answer `false`. That is not knowledge of absence:
/// the load must keep the file it read, report the listing as a failure, and
/// publish no absence at all.
#[test]
fn an_unlistable_parent_never_withdraws_a_file_the_load_read() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT)
        .add_file(LIB, LIB_TEXT)
        .fail(ETS, "permission denied");

    let mut host = host_with(project(), io.clone());
    let report = host.load_reachable(&[PathBuf::from(MAIN), PathBuf::from(LIB)]);

    assert_eq!(report.files, 2, "both seeds were read through the provider");
    assert!(
        io.text_reads().contains(&PathBuf::from(LIB)),
        "lib.ets was read successfully: {:?}",
        io.text_reads()
    );

    // The unlistable directory is a load failure, not a silent "nothing here".
    assert!(
        report
            .failures
            .iter()
            .any(|(path, error)| { path == Path::new(ETS) && !error.is_not_found() }),
        "the unlistable directory is reported: {:?}",
        report.failures
    );
    assert!(
        report.removed.is_empty(),
        "an unanswerable probe establishes no removal: {:?}",
        report.removed
    );

    // The input the load read survives the transaction that would have
    // withdrawn it before the repair.
    let inputs = host.inputs();
    assert!(
        inputs.file(Path::new(LIB)).is_some(),
        "the file input read from the provider is published"
    );
    assert!(
        !inputs.is_absent_file(Path::new(LIB)),
        "the readable file is not recorded as absent"
    );
    let snapshot = host.snapshot();
    assert_eq!(
        snapshot.text_for_path(Path::new(LIB)).as_deref(),
        Some(LIB_TEXT),
        "the frozen text is served"
    );
    assert!(
        ModuleGraph::new(&snapshot).load(Path::new(LIB)).is_some(),
        "the file still loads from inputs"
    );
    assert!(
        !inputs.is_absent_file(Path::new(ETS).join("lib").as_path()),
        "nor is the extension-less ladder candidate"
    );
}

/// `R1-INPUT-POLICY` on top of F1: a directory the load could not list is not
/// an observation of the names inside it, so the transaction it feeds neither
/// revokes a published absence below it (there is no listing to contradict the
/// record) nor publishes a new one. It is the negative half of "a published
/// listing revokes the absences it contradicts" — the same
/// absent-vs-unavailable distinction F1 draws for file reads.
#[test]
fn an_unlistable_directory_is_not_an_observation_of_its_names() {
    const GHOST: &str = "/repair/project/entry/src/main/ets/ghost.ets";
    const GHOST_CANDIDATE: &str = "/repair/project/entry/src/main/ets/ghost";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT)
        .add_file(LIB, LIB_TEXT)
        .fail(ETS, "permission denied");
    let mut host = host_with(project(), io.clone());
    let mut published = arkts_lsp::base_db::InputTransaction::new();
    published.set_absent_file(GHOST);
    host.apply(published);
    assert!(host.inputs().is_absent_file(Path::new(GHOST)));

    let report = host.load_reachable(&[PathBuf::from(MAIN), PathBuf::from(LIB)]);
    assert!(
        report
            .failures
            .iter()
            .any(|(path, error)| path == Path::new(ETS) && !error.is_not_found()),
        "the unlistable directory is reported as a failure: {:?}",
        report.failures
    );
    assert!(
        host.inputs().is_absent_file(Path::new(GHOST)),
        "no listing, so the published absence is untouched"
    );
    assert!(
        !host.inputs().is_absent_file(Path::new(GHOST_CANDIDATE)),
        "and the ladder publishes no new absence through an unlistable directory"
    );
    assert!(
        host.inputs().file(Path::new(LIB)).is_some(),
        "the file the load read keeps its input, exactly as F1 pins"
    );
}

/// F1, the other half of the distinction: a provider that *answers* "not
/// found" is still published as absent, so a deleted dependency is withdrawn.
/// Without this, the repair would have disabled the absence mechanism.
#[test]
fn a_genuinely_deleted_file_is_still_withdrawn() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT).add_file(LIB, LIB_TEXT);
    let mut host = host_with(project(), io.clone());
    host.load_reachable(&[PathBuf::from(MAIN)]);
    assert!(host.snapshot().text_for_path(Path::new(LIB)).is_some());

    assert!(io.remove(LIB), "the dependency is gone from the provider");
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);

    assert_eq!(
        report.removed,
        vec![PathBuf::from(format!("{ETS}/lib"))],
        "the answered-missing target is reported"
    );
    assert!(
        report.failures.is_empty(),
        "a deletion is not a read or listing failure: {:?}",
        report.failures
    );
    assert!(host.inputs().is_absent_file(Path::new(LIB)));
    assert!(host.inputs().file(Path::new(LIB)).is_none());
    assert!(host.snapshot().text_for_path(Path::new(LIB)).is_none());
}

/// F1 at the resolution level: the same `NotFound` outcome carries the
/// directories the ladder could not list, which is what lets the loader
/// withhold absence without giving up on genuinely missing paths.
#[test]
fn resolution_separates_a_missing_directory_from_one_it_could_not_read() {
    let project = project();
    let sdk = SdkModel::empty();
    let packages = PackageIndex::default();

    // The parent directory is listable and has no `lib`: an answered absence.
    let listable = MemLoaderIo::new();
    listable.add_file(MAIN, MAIN_TEXT);
    let view = SeamView::new(&listable);
    let probe = resolve_import_probed_in(
        &view,
        &project,
        &sdk,
        &packages,
        "./lib",
        Path::new(MAIN),
        TextRange::empty(0u32.into()),
    );
    assert!(matches!(
        probe.resolution,
        Ok(ImportResolution::NotFound(_))
    ));
    assert!(
        probe.unlistable.is_empty(),
        "every candidate was probed: {:?}",
        probe.unlistable
    );

    // The parent directory cannot be listed: the same outcome, but the ladder
    // could not answer for any candidate below it.
    let unlistable = MemLoaderIo::new();
    unlistable
        .add_file(MAIN, MAIN_TEXT)
        .fail(ETS, "permission denied");
    let view = SeamView::new(&unlistable);
    let probe = resolve_import_probed_in(
        &view,
        &project,
        &sdk,
        &packages,
        "./lib",
        Path::new(MAIN),
        TextRange::empty(0u32.into()),
    );
    assert!(matches!(
        probe.resolution,
        Ok(ImportResolution::NotFound(_))
    ));
    assert_eq!(
        probe.unlistable,
        vec![PathBuf::from(ETS)],
        "the directory that could not answer is recorded"
    );
}

// ------------------------------------------------------------------- F3

/// F3: the package scan runs under the load budget. With no seeds it must stop
/// at the directory budget and say so instead of reading on and claiming the
/// walk was complete.
#[test]
fn the_package_scan_is_bounded_and_reports_truncation() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, "export const x = 1;\n");
    for index in 0..1200 {
        io.add_file(
            format!("{OH_MODULES}/@scope{index}/pkg{index}/index.ets"),
            "export const y = 1;\n",
        );
    }

    let model = project();
    let sdk = SdkModel::empty();
    // The directory cap is explicit: since `LoadBudget::default` is
    // the *total* project range (16,384 directories), not the old 1024. The
    // claim below is about the rule, and the rule is the same at any cap.
    let budget = LoadBudget {
        max_dirs: 1024,
        ..LoadBudget::default()
    };
    let mut loader = ProjectLoader::new(io.as_ref(), &model, &sdk).with_budget(budget);
    let report = loader.load_reachable(&[]);

    assert!(
        report.dirs <= budget.max_dirs,
        "the scan respected the directory budget: {}",
        report.dirs
    );
    assert!(
        report.truncated,
        "a refused read is reported as truncation, never as a complete scan"
    );
    assert_eq!(report.files, 0, "there was nothing to load");
    assert_eq!(
        report.provider_reads(),
        report.provider_files + report.provider_dir_pages,
        "the provider-call count is the sum of its parts"
    );
}

/// F3: with a package tree larger than the budget, the seeds still load — a
/// spent directory budget stops the frontier from extending, not the file
/// reads — and the report says the closure was cut short. Nothing the refused
/// probes could not answer is published as absent.
#[test]
fn a_budget_exceeding_package_scan_still_loads_its_seeds() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(MAIN, MAIN_TEXT).add_file(LIB, LIB_TEXT);
    for index in 0..1100 {
        io.add_file(
            format!("{OH_MODULES}/pkg{index}+1.0.0/index.ets"),
            "export const y = 1;\n",
        );
    }

    // An explicit directory cap; see the previous test.
    let budget = LoadBudget {
        max_dirs: 1024,
        ..LoadBudget::default()
    };
    let mut host = host_with(project(), io.clone()).with_load_budget(budget);
    let report = host.load_reachable(&[PathBuf::from(MAIN)]);

    assert!(
        report.dirs <= budget.max_dirs,
        "the scan alone cannot exceed the directory budget: {}",
        report.dirs
    );
    assert!(report.truncated, "truncation is reported: {report:?}");
    assert!(
        report.files >= 1,
        "the seed is read even though the frontier cannot extend: {report:?}"
    );
    assert!(
        host.inputs().file(Path::new(MAIN)).is_some(),
        "the seed's input is published"
    );
    assert_eq!(
        host.snapshot().text_for_path(Path::new(MAIN)).as_deref(),
        Some(MAIN_TEXT)
    );
    // The probe of `./lib` was refused by the budget: that is "could not
    // answer", so `lib.ets` is absent from the store, not recorded as absent.
    assert!(host.inputs().file(Path::new(LIB)).is_none());
    assert!(
        !host.inputs().is_absent_file(Path::new(LIB)),
        "a budget refusal is not a probed absence"
    );
    // `provider_dirs` counts the distinct paths that reached the provider and
    // `dirs` the successful listings among them; a failed probe is a call but
    // no gathered listing, so the call count is the larger one.
    assert!(
        report.provider_dirs >= report.dirs,
        "every gathered listing reached the provider: {report:?}"
    );
}

// ------------------------------------------------------------------- F4

/// F4: `DirCache::read` consults its own cache. Once a directory has been
/// listed, the answer is served from the memo — even after the directory is
/// gone — exactly as the cache documentation promises.
#[test]
fn dir_cache_read_answers_from_its_memo() {
    let temp = tempfile::tempdir().expect("tempdir");
    let dir = temp.path().join("src");
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(dir.join("a.ets"), "a").expect("write");

    let mut cache = DirCache::new();
    let first = cache.read(&dir).expect("first read").clone();
    assert!(first.has_file("a.ets"));
    assert_eq!(cache.get(&dir), Some(&first));

    std::fs::remove_dir_all(&dir).expect("remove");
    let second = cache
        .read(&dir)
        .expect("a cached listing is answered without a provider read");
    assert_eq!(*second, first, "the cached listing never changes");
    assert!(second.has_file("a.ets"));
}

/// F4's companion: the view path keeps the tri-state answer. A listing is
/// memoized, an "unavailable" is passed through and never cached, and a later
/// answer from a richer view is picked up.
#[test]
fn dir_cache_keeps_an_unavailable_answer_distinct_and_uncached() {
    let io = MemLoaderIo::new();
    io.add_file("/p/src/a.ets", "a")
        .fail("/p/src", "permission denied");
    let mut cache = DirCache::new();

    let first = cache.read_answer(&SeamView::new(&io), Path::new("/p/src"));
    assert!(
        matches!(first, DirAnswer::Unavailable(_)),
        "the failed listing is not reported as missing: {first:?}"
    );
    assert!(
        cache.get(Path::new("/p/src")).is_none(),
        "an unavailable answer is not cached"
    );

    assert!(io.remove("/p/src"));
    io.add_dir("/p/src").add_file("/p/src/a.ets", "a");
    let second = cache.read_answer(&SeamView::new(&io), Path::new("/p/src"));
    assert!(
        matches!(second, DirAnswer::Listed(ref listing) if listing.has_file("a.ets")),
        "the retry after the provider changed succeeds: {second:?}"
    );
    assert!(cache.get(Path::new("/p/src")).is_some());
    assert_eq!(path_key(Path::new("/p/src")), PathBuf::from("/p/src"));
}
