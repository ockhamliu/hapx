//! Directory paging reads one enumeration, not one per page.
//!
//! Before the candidate snapshot, every page of a directory re-opened and
//! re-scanned it, so reading `P` pages of an `N`-entry directory visited `N × P`
//! entries. These tests drive the **production** paging path — [`ProjectLoader`]
//! over [`SeamMemo`] and a real `std::fs` provider — and count the work at the
//! real enumeration boundary with [`RecordingFsLoaderIo`], which runs the same
//! filesystem code as [`FsLoaderIo`] and only records what it does.
//!
//! The claims pinned here:
//!
//! 1. a 10,000-entry fixture is enumerated once and visited 10,000 times when
//!    it is paged at `limit = 100`, while the cache-disabled baseline opens it
//!    once per page and visits 1,000,000 entries; both produce the same targets,
//!    pages and report;
//! 2. the candidate list is released when the enumeration completes, fails, or
//!    is not retained because a budget stopped it;
//! 3. pages sliced from a snapshot are identical to the streaming pages for
//!    every limit, cursor, entry kind, Unicode and long name;
//! 4. a directory that disappears is still `NotFound`, a deleted entry is
//!    skipped rather than resurrected, and a new load round enumerates again;
//! 5. concurrent pages of one directory never merge an entry twice or exceed
//!    the candidate budget.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use arkts_lsp::analysis::loader::{BatchBudget, LoadBudget, LoadStep, ProjectLoad, ProjectLoader};
use arkts_lsp::base_db::{
    DirCursor, DirListing, DirPage, DirPageSnapshot, DirSnapshot, FsLoaderIo, InputError, LoaderIo,
    RecordingFsLoaderIo, SeamMemo, path_key,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{LanguageKind, path_to_uri};

/// The page size the wide fixture is paged with: small enough that a 10,000
/// entry directory takes 100 pages.
const WIDE_PAGE: usize = 100;
/// Source files directly under the wide fixture root.
const WIDE_FILES: usize = 7_000;
/// Empty child directories directly under the wide fixture root.
const WIDE_DIRS: usize = 3_000;

/// The candidate list one first-page enumeration retained, through the
/// provider's production entry point.
fn fs_snapshot(io: &dyn LoaderIo, dir: &Path, limit: usize) -> Arc<DirSnapshot> {
    match io
        .read_dir_page_snapshot(dir, limit, usize::MAX)
        .unwrap_or_else(|error| panic!("first page of {}: {error}", dir.display()))
    {
        Some(DirPageSnapshot::Cached { snapshot, .. }) => snapshot,
        other => panic!("expected a cached first page, got {other:?}"),
    }
}

/// A one-module project whose project, module and source root are `root`.
fn project(root: &Path) -> ProjectModel {
    ProjectModel {
        effective: Default::default(),
        root: root.to_path_buf(),
        workspace_uri: path_to_uri(root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.to_path_buf(),
            source_root: root.to_path_buf(),
            language: LanguageKind::ArkTs,
            dependencies: Default::default(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "dir-paging-cache-968".to_string(),
    }
}

/// Drive the loader to its terminal step; the fixture must complete.
fn load(io: &dyn LoaderIo, root: &Path, snapshot_budget: usize) -> ProjectLoad {
    let project = project(root);
    let sdk = SdkModel::empty();
    let budget = LoadBudget {
        max_dir_entries: WIDE_PAGE,
        ..LoadBudget::default()
    };
    let mut loader = ProjectLoader::new(io, &project, &sdk)
        .with_budget(budget)
        .with_dir_snapshot_budget(snapshot_budget);
    loader.start_project(&[], false);
    loop {
        match loader.step_project() {
            LoadStep::Suspended => continue,
            LoadStep::Complete(load) => return load,
            other => panic!("the fixture load must complete, got {other:?}"),
        }
    }
}

/// The 10,000-entry fixture: 7,000 empty `.ets` files and 3,000 empty child
/// directories, created in a deterministic order that is **not** name order (a
/// multiplicative permutation of the creation index), so a provider that
/// returned creation order would fail the sorted-result comparisons.
fn wide_fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("wide fixture root");
    let total = WIDE_FILES + WIDE_DIRS;
    for index in 0..total {
        let slot = (index * 7_919) % total;
        if slot < WIDE_FILES {
            std::fs::write(root.path().join(format!("f{slot:06}.ets")), "")
                .expect("write a wide-fixture file");
        } else {
            std::fs::create_dir(root.path().join(format!("d{:06}", slot - WIDE_FILES)))
                .expect("create a wide-fixture directory");
        }
    }
    root
}

/// Page one directory through a fresh memo, returning the pages, the elapsed
/// time, the memo (for its candidate accounting) and the peak candidate bytes
/// the memo held while paging.
fn page_directory(
    io: &dyn LoaderIo,
    dir: &Path,
    limit: usize,
    snapshot_budget: usize,
) -> (Vec<DirListing>, Duration, SeamMemo, usize) {
    let memo = SeamMemo::with_dir_snapshot_budget(snapshot_budget);
    let start = Instant::now();
    let mut pages = Vec::new();
    let mut peak_snapshot_bytes = 0;
    loop {
        let step = memo
            .read_dir_page(io, dir, limit)
            .unwrap_or_else(|error| panic!("page of {}: {error}", dir.display()));
        peak_snapshot_bytes = peak_snapshot_bytes.max(memo.dir_snapshot_retained_peak_bytes());
        let more = step.more;
        pages.push(step.page);
        if !more {
            break;
        }
    }
    (pages, start.elapsed(), memo, peak_snapshot_bytes)
}

// ---------------------------------------------------------------- the wide fixture

/// The wide fixture is enumerated once when it is paged, and the cache-disabled
/// baseline still shows the pre- `N × P` work.
///
/// Both runs use the same fixture, the same provider and the same loader; the
/// only difference is the candidate budget. Counts are taken at the real
/// `std::fs` boundary, and the wall times are printed for the performance
/// evidence — they are never asserted, because CI cannot judge them.
#[test]
fn a_wide_directory_is_enumerated_once_across_pages() {
    let root = wide_fixture();
    let root_key = path_key(root.path());
    let total = WIDE_FILES + WIDE_DIRS;

    // The cache-disabled baseline: one enumeration per page.
    let streamed_io = RecordingFsLoaderIo::new();
    let streamed_start = Instant::now();
    let streamed_load = load(&streamed_io, root.path(), 0);
    let streamed_elapsed = streamed_start.elapsed();
    let streamed = streamed_io.counters().counts(&root_key);

    // The candidate-snapshot path: one enumeration for the whole directory.
    let cached_io = RecordingFsLoaderIo::new();
    let cached_start = Instant::now();
    let cached_load = load(&cached_io, root.path(), 32 * 1024 * 1024);
    let cached_elapsed = cached_start.elapsed();
    let cached = cached_io.counters().counts(&root_key);

    assert_eq!(
        streamed.opens,
        total.div_ceil(WIDE_PAGE),
        "the baseline opens the directory once per page"
    );
    assert_eq!(
        streamed.entries,
        total * total.div_ceil(WIDE_PAGE),
        "the baseline visits every entry on every page"
    );
    assert_eq!(
        cached.opens, 1,
        "the cached path opens the directory exactly once"
    );
    assert_eq!(
        cached.entries, total,
        "the cached path visits every entry exactly once"
    );
    assert_eq!(
        streamed.probes, total,
        "type probes stay per page in the baseline: one per returned entry"
    );
    assert_eq!(
        cached.probes, total,
        "the cache does not add a hidden whole-directory type probe"
    );

    assert!(
        !cached_load.report.truncated,
        "a page boundary is not truncation: {:?}",
        cached_load.report
    );
    assert!(cached_load.report.failures.is_empty());
    assert_eq!(cached_load.targets.len(), WIDE_FILES);
    assert_eq!(
        streamed_load.targets, cached_load.targets,
        "the cache must not change the enumerated targets"
    );
    assert_eq!(
        streamed_load.report.provider_dir_pages, cached_load.report.provider_dir_pages,
        "the cache must not change the provider page count the budget sees"
    );
    assert_eq!(
        streamed_load.report.provider_dirs, cached_load.report.provider_dirs,
        "the cache must not change the distinct directory count"
    );

    // The enumeration-only comparison: page just the wide root through the
    // production memo, with and without the cache.
    let streamed_io = RecordingFsLoaderIo::new();
    let (streamed_pages, streamed_page_time, streamed_memo, streamed_peak) =
        page_directory(&streamed_io, &root_key, WIDE_PAGE, 0);
    let streamed_counts = streamed_io.counters().counts(&root_key);
    let cached_io = RecordingFsLoaderIo::new();
    let (cached_pages, cached_page_time, cached_memo, cached_peak) =
        page_directory(&cached_io, &root_key, WIDE_PAGE, 32 * 1024 * 1024);
    let cached_counts = cached_io.counters().counts(&root_key);

    assert_eq!(
        streamed_pages, cached_pages,
        "every page, cursor and truncation fact is identical"
    );
    assert_eq!(cached_pages.len(), total.div_ceil(WIDE_PAGE));
    assert_eq!(streamed_counts.opens, total.div_ceil(WIDE_PAGE));
    assert_eq!(streamed_counts.entries, total * total.div_ceil(WIDE_PAGE));
    assert_eq!(cached_counts.opens, 1);
    assert_eq!(cached_counts.entries, total);
    assert_eq!(streamed_memo.dir_enumerations(), 0);
    assert_eq!(streamed_peak, 0, "the streaming path retains no candidates");
    assert_eq!(cached_memo.dir_enumerations(), 1);
    assert_eq!(cached_memo.dir_enumerated_entries(), total);
    assert_eq!(
        cached_memo.dir_snapshot_bytes(),
        0,
        "a completed enumeration releases its candidates"
    );
    assert_eq!(cached_memo.dir_snapshot_count(), 0);
    assert!(
        cached_peak > 0 && cached_peak <= cached_memo.dir_snapshot_budget(),
        "the peak retained candidates stay inside the budget: {cached_peak}"
    );

    println!(
        " wide fixture: entries={total} page={WIDE_PAGE} \
         streamed opens={} entries_visited={} loader={streamed_elapsed:?} paging={streamed_page_time:?}; \
         cached opens={} entries_visited={} loader={cached_elapsed:?} paging={cached_page_time:?} \
         peak_candidate_bytes={cached_peak}",
        streamed_counts.opens, streamed_counts.entries, cached_counts.opens, cached_counts.entries,
    );
}

// ------------------------------------------------------------ release and budgets

/// A directory that fits one page releases the candidate list as soon as the
/// page proves the enumeration complete; a single-shot read never builds one.
#[test]
fn a_single_page_directory_releases_its_candidates() {
    let root = tempfile::tempdir().expect("fixture");
    for name in ["a.ets", "b.ets", "c.ets"] {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let key = path_key(root.path());
    let io = RecordingFsLoaderIo::new();
    let memo = SeamMemo::new();

    let step = memo.read_dir_page(&io, root.path(), 10).expect("page");
    assert!(!step.more);
    assert_eq!(step.page.retained(), 3);
    assert!(!step.page.truncated());
    assert_eq!(io.counters().counts(&key).opens, 1);
    assert_eq!(io.counters().counts(&key).entries, 3);
    assert_eq!(io.counters().counts(&key).probes, 3);
    assert_eq!(memo.dir_enumerations(), 1);
    assert_eq!(memo.dir_enumerated_entries(), 3);
    assert_eq!(memo.dir_snapshot_count(), 0);
    assert_eq!(memo.dir_snapshot_bytes(), 0);

    // A memo hit never reaches the provider again.
    let listing = memo.read_dir(&io, root.path(), 10).expect("memo hit");
    assert_eq!(listing.retained(), 3);
    assert_eq!(io.counters().counts(&key).opens, 1);

    // A single-shot read cannot resume, so it takes the streaming page and
    // builds no candidates: a resolver probe of a very wide directory is as
    // bounded as it was before the cache.
    let single = SeamMemo::new();
    let listing = single.read_dir(&io, root.path(), 10).expect("single-shot");
    assert_eq!(listing.retained(), 3);
    assert_eq!(io.counters().counts(&key).opens, 2);
    assert_eq!(io.counters().counts(&key).entries, 6);
    assert_eq!(single.dir_enumerations(), 0);
    assert_eq!(single.dir_enumerated_entries(), 0);
    assert_eq!(single.dir_snapshot_count(), 0);
    assert_eq!(single.dir_snapshot_bytes(), 0);
}

/// A multi-page enumeration retains its candidates while pages remain and
/// releases them — with their accounted bytes — when the last page completes.
#[test]
fn a_multi_page_directory_releases_its_candidates_on_completion() {
    let root = tempfile::tempdir().expect("fixture");
    let names = ["a.ets", "b.ets", "c.ets", "d.ets", "e.ets"];
    for name in names {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let key = path_key(root.path());
    let io = RecordingFsLoaderIo::new();
    let memo = SeamMemo::new();

    let mut step = memo.read_dir_page(&io, root.path(), 2).expect("page one");
    assert!(step.more);
    assert_eq!(memo.dir_snapshot_count(), 1);
    let cached_bytes = memo.dir_snapshot_bytes();
    assert!(cached_bytes > 0);
    assert!(cached_bytes <= memo.dir_snapshot_budget());
    let mut seen: Vec<PathBuf> = Vec::new();
    seen.extend(step.page.files.iter().cloned());
    while step.more {
        step = memo.read_dir_page(&io, root.path(), 2).expect("next page");
        seen.extend(step.page.files.iter().cloned());
    }
    seen.sort();
    let expected: Vec<PathBuf> = names
        .iter()
        .map(|name| path_key(&root.path().join(name)))
        .collect();
    assert_eq!(seen, expected, "every entry is enumerated exactly once");
    assert_eq!(memo.dir_snapshot_count(), 0);
    assert_eq!(memo.dir_snapshot_bytes(), 0);
    assert_eq!(io.counters().counts(&key).opens, 1);
    assert_eq!(io.counters().counts(&key).entries, names.len());
    assert_eq!(io.counters().counts(&key).probes, names.len());
    assert!(!memo.read_dir(&io, root.path(), 2).expect("hit").truncated());
}

/// Changing the page limit between pages still consumes one ordered
/// enumeration: every entry appears exactly once and the candidates are
/// released when the last page completes.
#[test]
fn a_changing_page_limit_still_pages_one_enumeration() {
    let root = tempfile::tempdir().expect("fixture");
    let names = ["a.ets", "b.ets", "c.ets", "d.ets", "e.ets"];
    for name in names {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let dir = path_key(root.path());
    let io = RecordingFsLoaderIo::new();
    let memo = SeamMemo::new();

    let mut seen = Vec::new();
    let mut step = memo.read_dir_page(&io, &dir, 2).expect("first page");
    seen.extend(step.page.files.iter().cloned());
    let mut limit = 3;
    while step.more {
        step = memo.read_dir_page(&io, &dir, limit).expect("next page");
        seen.extend(step.page.files.iter().cloned());
        limit += 1;
    }
    let expected: Vec<PathBuf> = names.iter().map(|name| path_key(&dir.join(name))).collect();
    assert_eq!(seen, expected, "one ordered pass with no duplicate");
    assert_eq!(io.counters().counts(&dir).opens, 1);
    assert_eq!(io.counters().counts(&dir).entries, names.len());
    assert_eq!(memo.dir_snapshot_count(), 0);
    assert_eq!(memo.dir_snapshot_bytes(), 0);
}

/// A budget that cannot hold the candidates is a performance fallback, never a
/// truncation or a missing entry: the pages, cursors and truncation facts are
/// the streaming algorithm's.
#[test]
fn a_budget_stop_falls_back_to_the_streaming_pages() {
    let root = tempfile::tempdir().expect("fixture");
    for index in 0..20 {
        std::fs::write(root.path().join(format!("f{index:02}.ets")), "").expect("write");
    }
    let key = path_key(root.path());

    let io = RecordingFsLoaderIo::new();
    let (cached_pages, _, cached_memo, _) = page_directory(&io, root.path(), 3, usize::MAX);
    let cached_counts = io.counters().counts(&key);
    assert_eq!(cached_counts.opens, 1);
    assert_eq!(cached_memo.dir_enumerations(), 1);

    // A total budget below one snapshot, and a per-directory ceiling below it:
    // both must fall back without changing a page.
    for (total, per_dir) in [(1, usize::MAX), (usize::MAX, 1)] {
        let io = RecordingFsLoaderIo::new();
        let memo = SeamMemo::with_dir_snapshot_limits(total, per_dir);
        let mut pages = Vec::new();
        loop {
            let step = memo.read_dir_page(&io, root.path(), 3).expect("page");
            let more = step.more;
            pages.push(step.page);
            if !more {
                break;
            }
        }
        assert_eq!(
            pages, cached_pages,
            "the fallback answers the same pages for total={total} per_dir={per_dir}"
        );
        let counts = io.counters().counts(&key);
        assert_eq!(
            counts.opens,
            20usize.div_ceil(3),
            "a stopped cache falls back to one enumeration per page"
        );
        assert_eq!(counts.entries, 20 * 20usize.div_ceil(3));
        assert_eq!(counts.probes, 20, "type probes stay per page");
        assert_eq!(memo.dir_snapshot_count(), 0);
        assert_eq!(memo.dir_snapshot_bytes(), 0);
        assert!(!memo.read_dir(&io, root.path(), 3).expect("hit").truncated());
    }
}

// ------------------------------------------------------- page semantics and mutation

/// A mixed fixture: files, directories, a Unicode name, a long name, symlinks
/// (file, directory, dangling) and `other` entries.
fn mixed_fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().expect("fixture");
    for name in ["a.ets", "b.ets", "c.ets", "d.ets", "e.ets"] {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    std::fs::create_dir(root.path().join("dir_a")).expect("create dir_a");
    std::fs::create_dir(root.path().join("dir_b")).expect("create dir_b");
    std::fs::write(root.path().join("文件.ets"), "").expect("write unicode");
    let long = format!("{}.ets", "l".repeat(180));
    std::fs::write(root.path().join(&long), "").expect("write long name");
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink("a.ets", root.path().join("link_file")).expect("symlink file");
        symlink("dir_a", root.path().join("link_dir")).expect("symlink dir");
        symlink("missing", root.path().join("dangling")).expect("dangling symlink");
    }
    root
}

/// Snapshot pages are byte-for-byte the streaming pages for every limit and
/// cursor the contract pins, including the one unrecoverable `limit == 0` page.
#[test]
fn snapshot_pages_match_the_streaming_pages_at_every_boundary() {
    let root = mixed_fixture();
    let dir = path_key(root.path());
    let snapshot = fs_snapshot(&FsLoaderIo, &dir, 4096);
    let listed = FsLoaderIo.read_dir(&dir, 4096).expect("listing");
    let mut all: Vec<PathBuf> = Vec::new();
    all.extend(listed.files.iter().cloned());
    all.extend(listed.dirs.iter().cloned());
    all.extend(listed.other.iter().cloned());
    all.sort();
    let cursors = [
        None,
        Some(DirCursor::new(dir.join("aaa"))),
        Some(DirCursor::new(all[0].clone())),
        Some(DirCursor::new(all[all.len() / 2].clone())),
        Some(DirCursor::new(all[all.len() - 1].clone())),
        Some(DirCursor::new(dir.join("zzz"))),
    ];
    for limit in [0, 1, 2, 3, 4, 5, 8, 4096] {
        for after in &cursors {
            let streamed = FsLoaderIo
                .read_dir_page(&dir, limit, after.as_ref())
                .expect("streamed page");
            let sliced = FsLoaderIo
                .read_dir_page_from(&snapshot, limit, after.as_ref())
                .expect("snapshot page");
            assert_eq!(
                sliced, streamed,
                "limit={limit} after={after:?} must answer the streaming page"
            );
        }
    }

    // A single-entry directory is the smallest non-empty page set: retain all,
    // a zero limit, and cursors at/before/after its only name.
    let one = tempfile::tempdir().expect("single-entry fixture");
    std::fs::write(one.path().join("only.ets"), "").expect("write");
    let one_dir = path_key(one.path());
    let one_snapshot = fs_snapshot(&FsLoaderIo, &one_dir, 4096);
    for limit in [0, 1, 2] {
        for after in [
            None,
            Some(DirCursor::new(one_dir.join("only.ets"))),
            Some(DirCursor::new(one_dir.join("zzz"))),
        ] {
            let streamed = FsLoaderIo
                .read_dir_page(&one_dir, limit, after.as_ref())
                .expect("streamed");
            let sliced = FsLoaderIo
                .read_dir_page_from(&one_snapshot, limit, after.as_ref())
                .expect("snapshot");
            assert_eq!(
                sliced, streamed,
                "single entry: limit={limit} after={after:?}"
            );
        }
    }
}

/// A pseudo-random fixture (deterministic seed) pages identically through the
/// snapshot for several page sizes, which is the differential the issue asks
/// for without depending on wall-clock time or private containers.
#[test]
fn randomized_paging_matches_the_streaming_algorithm() {
    let root = tempfile::tempdir().expect("fixture");
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    for _ in 0..50 {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        std::fs::write(root.path().join(format!("r{:016x}.ets", state)), "").expect("write");
    }
    let dir = path_key(root.path());
    let snapshot = fs_snapshot(&FsLoaderIo, &dir, 4096);
    for limit in [1, 3, 7, 16, 49, 50, 51] {
        let mut after: Option<DirCursor> = None;
        loop {
            let streamed = FsLoaderIo
                .read_dir_page(&dir, limit, after.as_ref())
                .expect("streamed");
            let sliced = FsLoaderIo
                .read_dir_page_from(&snapshot, limit, after.as_ref())
                .expect("snapshot");
            assert_eq!(sliced, streamed, "limit={limit} after={after:?}");
            match streamed.next {
                Some(next) => after = Some(next),
                None => break,
            }
        }
    }
}

/// A directory that disappears between pages is `NotFound` on the page that
/// discovers it; the merged prefix survives and is never published as absent.
#[test]
fn a_directory_that_vanishes_between_pages_is_not_found() {
    let root = tempfile::tempdir().expect("fixture");
    for name in ["a.ets", "b.ets", "c.ets", "d.ets"] {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let dir = path_key(root.path());
    let memo = SeamMemo::new();
    let first = memo
        .read_dir_page(&FsLoaderIo, &dir, 2)
        .expect("first page");
    assert!(first.more);
    assert_eq!(memo.dir_snapshot_count(), 1);
    std::fs::remove_dir_all(&dir).expect("remove the directory");

    let error = memo
        .read_dir_page(&FsLoaderIo, &dir, 2)
        .expect_err("the directory is gone");
    assert!(error.is_not_found(), "a vanished directory is not found");
    assert!(memo.dir_prefix(&dir));
    assert_eq!(memo.dir_snapshot_count(), 0);
    assert_eq!(memo.dir_snapshot_bytes(), 0);
    let listing = memo.read_dir(&FsLoaderIo, &dir, 2).expect("prefix");
    assert_eq!(listing.retained(), 2);
    assert!(listing.truncated());
    assert!(memo.absent_dirs().is_empty());
}

/// A file deleted between two pages is skipped, not resurrected as an `other`
/// entry, and the page still fills from the candidates after it.
#[test]
fn a_deleted_entry_between_pages_is_skipped() {
    let root = tempfile::tempdir().expect("fixture");
    for name in ["a.ets", "b.ets", "c.ets", "d.ets", "e.ets"] {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let dir = path_key(root.path());
    let memo = SeamMemo::new();
    let first = memo
        .read_dir_page(&FsLoaderIo, &dir, 2)
        .expect("first page");
    assert_eq!(first.page.files.len(), 2);
    std::fs::remove_file(dir.join("c.ets")).expect("remove c");

    let second = memo
        .read_dir_page(&FsLoaderIo, &dir, 2)
        .expect("second page");
    assert!(!second.more, "the page reached the end of the candidates");
    let names: Vec<&str> = second
        .page
        .files
        .iter()
        .filter_map(|path| path.file_name().and_then(|name| name.to_str()))
        .collect();
    assert_eq!(names, vec!["d.ets", "e.ets"]);
    assert!(
        second.page.other.is_empty(),
        "a deleted entry is not resurrected as other: {:?}",
        second.page.other
    );
    let listing = memo.read_dir(&FsLoaderIo, &dir, 2).expect("hit");
    assert!(!listing.truncated());
    assert_eq!(listing.retained(), 4);
    assert_eq!(memo.dir_snapshot_count(), 0);
}

/// A new load round is a new memo and therefore a new enumeration: a file
/// created between rounds is seen, while the old memo keeps its own observation.
#[test]
fn a_new_round_enumerates_the_directory_again() {
    let root = tempfile::tempdir().expect("fixture");
    for name in ["a.ets", "b.ets"] {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let dir = path_key(root.path());
    let io = RecordingFsLoaderIo::new();
    let first = SeamMemo::new();
    assert_eq!(
        first.read_dir(&io, &dir, 10).expect("listing").retained(),
        2
    );
    assert_eq!(io.counters().counts(&dir).opens, 1);

    std::fs::write(dir.join("c.ets"), "").expect("write c");
    // The old observation is frozen at two entries.
    assert_eq!(first.read_dir(&io, &dir, 10).expect("hit").retained(), 2);
    assert_eq!(io.counters().counts(&dir).opens, 1);

    // A new round asks the provider again and sees the new entry.
    let second = SeamMemo::new();
    assert_eq!(
        second.read_dir(&io, &dir, 10).expect("listing").retained(),
        3
    );
    assert_eq!(io.counters().counts(&dir).opens, 2);
}

/// `limit == 0` on a non-empty directory is the one unrecoverable page: it
/// retains nothing, reports truncation and releases its candidates.
#[test]
fn a_zero_page_is_unrecoverable_and_releases_its_candidates() {
    let root = tempfile::tempdir().expect("fixture");
    for name in ["a.ets", "b.ets"] {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let dir = path_key(root.path());
    let memo = SeamMemo::new();
    let step = memo.read_dir_page(&FsLoaderIo, &dir, 0).expect("zero page");
    assert!(!step.more);
    assert!(step.page.is_empty());
    assert!(step.page.truncated());
    assert_eq!(memo.dir_snapshot_count(), 0);
    assert!(memo.dir_prefix(&dir), "the empty page is a prefix");
}

// ------------------------------------------------------------------- failures

/// A provider whose snapshot enumeration or resume page fails on demand, over
/// the production filesystem code for everything else.
#[derive(Debug)]
struct FailingIo {
    inner: FsLoaderIo,
    enumeration_fails: bool,
    resume_fails: bool,
}

impl LoaderIo for FailingIo {
    fn file_size(&self, file: &Path) -> Option<u64> {
        self.inner.file_size(file)
    }

    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        self.inner.read_text(file)
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.inner.read_dir_page(dir, limit, after)
    }

    fn read_dir_page_snapshot(
        &self,
        dir: &Path,
        limit: usize,
        budget_bytes: usize,
    ) -> Result<Option<DirPageSnapshot>, InputError> {
        if self.enumeration_fails {
            return Err(InputError::unreadable(dir, "injected enumeration failure"));
        }
        self.inner.read_dir_page_snapshot(dir, limit, budget_bytes)
    }

    fn read_dir_page_from(
        &self,
        snapshot: &DirSnapshot,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        if self.resume_fails && after.is_some() {
            return Err(InputError::unreadable(
                snapshot.dir(),
                "injected permission denied",
            ));
        }
        self.inner.read_dir_page_from(snapshot, limit, after)
    }
}

/// A first-page enumeration failure is reported as-is, is not a prefix, and
/// retains nothing.
#[test]
fn an_enumeration_failure_is_reported_and_retains_nothing() {
    let root = tempfile::tempdir().expect("fixture");
    std::fs::write(root.path().join("a.ets"), "").expect("write");
    let dir = path_key(root.path());
    let io = FailingIo {
        inner: FsLoaderIo,
        enumeration_fails: true,
        resume_fails: false,
    };
    let memo = SeamMemo::new();
    let error = memo
        .read_dir_page(&io, &dir, 8)
        .expect_err("the enumeration failed");
    assert!(!error.is_not_found(), "an I/O failure is not absence");
    assert!(!memo.dir_prefix(&dir), "nothing was accumulated");
    assert_eq!(memo.dir_snapshot_count(), 0);
    assert_eq!(memo.dir_snapshot_bytes(), 0);
    assert_eq!(memo.dir_enumerations(), 0);
    assert_eq!(memo.unlistable_dirs().len(), 1);
    assert!(memo.absent_dirs().is_empty());
}

/// A resume-page failure keeps the merged prefix, marks the directory
/// unlistable, and releases the candidates and their budget.
#[test]
fn a_resume_failure_releases_the_candidates_and_keeps_the_prefix() {
    let root = tempfile::tempdir().expect("fixture");
    for name in ["a.ets", "b.ets", "c.ets", "d.ets"] {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let dir = path_key(root.path());
    let io = FailingIo {
        inner: FsLoaderIo,
        enumeration_fails: false,
        resume_fails: true,
    };
    let memo = SeamMemo::new();
    let first = memo.read_dir_page(&io, &dir, 2).expect("first page");
    assert!(first.more);
    assert_eq!(memo.dir_snapshot_count(), 1);
    let error = memo
        .read_dir_page(&io, &dir, 2)
        .expect_err("the resume failed");
    assert!(!error.is_not_found());
    assert!(memo.dir_prefix(&dir));
    assert_eq!(memo.dir_snapshot_count(), 0);
    assert_eq!(memo.dir_snapshot_bytes(), 0);
    assert_eq!(memo.unlistable_dirs().len(), 1);
    let listing = memo.read_dir(&io, &dir, 2).expect("memo hit");
    assert_eq!(listing.retained(), 2);
    assert!(listing.truncated());
}

// ----------------------------------------------------------------- concurrency

/// Concurrent pages of one directory never merge an entry twice, never publish
/// a partial page as whole, and never exceed the candidate budget.
#[test]
fn concurrent_pages_of_one_directory_do_not_overlap_or_overspend() {
    let root = tempfile::tempdir().expect("fixture");
    let names: Vec<String> = (0..8).map(|index| format!("f{index}.ets")).collect();
    for name in &names {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let dir = path_key(root.path());
    let io = Arc::new(RecordingFsLoaderIo::new());
    let memo = Arc::new(SeamMemo::with_dir_snapshot_limits(4096, 4096));
    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let io = Arc::clone(&io);
        let memo = Arc::clone(&memo);
        let dir = dir.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            let mut pages = Vec::new();
            for _ in 0..6 {
                match memo.read_dir_page(io.as_ref(), &dir, 2) {
                    Ok(step) => pages.push(step.page),
                    Err(error) => panic!("a concurrent page failed: {error}"),
                }
            }
            pages
        }));
    }
    let mut merged: Vec<PathBuf> = Vec::new();
    for handle in handles {
        for page in handle.join().expect("thread") {
            merged.extend(page.files.iter().cloned());
        }
    }
    merged.sort();
    let mut unique = merged.clone();
    unique.dedup();
    assert_eq!(
        merged, unique,
        "no page may merge an entry another page already merged"
    );
    let expected: Vec<PathBuf> = names
        .iter()
        .map(|name| path_key(&root.path().join(name)))
        .collect();
    assert_eq!(unique, expected, "every entry is published exactly once");
    let listing = memo.read_dir(io.as_ref(), &dir, 2).expect("hit");
    assert!(!listing.truncated());
    assert_eq!(listing.retained(), names.len());
    assert_eq!(memo.dir_snapshot_count(), 0);
    assert_eq!(memo.dir_snapshot_bytes(), 0);
    assert_eq!(
        memo.dir_snapshot_reserved_bytes(),
        0,
        "every reservation is released before the test observes the memo"
    );
    assert!(
        memo.dir_snapshot_peak_bytes() <= memo.dir_snapshot_budget(),
        "in-flight reservations plus retained candidates stay inside the budget: {}",
        memo.dir_snapshot_peak_bytes()
    );
}

// ------------------------------------------------------------ loader integration

/// The loader's targets, failures and truncation facts are identical with and
/// without the candidate cache over a mixed real-filesystem fixture.
#[test]
fn loader_results_are_identical_with_and_without_candidates() {
    let root = mixed_fixture();
    let streamed_io = RecordingFsLoaderIo::new();
    let streamed = load(&streamed_io, root.path(), 0);
    let cached_io = RecordingFsLoaderIo::new();
    let cached = load(&cached_io, root.path(), 32 * 1024 * 1024);

    assert_eq!(streamed.targets, cached.targets);
    assert_eq!(streamed.report.files, cached.report.files);
    assert_eq!(streamed.report.provider_dirs, cached.report.provider_dirs);
    assert_eq!(
        streamed.report.provider_dir_pages,
        cached.report.provider_dir_pages
    );
    assert_eq!(streamed.report.truncated, cached.report.truncated);
    assert_eq!(streamed.report.failures, cached.report.failures);
    assert!(!cached.report.truncated);
    assert!(cached.report.failures.is_empty());
}

// ---------------------------------------------------- review regressions ( R4)

/// Whether this process can read at least one name from `dir`, the property the
/// permission tests use to recognize a privileged runner (where mode bits do
/// not deny root and the assertion would be vacuous).
#[cfg(unix)]
fn entries_readable(dir: &Path) -> bool {
    let Ok(mut entries) = std::fs::read_dir(dir) else {
        return false;
    };
    // Reading a name is not enough for the `r--`/no-`x` case: the test must
    // also be able to traverse to a child, which is what the kind probe needs.
    match entries.next() {
        Some(Ok(entry)) => std::fs::metadata(entry.path()).is_ok(),
        Some(Err(_)) | None => false,
    }
}

/// A read-permission change after the first page must fail closed on the resume
/// page for the **cached and streaming** paths alike: with execute permission
/// retained, `metadata` still succeeds, so only opening the directory reveals
/// that its names can no longer be read.
///
/// This is the reviewer's reproduction over a real filesystem for modes `0300`,
/// `0100`, `0400` and `000`; it restores the mode before the fixture is dropped
/// and skips a mode on a privileged runner (mode bits do not deny root), where
/// the seam-injected EACCES tests cover the same policy.
#[cfg(unix)]
#[test]
fn a_read_permission_change_between_pages_fails_both_paths() {
    use std::os::unix::fs::PermissionsExt;

    struct Restore {
        dir: PathBuf,
        mode: u32,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(self.mode));
        }
    }

    for locked_mode in [0o300, 0o100, 0o400, 0o000] {
        let root = tempfile::tempdir().expect("fixture");
        let dir = root.path().join("locked");
        std::fs::create_dir(&dir).expect("create dir");
        for name in ["a.ets", "b.ets", "c.ets", "d.ets"] {
            std::fs::write(dir.join(name), "").expect("write");
        }
        let original = std::fs::metadata(&dir)
            .expect("metadata")
            .permissions()
            .mode();
        let _restore = Restore {
            dir: dir.clone(),
            mode: original,
        };
        let dir = path_key(&dir);
        let streaming = SeamMemo::with_dir_snapshot_budget(0);
        let cached = SeamMemo::new();
        for memo in [&streaming, &cached] {
            let first = memo
                .read_dir_page(&FsLoaderIo, &dir, 2)
                .expect("first page");
            assert!(first.more, "{locked_mode:o}: the fixture needs two pages");
        }

        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(locked_mode))
            .expect("change permissions");
        if entries_readable(&dir) {
            eprintln!(
                "skipping mode {locked_mode:o}: this runner can still read the directory \
                 (privileged), seam EACCES tests cover the policy"
            );
            continue;
        }

        for (name, memo) in [("streaming", &streaming), ("cached", &cached)] {
            let error = memo
                .read_dir_page(&FsLoaderIo, &dir, 2)
                .expect_err(&format!("{name} mode {locked_mode:o} must fail"));
            assert!(
                matches!(error, InputError::Unreadable { .. }),
                "{name} mode {locked_mode:o}: a read-permission error is unreadable, got {error:?}"
            );
            assert!(
                memo.dir_prefix(&dir),
                "{name} mode {locked_mode:o}: the merged prefix is still a prefix"
            );
            assert_eq!(memo.dir_snapshot_count(), 0);
            assert_eq!(memo.dir_snapshot_bytes(), 0);
            assert_eq!(memo.dir_snapshot_reserved_bytes(), 0);
            let listing = memo.read_dir(&FsLoaderIo, &dir, 2).expect("memo hit");
            assert_eq!(listing.retained(), 2);
            assert!(listing.truncated());
            assert!(
                listing.other.is_empty(),
                "{name} mode {locked_mode:o}: no unreadable entry may be published as other: {:?}",
                listing.other
            );
        }
    }
}

/// The loader fails closed when the read permission disappears between its
/// first and second page: `Failed`, `truncated`, only the merged prefix in the
/// targets, and a recorded failure.
#[cfg(unix)]
#[test]
fn a_read_permission_change_between_pages_fails_the_load() {
    use std::os::unix::fs::PermissionsExt;

    struct Restore {
        dir: PathBuf,
        mode: u32,
    }
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(self.mode));
        }
    }

    /// Chmods the directory right after its first page was built.
    #[derive(Debug)]
    struct ChmodAfterFirstPage {
        inner: FsLoaderIo,
        dir: PathBuf,
        armed: std::sync::atomic::AtomicBool,
    }

    impl LoaderIo for ChmodAfterFirstPage {
        fn file_size(&self, file: &Path) -> Option<u64> {
            self.inner.file_size(file)
        }

        fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
            self.inner.read_text(file)
        }

        fn read_dir_page(
            &self,
            dir: &Path,
            limit: usize,
            after: Option<&DirCursor>,
        ) -> Result<DirPage, InputError> {
            self.inner.read_dir_page(dir, limit, after)
        }

        fn read_dir_page_snapshot(
            &self,
            dir: &Path,
            limit: usize,
            budget_bytes: usize,
        ) -> Result<Option<DirPageSnapshot>, InputError> {
            let answer = self.inner.read_dir_page_snapshot(dir, limit, budget_bytes);
            if answer.is_ok() && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o300))
                    .expect("change permissions after the first page");
            }
            answer
        }

        fn read_dir_page_from(
            &self,
            snapshot: &DirSnapshot,
            limit: usize,
            after: Option<&DirCursor>,
        ) -> Result<DirPage, InputError> {
            self.inner.read_dir_page_from(snapshot, limit, after)
        }
    }

    let root = tempfile::tempdir().expect("fixture");
    for name in ["a.ets", "b.ets", "c.ets", "d.ets"] {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let dir = path_key(root.path());
    let original = std::fs::metadata(root.path())
        .expect("metadata")
        .permissions()
        .mode();
    let _restore = Restore {
        dir: root.path().to_path_buf(),
        mode: original,
    };
    let io = ChmodAfterFirstPage {
        inner: FsLoaderIo,
        dir: dir.clone(),
        armed: std::sync::atomic::AtomicBool::new(true),
    };
    let project = project(root.path());
    let sdk = SdkModel::empty();
    let budget = LoadBudget {
        max_dir_entries: 2,
        ..LoadBudget::default()
    };
    let mut loader = ProjectLoader::new(&io, &project, &sdk)
        .with_budget(budget)
        .with_dir_snapshot_budget(1 << 20);
    loader.start_project(&[], false);
    let terminal = loop {
        match loader.step_project() {
            LoadStep::Suspended => continue,
            terminal => break terminal,
        }
    };
    if entries_readable(&dir) {
        eprintln!("skipping loader permission assertion: this runner can still read the directory");
        return;
    }
    let LoadStep::Failed(load) = terminal else {
        panic!("a read-permission failure must fail the load, got {terminal:?}");
    };
    assert!(load.report.truncated);
    assert!(!load.report.failures.is_empty());
    assert_eq!(load.targets.len(), 2, "only the first page was merged");
}

/// A one-byte budget never materialises the candidate list: the first-page
/// enumeration answers `Uncached`, the memo retains nothing, and the page is
/// still the streaming algorithm's page.
#[test]
fn a_tiny_budget_does_not_materialise_the_candidate_list() {
    let root = tempfile::tempdir().expect("fixture");
    for index in 0..20 {
        std::fs::write(root.path().join(format!("f{index:02}.ets")), "").expect("write");
    }
    let dir = path_key(root.path());
    match FsLoaderIo
        .read_dir_page_snapshot(&dir, 3, 1)
        .expect("first page")
    {
        Some(DirPageSnapshot::Uncached { page, entries }) => {
            assert_eq!(entries, 20, "the scan still visits every entry");
            assert_eq!(page.listing.retained(), 3);
            assert!(page.next.is_some());
        }
        other => panic!("a one-byte budget must not retain candidates: {other:?}"),
    }

    let io = RecordingFsLoaderIo::new();
    let memo = SeamMemo::with_dir_snapshot_budget(1);
    let mut pages = Vec::new();
    loop {
        let step = memo.read_dir_page(&io, &dir, 3).expect("page");
        let more = step.more;
        pages.push(step.page);
        if !more {
            break;
        }
    }
    assert_eq!(pages.len(), 20usize.div_ceil(3));
    assert_eq!(memo.dir_snapshot_count(), 0);
    assert_eq!(memo.dir_snapshot_bytes(), 0);
    assert!(
        memo.dir_snapshot_peak_bytes() <= 1,
        "the peak retained plus reserved candidates stays inside a one-byte budget: {}",
        memo.dir_snapshot_peak_bytes()
    );
    assert_eq!(memo.dir_snapshot_reserved_bytes(), 0);
    assert_eq!(io.counters().counts(&dir).opens, 20usize.div_ceil(3));
}

/// A directory that disappears between the enumeration and its first page is
/// `NotFound` even though the snapshot already holds names.
#[test]
fn a_directory_that_vanishes_before_the_first_page_is_not_found() {
    let root = tempfile::tempdir().expect("fixture");
    std::fs::write(root.path().join("a.ets"), "").expect("write");
    let dir = path_key(root.path());
    let snapshot = fs_snapshot(&FsLoaderIo, &dir, 8);
    std::fs::remove_dir_all(&dir).expect("remove the directory");
    let error = FsLoaderIo
        .read_dir_page_from(&snapshot, 8, None)
        .expect_err("the directory is gone");
    assert!(error.is_not_found());
}

/// Files created or renamed between pages are not observed by that round: the
/// snapshot keeps the enumeration it made, a deleted entry is skipped, and a
/// new round sees the new names.
#[test]
fn additions_and_renames_between_pages_are_not_observed_until_the_next_round() {
    let root = tempfile::tempdir().expect("fixture");
    for name in ["a.ets", "b.ets", "c.ets", "d.ets"] {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let dir = path_key(root.path());
    let io = RecordingFsLoaderIo::new();
    let memo = SeamMemo::new();
    let first = memo.read_dir_page(&io, &dir, 2).expect("first page");
    assert_eq!(first.page.files.len(), 2);

    // `bb` sorts between the snapshot's `b` and `c`, `aa` before every name:
    // the snapshot cannot see either, and the renamed `c` is simply absent.
    std::fs::write(dir.join("bb.ets"), "").expect("create bb");
    std::fs::write(dir.join("aa.ets"), "").expect("create aa");
    std::fs::rename(dir.join("c.ets"), dir.join("cc.ets")).expect("rename c");

    let second = memo.read_dir_page(&io, &dir, 2).expect("second page");
    let names: Vec<&str> = second
        .page
        .files
        .iter()
        .filter_map(|path| path.file_name().and_then(|name| name.to_str()))
        .collect();
    assert_eq!(
        names,
        vec!["d.ets"],
        "only the snapshot's surviving names are returned"
    );
    assert!(second.page.other.is_empty());
    assert!(!second.more);

    // A new round is a new observation and sees all current names.
    let next = SeamMemo::new();
    let listing = next.read_dir(&io, &dir, 8).expect("new round");
    let mut names: Vec<&str> = listing
        .files
        .iter()
        .filter_map(|path| path.file_name().and_then(|name| name.to_str()))
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec!["a.ets", "aa.ets", "b.ets", "bb.ets", "cc.ets", "d.ets"]
    );
}

/// Deleting every candidate beyond a full page leaves one empty terminal page,
/// not a lost or duplicated entry: the continuation is a cursor, not a promise
/// that the candidate still exists.
#[test]
fn deleting_the_tail_candidates_answers_one_empty_terminal_page() {
    let root = tempfile::tempdir().expect("fixture");
    for name in ["a.ets", "b.ets", "c.ets", "d.ets", "e.ets", "f.ets"] {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let dir = path_key(root.path());
    let memo = SeamMemo::new();
    let first = memo.read_dir_page(&FsLoaderIo, &dir, 2).expect("page one");
    assert_eq!(first.page.files.len(), 2);
    std::fs::remove_file(dir.join("e.ets")).expect("remove e");
    std::fs::remove_file(dir.join("f.ets")).expect("remove f");
    let second = memo.read_dir_page(&FsLoaderIo, &dir, 2).expect("page two");
    assert_eq!(second.page.files.len(), 2);
    assert!(second.more, "the page is full, so a cursor remains");
    let third = memo
        .read_dir_page(&FsLoaderIo, &dir, 2)
        .expect("page three");
    assert!(third.page.is_empty());
    assert!(!third.more);
    let listing = memo.read_dir(&FsLoaderIo, &dir, 2).expect("hit");
    assert_eq!(listing.retained(), 4, "no entry was lost or duplicated");
    assert!(!listing.truncated());
}

// ------------------------------------------------ reservations and loader failures

/// A provider that lets both racing first pages take their reservation before
/// either enumerates, so the test can observe the concurrent reservation bound.
#[derive(Debug)]
struct BarrierIo {
    inner: FsLoaderIo,
    barrier: Arc<Barrier>,
    memo: Arc<SeamMemo>,
    observed: Arc<AtomicUsize>,
}

impl LoaderIo for BarrierIo {
    fn file_size(&self, file: &Path) -> Option<u64> {
        self.inner.file_size(file)
    }

    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        self.inner.read_text(file)
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.inner.read_dir_page(dir, limit, after)
    }

    fn read_dir_page_snapshot(
        &self,
        dir: &Path,
        limit: usize,
        budget_bytes: usize,
    ) -> Result<Option<DirPageSnapshot>, InputError> {
        self.barrier.wait();
        self.observed
            .fetch_max(self.memo.dir_snapshot_reserved_bytes(), Ordering::SeqCst);
        self.inner.read_dir_page_snapshot(dir, limit, budget_bytes)
    }

    fn read_dir_page_from(
        &self,
        snapshot: &DirSnapshot,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.inner.read_dir_page_from(snapshot, limit, after)
    }
}

/// Two concurrent first pages reserve before they enumerate; the sum of their
/// reservations, and every later retained snapshot, stays inside the memo's
/// budget, and both directories still page completely.
#[test]
fn concurrent_first_pages_reserve_inside_the_budget() {
    let root = tempfile::tempdir().expect("fixture");
    for sub in ["a", "b"] {
        let dir = root.path().join(sub);
        std::fs::create_dir(&dir).expect("create dir");
        for index in 0..6 {
            std::fs::write(dir.join(format!("f{index}.ets")), "").expect("write");
        }
    }
    let dir_a = path_key(&root.path().join("a"));
    let dir_b = path_key(&root.path().join("b"));
    let sample = fs_snapshot(&FsLoaderIo, &dir_a, 6).accounted_bytes();
    let budget = sample + 1;
    let memo = Arc::new(SeamMemo::with_dir_snapshot_limits(budget, sample));
    let observed = Arc::new(AtomicUsize::new(0));
    let io = Arc::new(BarrierIo {
        inner: FsLoaderIo,
        barrier: Arc::new(Barrier::new(2)),
        memo: Arc::clone(&memo),
        observed: Arc::clone(&observed),
    });
    let mut handles = Vec::new();
    for dir in [dir_a, dir_b] {
        let io = Arc::clone(&io);
        let memo = Arc::clone(&memo);
        handles.push(std::thread::spawn(move || {
            let mut seen = Vec::new();
            loop {
                let step = memo
                    .read_dir_page(io.as_ref(), &dir, 2)
                    .expect("a concurrent page must answer");
                seen.extend(step.page.files.iter().cloned());
                if !step.more {
                    break;
                }
            }
            seen
        }));
    }
    for handle in handles {
        let seen = handle.join().expect("thread");
        assert_eq!(seen.len(), 6, "each directory pages completely: {seen:?}");
    }
    assert_eq!(
        observed.load(Ordering::SeqCst),
        budget,
        "the two in-flight reservations together hold exactly the budget"
    );
    assert_eq!(memo.dir_snapshot_reserved_bytes(), 0);
    assert!(
        memo.dir_snapshot_peak_bytes() <= budget,
        "retained plus reserved candidates never exceed the budget: {}",
        memo.dir_snapshot_peak_bytes()
    );
    assert!(memo.dir_snapshot_bytes() <= budget);
    assert_eq!(memo.dir_snapshot_count(), 0);
}

/// The loader treats a resume-page permission failure as a failed, truncated
/// load — the cache cannot turn it into a complete one.
#[test]
fn a_resume_permission_failure_fails_the_load() {
    let root = tempfile::tempdir().expect("fixture");
    for name in ["a.ets", "b.ets", "c.ets", "d.ets"] {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let io = FailingIo {
        inner: FsLoaderIo,
        enumeration_fails: false,
        resume_fails: true,
    };
    let project = project(root.path());
    let sdk = SdkModel::empty();
    let budget = LoadBudget {
        max_dir_entries: 2,
        ..LoadBudget::default()
    };
    let mut loader = ProjectLoader::new(&io, &project, &sdk)
        .with_budget(budget)
        .with_dir_snapshot_budget(1 << 20);
    loader.start_project(&[], false);
    let terminal = loop {
        match loader.step_project() {
            LoadStep::Suspended => continue,
            terminal => break terminal,
        }
    };
    let LoadStep::Failed(load) = terminal else {
        panic!("a resume failure must fail the load, got {terminal:?}");
    };
    assert!(load.report.truncated);
    assert!(!load.report.failures.is_empty());
    assert_eq!(load.targets.len(), 2, "the merged prefix is what was found");
}

/// The production `std::fs` loop fails in the middle of an enumeration (the
/// recording seam injects the failure after two entries): neither the streaming
/// nor the cached first page publishes a partial page or candidate list.
#[test]
fn an_iterator_failure_mid_enumeration_publishes_no_partial_page() {
    let root = tempfile::tempdir().expect("fixture");
    for name in ["a.ets", "b.ets", "c.ets", "d.ets"] {
        std::fs::write(root.path().join(name), "").expect("write");
    }
    let dir = path_key(root.path());
    for (label, snapshot_budget) in [("cached", 1 << 20), ("streaming", 0)] {
        let io = RecordingFsLoaderIo::new().failing_after_entries(2);
        let memo = SeamMemo::with_dir_snapshot_budget(snapshot_budget);
        let error = memo
            .read_dir_page(&io, &dir, 2)
            .expect_err("the iterator failed");
        assert!(
            !error.is_not_found(),
            "{label}: a mid-scan failure is not absence"
        );
        assert!(
            !memo.dir_prefix(&dir),
            "{label}: no partial page was published"
        );
        assert_eq!(memo.dir_snapshot_count(), 0, "{label}");
        assert_eq!(memo.dir_snapshot_bytes(), 0, "{label}");
        assert_eq!(memo.dir_snapshot_reserved_bytes(), 0, "{label}");
        assert_eq!(memo.unlistable_dirs().len(), 1, "{label}");
        let counts = io.counters().counts(&dir);
        assert_eq!(
            counts.entries, 2,
            "{label}: the production loop visited exactly the two entries before the injected failure"
        );
        assert_eq!(counts.opens, 1, "{label}: one enumeration was attempted");
    }
}

/// Cancellation stops a cached paging load at its next checkpoint without
/// publishing a generation; the cache does not bypass the checkpoint.
#[test]
fn cancellation_stops_cached_paging_at_a_checkpoint() {
    let root = tempfile::tempdir().expect("fixture");
    for index in 0..40 {
        std::fs::write(root.path().join(format!("f{index:02}.ets")), "").expect("write");
    }
    let io = RecordingFsLoaderIo::new();
    let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let predicate = {
        let cancelled = std::sync::Arc::clone(&cancelled);
        move || cancelled.load(Ordering::SeqCst)
    };
    let project = project(root.path());
    let sdk = SdkModel::empty();
    let budget = LoadBudget {
        max_dir_entries: 2,
        ..LoadBudget::default()
    };
    let mut loader = ProjectLoader::new(&io, &project, &sdk)
        .with_budget(budget)
        .with_batch(BatchBudget {
            dirs: 1,
            ..BatchBudget::default()
        })
        .with_dir_snapshot_budget(1 << 20)
        .with_cancellation(&predicate);
    loader.start_project(&[], false);
    assert!(matches!(loader.step_project(), LoadStep::Suspended));
    assert!(
        io.counters().totals().opens > 0,
        "the first batch enumerated the cached directory"
    );
    cancelled.store(true, Ordering::SeqCst);
    assert!(matches!(loader.step_project(), LoadStep::Cancelled));
}

// ------------------------------------------------------------------ benchmark

/// The opt-in flag of [`wide_directory_paging_benchmark`]: the ordinary suite
/// creates no timing expectations, so the benchmark is explicitly requested.
const BENCH_ENV: &str = "HAPX_DIR_PAGING_BENCH";

/// The number of paired repetitions the performance evidence uses.
const BENCH_REPETITIONS: usize = 50;

/// The prefixed percentile of a sorted duration list (nearest rank).
fn percentile(sorted: &[Duration], percent: usize) -> Duration {
    let rank = (percent * sorted.len()).div_ceil(100).max(1);
    sorted[rank - 1]
}

/// One first page through a fresh memo, timed.
fn first_page_time(
    io: &dyn LoaderIo,
    dir: &Path,
    limit: usize,
    snapshot_budget: usize,
) -> (Duration, bool) {
    let memo = SeamMemo::with_dir_snapshot_budget(snapshot_budget);
    let start = Instant::now();
    let step = memo
        .read_dir_page(io, dir, limit)
        .unwrap_or_else(|error| panic!("first page of {}: {error}", dir.display()));
    let elapsed = start.elapsed();
    (elapsed, step.more)
}

/// The paired streaming/cached benchmark over the 10,000-entry fixture.
///
/// This is the reproducible harness the issue asks for, **not** a CI wall-clock
/// assertion: it runs only with `HAPX_DIR_PAGING_BENCH=1` and asserts only the
/// deterministic counts. Both paths page the same fixture through the
/// production memo and provider; the fixture stays warm after the first
/// repetition, which is stated rather than presented as a cold measurement.
///
/// ```text
/// HAPX_DIR_PAGING_BENCH=1 cargo test --release -p arkts-lsp \
///   --test dir_paging_cache wide_directory_paging_benchmark -- --nocapture
/// ```
#[test]
fn wide_directory_paging_benchmark() {
    if std::env::var_os(BENCH_ENV).is_none() {
        return;
    }
    let root = wide_fixture();
    let root_key = path_key(root.path());
    let total = WIDE_FILES + WIDE_DIRS;
    let mut streamed_times = Vec::with_capacity(BENCH_REPETITIONS);
    let mut cached_times = Vec::with_capacity(BENCH_REPETITIONS);
    let mut fallback_times = Vec::with_capacity(BENCH_REPETITIONS);
    let mut peak_bytes = 0;
    for _ in 0..BENCH_REPETITIONS {
        let io = RecordingFsLoaderIo::new();
        let (pages, elapsed, memo, _) = page_directory(&io, &root_key, WIDE_PAGE, 0);
        let counts = io.counters().counts(&root_key);
        assert_eq!(pages.len(), total.div_ceil(WIDE_PAGE));
        assert_eq!(counts.opens, total.div_ceil(WIDE_PAGE));
        assert_eq!(counts.entries, total * total.div_ceil(WIDE_PAGE));
        assert_eq!(memo.dir_enumerations(), 0);
        streamed_times.push(elapsed);

        let io = RecordingFsLoaderIo::new();
        let (pages, elapsed, memo, peak) =
            page_directory(&io, &root_key, WIDE_PAGE, 32 * 1024 * 1024);
        let counts = io.counters().counts(&root_key);
        assert_eq!(pages.len(), total.div_ceil(WIDE_PAGE));
        assert_eq!(counts.opens, 1);
        assert_eq!(counts.entries, total);
        assert_eq!(memo.dir_enumerations(), 1);
        assert_eq!(memo.dir_snapshot_bytes(), 0);
        peak_bytes = peak_bytes.max(peak);
        cached_times.push(elapsed);

        // The fallback interleaves its repetition with the two above, so a
        // machine that drifts during the run moves all three together. A budget
        // that cannot hold the 10,000-entry candidates still enumerates once for
        // the first page, then pages the rest through the streaming path.
        let io = RecordingFsLoaderIo::new();
        let (pages, elapsed, memo, _) = page_directory(&io, &root_key, WIDE_PAGE, 1);
        assert_eq!(pages.len(), total.div_ceil(WIDE_PAGE));
        assert_eq!(
            io.counters().counts(&root_key).opens,
            total.div_ceil(WIDE_PAGE)
        );
        assert_eq!(memo.dir_snapshot_count(), 0);
        fallback_times.push(elapsed);
    }

    // First-page-only, small-directory and empty-directory scenarios: the cache
    // must not regress a caller that never asks for a second page.
    let small = tempfile::tempdir().expect("small fixture");
    for index in 0..10 {
        std::fs::write(small.path().join(format!("s{index}.ets")), "").expect("write");
    }
    let small_key = path_key(small.path());
    let empty = tempfile::tempdir().expect("empty fixture");
    let empty_key = path_key(empty.path());
    let mut wide_first_streamed = Vec::new();
    let mut wide_first_cached = Vec::new();
    let mut small_streamed = Vec::new();
    let mut small_cached = Vec::new();
    let mut empty_streamed = Vec::new();
    let mut empty_cached = Vec::new();
    for _ in 0..BENCH_REPETITIONS {
        let (elapsed, more) = first_page_time(&RecordingFsLoaderIo::new(), &root_key, WIDE_PAGE, 0);
        assert!(more);
        wide_first_streamed.push(elapsed);
        let (elapsed, more) = first_page_time(
            &RecordingFsLoaderIo::new(),
            &root_key,
            WIDE_PAGE,
            32 * 1024 * 1024,
        );
        assert!(more);
        wide_first_cached.push(elapsed);
        let (elapsed, more) = first_page_time(&RecordingFsLoaderIo::new(), &small_key, 100, 0);
        assert!(!more);
        small_streamed.push(elapsed);
        let (elapsed, more) = first_page_time(
            &RecordingFsLoaderIo::new(),
            &small_key,
            100,
            32 * 1024 * 1024,
        );
        assert!(!more);
        small_cached.push(elapsed);
        let (elapsed, more) = first_page_time(&RecordingFsLoaderIo::new(), &empty_key, 100, 0);
        assert!(!more);
        empty_streamed.push(elapsed);
        let (elapsed, more) = first_page_time(
            &RecordingFsLoaderIo::new(),
            &empty_key,
            100,
            32 * 1024 * 1024,
        );
        assert!(!more);
        empty_cached.push(elapsed);
    }

    for times in [
        &mut streamed_times,
        &mut cached_times,
        &mut fallback_times,
        &mut wide_first_streamed,
        &mut wide_first_cached,
        &mut small_streamed,
        &mut small_cached,
        &mut empty_streamed,
        &mut empty_cached,
    ] {
        times.sort();
    }
    let report = |name: &str, times: &[Duration]| {
        println!(
            "{name}: p50={:?} p95={:?}",
            percentile(times, 50),
            percentile(times, 95)
        );
    };
    println!(
        " benchmark: entries={total} page={WIDE_PAGE} \
         repetitions={BENCH_REPETITIONS} warm=true peak_candidate_bytes={peak_bytes}"
    );
    report("wide full paging, streamed", &streamed_times);
    report("wide full paging, cached", &cached_times);
    report("wide full paging, budget fallback", &fallback_times);
    report("wide first page only, streamed", &wide_first_streamed);
    report("wide first page only, cached", &wide_first_cached);
    report("small (10) single page, streamed", &small_streamed);
    report("small (10) single page, cached", &small_cached);
    report("empty single page, streamed", &empty_streamed);
    report("empty single page, cached", &empty_cached);
    let mut ratios: Vec<f64> = streamed_times
        .iter()
        .zip(&cached_times)
        .map(|(streamed, cached)| cached.as_secs_f64() / streamed.as_secs_f64())
        .collect();
    ratios.sort_by(|left, right| left.partial_cmp(right).expect("finite ratios"));
    println!(
        "wide full paging, cached/streamed ratio median={:.3}x",
        ratios[ratios.len() / 2]
    );
}

/// The retained-candidate budget boundary is exact: one byte less drops the
/// snapshot and falls back, the accounted size itself and one byte more retain
/// it, for both the per-directory ceiling and the whole-memo total.
#[test]
fn the_candidate_budget_boundary_is_exact() {
    let root = tempfile::tempdir().expect("fixture");
    for index in 0..6 {
        std::fs::write(root.path().join(format!("f{index}.ets")), "").expect("write");
    }
    let dir = path_key(root.path());
    let measured = fs_snapshot(&FsLoaderIo, &dir, 4096).accounted_bytes();
    assert!(measured > 0);

    let cases = [
        (measured - 1, usize::MAX, false, "total below the snapshot"),
        (measured, usize::MAX, true, "total exactly at the snapshot"),
        (measured + 1, usize::MAX, true, "total above the snapshot"),
        (
            usize::MAX,
            measured - 1,
            false,
            "per-directory below the snapshot",
        ),
        (usize::MAX, measured, true, "per-directory at the snapshot"),
        (
            usize::MAX,
            measured + 1,
            true,
            "per-directory above the snapshot",
        ),
    ];
    for (total, per_dir, retained, what) in cases {
        let memo = SeamMemo::with_dir_snapshot_limits(total, per_dir);
        let step = memo.read_dir_page(&FsLoaderIo, &dir, 2).expect("page");
        assert!(step.more, "{what}: the fixture must need a second page");
        assert_eq!(
            memo.dir_snapshot_count(),
            usize::from(retained),
            "{what}: retained count"
        );
        assert_eq!(
            memo.dir_snapshot_bytes(),
            if retained { measured } else { 0 },
            "{what}: charged bytes"
        );
    }
}
