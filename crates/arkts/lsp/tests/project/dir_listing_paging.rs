//! A directory wider than one page is enumerated **completely**.
//!
//! Before `LoadBudget::max_dir_entries` was an unrecoverable memory bound
//! on a single directory listing: a directory wider than it made the whole load
//! end as `Failed`. Since it is a **page size**: the loader asks the memo
//! for one provider page at a time ([`SeamMemo::read_dir_page`]), consumes that
//! page's entries, and comes back for the next one, so any bounded-width
//! directory inside the declared range reaches a complete generation while a
//! single page still costs bounded memory.
//!
//! The tests below are hermetic: fixtures are [`MemLoaderIo`] stores, and the
//! only real filesystem use is the `tempfile` fixtures of the provider-contract
//! checks. (The allocator guard for the production streaming scan lives in
//! `bounded_dir_entries.rs`, which owns its test binary for that reason.)
//!
//! The three claims this file pins:
//!
//! 1. widths 4095/4096/4097 and far beyond 4096 all reach `LoadStep::Complete`,
//!    report `!truncated`, and publish every enumerated file;
//! 2. a tiny batch budget suspends and **resumes** the same directory without
//!    re-fetching a page, and one batch fetches a bounded number of pages;
//! 3. the total page budget is still a hard bound, so the anti-DOS property the
//!    old single-listing cut provided was not deleted.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use arkts_lsp::analysis::loader::{BatchBudget, LoadBudget, LoadStep, ProjectLoader};
use arkts_lsp::base_db::{
    DirCursor, DirListing, DirPage, FsLoaderIo, InputError, Inputs, LoaderIo, MemLoaderIo,
    SeamMemo, path_key,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{LanguageKind, path_to_uri};

const ROOT: &str = "/w/project";
const ETS: &str = "/w/project/entry/src/main/ets";
/// The page size the default budget uses ([`DEFAULT_DIR_ENTRY_LIMIT`]).
const PAGE: usize = 4096;

/// A one-module project whose only source root is [`ETS`].
fn project() -> ProjectModel {
    ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS),
            language: LanguageKind::ArkTs,
            dependencies: Default::default(),
            // No `oh_modules` root: the fixture is about the source walk, and
            // an absent package root would only add one probe page.
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "dir-paging".to_string(),
    }
}

/// `width` source files directly under `dir`, named so their sort order is
/// `f000000`, `f000001`, … The text is empty on purpose: this file measures
/// enumeration, and an empty file keeps the closure reads cheap without
/// changing a single page boundary.
fn wide_io(dir: &str, width: usize) -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    for index in 0..width {
        io.add_file(format!("{dir}/f{index:06}.ets"), "");
    }
    io
}

/// The sorted source paths of a `wide_io` fixture under [`ETS`].
fn source_files(width: usize) -> Vec<PathBuf> {
    (0..width)
        .map(|index| PathBuf::from(ETS).join(format!("f{index:06}.ets")))
        .collect()
}

/// Drive the project cursor to its terminal step and return the outcome.
fn run_to_terminal(loader: &mut ProjectLoader<'_, '_>) -> LoadStep {
    loop {
        match loader.step_project() {
            LoadStep::Suspended => continue,
            terminal => return terminal,
        }
    }
}

/// The page of `dir` a provider answers for `after`, panicking on failure.
fn page(io: &dyn LoaderIo, dir: &Path, limit: usize, after: Option<&DirCursor>) -> DirPage {
    io.read_dir_page(dir, limit, after)
        .unwrap_or_else(|error| panic!("page after {after:?} of {}: {error}", dir.display()))
}

// ---------------------------------------------------------------- claim one

/// Widths around the page size and far beyond it all reach one complete
/// generation: `LoadStep::Complete`, `!truncated`, and every file in the
/// published transaction.
#[test]
fn widths_around_the_page_size_reach_a_complete_generation() {
    for width in [PAGE - 1, PAGE, PAGE + 1, 10_000] {
        let io = wide_io(ETS, width);
        let project = project();
        let sdk = SdkModel::empty();
        let mut loader = ProjectLoader::new(io.as_ref(), &project, &sdk);
        loader.start_project(&[], false);
        let terminal = run_to_terminal(&mut loader);
        let LoadStep::Complete(load) = terminal else {
            panic!("width {width}: a pageable directory must complete, got {terminal:?}");
        };
        assert!(
            !load.report.truncated,
            "width {width}: crossing a page boundary is not truncation: {:?}",
            load.report
        );
        assert_eq!(
            load.targets,
            source_files(width),
            "width {width}: every file is enumerated in sorted order"
        );

        // The file table is the whole directory, entry for entry.
        let mut inputs = Inputs::new();
        loader.transaction().apply(&mut inputs);
        let published = inputs.dir(Path::new(ETS)).expect("the listing");
        assert_eq!(
            published.retained(),
            width,
            "width {width}: the published listing holds every entry"
        );
        assert!(
            !published.truncated(),
            "width {width}: the published listing is not a prefix"
        );
        assert_eq!(
            load.report.provider_dir_pages,
            width.div_ceil(PAGE) + 5,
            "width {width}: one provider page per page of the directory, plus \
             the three single-entry anchor listings the  path-anchor phase \
             adds on this fixture (project root, module root, `src/main`) and \
              two install-root probes"
        );
    }
}

/// Deep, wide and mixed trees enumerate completely. The width crosses a page
/// boundary; the depth crosses many batches; the mixing proves the walk keeps
/// every level's entries while it pages one of them.
#[test]
fn deep_wide_and_mixed_trees_enumerate_completely() {
    let io = Arc::new(MemLoaderIo::new());
    // Wide root: two full pages plus a remainder.
    let wide = 2 * PAGE + 7;
    for index in 0..wide {
        io.add_file(format!("{ETS}/root{index:06}.ets"), "");
    }
    // 40 subdirectories with 12 files each: a deeper frontier than one batch.
    let mut nested = 0usize;
    for dir in 0..40 {
        for file in 0..12 {
            io.add_file(format!("{ETS}/sub{dir:03}/g{file:03}.ets"), "");
            nested += 1;
        }
    }
    // A 24-level chain with one file at each level.
    let mut deep = String::from(ETS);
    for level in 0..24 {
        deep.push_str(&format!("/d{level:02}"));
        io.add_file(format!("{deep}/leaf{level:02}.ets"), "");
        nested += 1;
    }

    let project = project();
    let sdk = SdkModel::empty();
    // A one-unit batch: the tree is enumerated over many batches, so the walk
    // really does resume inside a wide directory and inside the deep chain.
    let mut loader = ProjectLoader::new(io.as_ref(), &project, &sdk).with_batch(BatchBudget {
        files: 1,
        dirs: 1,
        bytes: 1,
    });
    loader.start_project(&[], false);
    let terminal = run_to_terminal(&mut loader);
    let LoadStep::Complete(load) = terminal else {
        panic!("a mixed tree must complete, got {terminal:?}");
    };
    assert!(
        !load.report.truncated,
        "a mixed tree is complete inside the default budget: {:?}",
        load.report
    );
    assert_eq!(
        load.targets.len(),
        wide + nested,
        "every file of the wide root, the subdirectories and the deep chain"
    );
    assert!(
        load.report.provider_dir_pages >= wide.div_ceil(PAGE) + 40 + 24,
        "the walk fetched a page for every directory: {:?}",
        load.report
    );
}

// -------------------------------------------------------------- claim two

/// A recording provider: it logs every `read_dir_page` call with its cursor
/// before forwarding to the in-memory store.
#[derive(Debug)]
struct RecordingIo {
    inner: Arc<MemLoaderIo>,
    pages: Mutex<Vec<(PathBuf, Option<PathBuf>)>>,
}

impl RecordingIo {
    fn new(inner: Arc<MemLoaderIo>) -> RecordingIo {
        RecordingIo {
            inner,
            pages: Mutex::new(Vec::new()),
        }
    }

    /// Every page fetched for `dir`, in call order, as `(dir, cursor)`.
    fn pages_of(&self, dir: &Path) -> Vec<(PathBuf, Option<PathBuf>)> {
        self.pages
            .lock()
            .expect("page log")
            .iter()
            .filter(|(path, _)| path == dir)
            .cloned()
            .collect()
    }

    fn page_count(&self, dir: &Path) -> usize {
        self.pages_of(dir).len()
    }
}

impl LoaderIo for RecordingIo {
    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        self.inner.read_text(file)
    }

    fn file_size(&self, file: &Path) -> Option<u64> {
        self.inner.file_size(file)
    }

    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        self.pages.lock().expect("page log").push((
            dir.to_path_buf(),
            after.map(|cursor| cursor.path().to_path_buf()),
        ));
        self.inner.read_dir_page(dir, limit, after)
    }
}

/// A tiny batch budget suspends a wide directory and **resumes** it: every page
/// is fetched exactly once, in order, and one batch fetches a bounded number of
/// pages.
#[test]
fn a_wide_directory_resumes_across_batches_without_re_fetching_a_page() {
    /// Files in the source root. Deliberately many pages (fourteen at
    /// [`SMALL_PAGE`]) so the resume really is driven deep, not once.
    const WIDTH: usize = 40;
    /// The page size: fourteen pages for forty files.
    const SMALL_PAGE: usize = 3;

    let io = wide_io(ETS, WIDTH);
    let recording = RecordingIo::new(io);
    let project = project();
    let sdk = SdkModel::empty();
    let mut loader = ProjectLoader::new(&recording, &project, &sdk)
        .with_budget(LoadBudget {
            max_dir_entries: SMALL_PAGE,
            ..LoadBudget::default()
        })
        // One page — or one file — per batch.
        .with_batch(BatchBudget {
            files: 1,
            dirs: 1,
            bytes: 1,
        });

    loader.start_project(&[], false);
    let mut suspends = 0usize;
    let terminal = loop {
        let before = recording.page_count(Path::new(ETS));
        let step = loader.step_project();
        let fetched = recording.page_count(Path::new(ETS)) - before;
        assert!(
            fetched <= 1,
            "a batch with `dirs: 1` fetched {fetched} pages of one directory"
        );
        match step {
            LoadStep::Suspended => suspends += 1,
            terminal => break terminal,
        }
    };
    let LoadStep::Complete(load) = terminal else {
        panic!("the directory fits the total budget, got {terminal:?}");
    };
    assert!(!load.report.truncated, "{:?}", load.report);
    assert_eq!(load.targets, source_files(WIDTH));
    assert!(
        suspends >= WIDTH.div_ceil(SMALL_PAGE) - 1,
        "the walk really suspended between pages ({suspends} times)"
    );

    let pages = recording.pages_of(Path::new(ETS));
    let mut expected: Vec<Option<PathBuf>> = vec![None];
    for page in 1..WIDTH.div_ceil(SMALL_PAGE) {
        expected.push(Some(
            PathBuf::from(ETS).join(format!("f{:06}.ets", page * SMALL_PAGE - 1)),
        ));
    }
    assert_eq!(
        pages
            .iter()
            .map(|(_, cursor)| cursor.clone())
            .collect::<Vec<_>>(),
        expected,
        "each page is fetched once, in order, resuming exactly after the last entry"
    );
}

// ------------------------------------------------------------ claim three

/// The total page budget is still a hard, honest bound: past it the load is
/// `Failed` and truncated, never silently complete.
#[test]
fn the_total_page_budget_is_still_a_hard_bound() {
    let io = wide_io(ETS, 10);
    let project = project();
    let sdk = SdkModel::empty();
    let mut loader = ProjectLoader::new(io.as_ref(), &project, &sdk).with_budget(LoadBudget {
        max_dir_entries: 1,
        max_dir_pages: 3,
        ..LoadBudget::default()
    });
    loader.start_project(&[], false);
    let terminal = run_to_terminal(&mut loader);
    let LoadStep::Failed(load) = terminal else {
        panic!("a spent page budget must fail the generation, got {terminal:?}");
    };
    assert!(
        load.report.truncated,
        "the page budget refusal is recorded as truncation"
    );
    assert_eq!(
        load.targets,
        source_files(3),
        "the enumeration is the prefix the page budget reached"
    );
    assert_eq!(
        load.report.provider_dir_pages, 3,
        "the budget is exact: three pages, no fourth call"
    );
}

/// The page budget is not only a distinct-path count: one directory alone can
/// exhaust it, which is the bound the old single-listing cut used to give.
#[test]
fn one_wide_directory_alone_can_exhaust_the_page_budget() {
    let io = wide_io(ETS, 20);
    let project = project();
    let sdk = SdkModel::empty();
    let mut loader = ProjectLoader::new(io.as_ref(), &project, &sdk).with_budget(LoadBudget {
        max_dir_entries: 2,
        max_dir_pages: 4,
        ..LoadBudget::default()
    });
    loader.start_project(&[], false);
    let terminal = run_to_terminal(&mut loader);
    let LoadStep::Failed(load) = terminal else {
        panic!("one directory spent the whole page budget, got {terminal:?}");
    };
    assert!(load.report.truncated);
    assert_eq!(load.targets, source_files(8), "four two-entry pages");
}

// ------------------------------------------------ the single-shot contract

/// The single-shot contract is unchanged: a memoized `read_dir` on a
/// lazily probed wide directory still reports `truncated == true`, while the
/// loader-driven paged enumeration of the same memo reaches complete.
#[test]
fn a_single_shot_read_dir_stays_truncated_while_paging_completes() {
    let io = wide_io(ETS, 5);
    let memo = SeamMemo::new();
    let dir = Path::new(ETS);

    // The lazy probe: one page, reported as the truncated prefix it is.
    let probed = memo.read_dir(io.as_ref(), dir, 2).expect("first page");
    assert_eq!(probed.retained(), 2);
    assert!(
        probed.truncated(),
        "a single-shot read of a wider directory is a prefix"
    );
    assert!(
        memo.dir_prefix(dir),
        "the memo knows its enumeration is partial"
    );

    // The loader-driven continuation completes the very same memo.
    let step = memo
        .read_dir_page(io.as_ref(), dir, 2)
        .expect("second page");
    assert!(step.more);
    let step = memo.read_dir_page(io.as_ref(), dir, 2).expect("third page");
    assert!(!step.more, "the directory is exhausted");

    let complete = memo.read_dir(io.as_ref(), dir, 2).expect("memo hit");
    assert_eq!(
        complete.retained(),
        5,
        "the accumulation holds every entry the pages gathered"
    );
    assert!(
        !complete.truncated(),
        "the completed enumeration is no longer a prefix"
    );
    assert!(!memo.dir_prefix(dir));
    assert_eq!(memo.dir_calls(), 1, "one distinct directory");
    assert_eq!(memo.dir_pages(), 3, "three provider pages");
    assert_eq!(
        memo.misses(),
        memo.text_calls() + memo.dir_pages(),
        "the miss counter is text reads plus directory pages"
    );
}

// --------------------------------------------------------- the page merge

/// A page's own hard-truncation fact sticks to the accumulation forever.
#[test]
fn a_hard_truncated_page_poisons_the_accumulation_forever() {
    /// A provider whose first page is a hard-truncated prefix: it cannot
    /// continue, and it says so instead of offering a cursor.
    #[derive(Debug)]
    struct HalfIo(Arc<MemLoaderIo>);

    impl LoaderIo for HalfIo {
        fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
            self.0.read_text(file)
        }

        fn read_dir_page(
            &self,
            dir: &Path,
            limit: usize,
            _after: Option<&DirCursor>,
        ) -> Result<DirPage, InputError> {
            let page = self.0.read_dir_page(dir, limit, None)?;
            // Keep the first page's entries but declare them unrecoverable.
            Ok(DirPage {
                listing: DirListing::new_truncated(
                    page.listing.files,
                    page.listing.dirs,
                    page.listing.other,
                ),
                next: None,
            })
        }
    }

    let io = HalfIo(wide_io(ETS, 5));
    let memo = SeamMemo::new();
    let dir = Path::new(ETS);
    let step = memo.read_dir_page(&io, dir, 2).expect("page");
    assert!(!step.more, "a truncated page cannot continue");
    assert!(step.page.truncated(), "the page reports its truncation");

    // Later calls are terminal: they add nothing and never reach the provider.
    let done = memo.read_dir_page(&io, dir, 2).expect("terminal memo hit");
    assert!(!done.more);
    assert!(done.page.is_empty());
    let listing = memo.read_dir(&io, dir, 2).expect("memo hit");
    assert!(
        listing.truncated(),
        "a hard-truncated accumulation stays truncated forever"
    );
    assert_eq!(listing.retained(), 2, "what the page retained is kept");
}

/// Two directories are enumerated independently: one's pages never leak into
/// the other's listing.
#[test]
fn pages_of_two_directories_do_not_mix() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(format!("{ETS}/a/one.ets"), "")
        .add_file(format!("{ETS}/a/two.ets"), "")
        .add_file(format!("{ETS}/b/three.ets"), "")
        .add_file(format!("{ETS}/b/four.ets"), "");

    let memo = SeamMemo::new();
    let a = format!("{ETS}/a");
    let b = format!("{ETS}/b");
    // Interleave the two enumerations, one page each.
    let first_a = memo
        .read_dir_page(io.as_ref(), Path::new(&a), 1)
        .expect("a");
    assert!(first_a.more);
    let first_b = memo
        .read_dir_page(io.as_ref(), Path::new(&b), 1)
        .expect("b");
    assert!(first_b.more);

    let listing_a = memo.read_dir(io.as_ref(), Path::new(&a), 1).expect("a");
    let listing_b = memo.read_dir(io.as_ref(), Path::new(&b), 1).expect("b");
    // Each accumulation holds exactly its own directory's smallest entry.
    assert_eq!(listing_a.files, vec![PathBuf::from(&a).join("one.ets")]);
    assert_eq!(listing_b.files, vec![PathBuf::from(&b).join("four.ets")]);
    assert_eq!(memo.dir_calls(), 2);
    assert_eq!(memo.dir_pages(), 2);
}

// ------------------------------------------------------ provider contract

/// The provider page protocol itself, pinned at its boundary values for both
/// providers: `limit == 0`, an empty directory, a cursor at or after the last
/// entry, and a cursor that is not a present entry.
#[test]
fn page_boundaries_agree_between_the_memory_and_filesystem_providers() {
    let mem = Arc::new(MemLoaderIo::new());
    for name in ["a.ets", "b.ets", "c.ets"] {
        mem.add_file(format!("{ETS}/{name}"), "");
    }
    let fs_root = tempfile::tempdir().expect("tempdir");
    for name in ["a.ets", "b.ets", "c.ets"] {
        std::fs::write(fs_root.path().join(name), "").expect("write");
    }
    let fs_dir = fs_root.path();

    // The whole directory in two-entry pages, then a cursor at the end.
    let first = page(mem.as_ref(), Path::new(ETS), 2, None);
    assert_eq!(first.listing.retained(), 2);
    assert!(
        !first.listing.truncated(),
        "a page boundary is not truncation"
    );
    let second = page(mem.as_ref(), Path::new(ETS), 2, first.next.as_ref());
    assert_eq!(second.listing.retained(), 1);
    assert!(second.next.is_none(), "the directory is exhausted");
    let last = second.listing.files[0].clone();
    let after_last = page(mem.as_ref(), Path::new(ETS), 2, Some(&DirCursor::new(last)));
    assert!(after_last.listing.is_empty());
    assert!(after_last.next.is_none());

    // A cursor that is not a present entry is a strict lower bound.
    let absent = DirCursor::new(PathBuf::from(ETS).join("bb.ets"));
    let after_absent = page(mem.as_ref(), Path::new(ETS), 8, Some(&absent));
    assert_eq!(
        after_absent.listing.files,
        vec![PathBuf::from(ETS).join("c.ets")]
    );

    // The filesystem provider agrees entry for entry on the same shape,
    // including every degenerate page: a cursor at the end, a cursor that is
    // not a present entry, a zero-size page and an empty directory.
    let fs_first = page(&FsLoaderIo, fs_dir, 2, None);
    assert_eq!(fs_first.listing.files.len(), 2);
    assert!(fs_first.next.is_some() && !fs_first.listing.truncated());
    let fs_end = page(&FsLoaderIo, fs_dir, 8, fs_first.next.as_ref());
    assert_eq!(fs_end.listing.retained(), 1);
    assert!(fs_end.next.is_none());
    let fs_last = fs_end.listing.files[0].clone();
    let fs_after_last = page(&FsLoaderIo, fs_dir, 2, Some(&DirCursor::new(fs_last)));
    assert!(fs_after_last.listing.is_empty());
    assert!(fs_after_last.next.is_none());
    let fs_absent = DirCursor::new(fs_dir.join("bb.ets"));
    let fs_after_absent = page(&FsLoaderIo, fs_dir, 8, Some(&fs_absent));
    assert_eq!(fs_after_absent.listing.files, vec![fs_dir.join("c.ets")]);

    // `limit == 0` cannot advance: a non-empty directory is the one genuinely
    // unrecoverable page and says so; an empty one is exhausted and honest.
    let zero = page(mem.as_ref(), Path::new(ETS), 0, None);
    assert!(zero.listing.is_empty());
    assert!(zero.listing.truncated(), "a zero page cannot advance");
    assert!(zero.next.is_none());
    let fs_zero = page(&FsLoaderIo, fs_dir, 0, None);
    assert!(fs_zero.listing.is_empty());
    assert!(fs_zero.listing.truncated(), "a zero page cannot advance");
    assert!(fs_zero.next.is_none());
    let empty_dir = format!("{ROOT}/empty");
    mem.add_dir(&empty_dir);
    let empty = page(mem.as_ref(), Path::new(&empty_dir), 0, None);
    assert!(empty.listing.is_empty());
    assert!(
        !empty.listing.truncated(),
        "an empty directory has nothing to drop"
    );
    assert!(empty.next.is_none());
    let fs_empty_dir = fs_root.path().join("empty");
    std::fs::create_dir(&fs_empty_dir).expect("create the empty directory");
    let fs_empty = page(&FsLoaderIo, &fs_empty_dir, 0, None);
    assert!(fs_empty.listing.is_empty());
    assert!(
        !fs_empty.listing.truncated(),
        "an empty directory has nothing to drop"
    );
    assert!(fs_empty.next.is_none());

    // The single-shot method folds a continuation into `truncated == true` and
    // leaves the boundary values pinned exactly as they were.
    assert!(
        mem.read_dir(Path::new(ETS), 2)
            .expect("listing")
            .truncated()
    );
    assert!(
        !mem.read_dir(Path::new(ETS), 3)
            .expect("listing")
            .truncated()
    );
    assert!(
        mem.read_dir(Path::new(ETS), 0)
            .expect("listing")
            .truncated()
    );
    let exact = page(mem.as_ref(), Path::new(ETS), 3, None);
    assert_eq!(exact.listing.retained(), 3);
    assert!(
        exact.next.is_none(),
        "exactly the limit entries exhaust the directory"
    );
}

/// A directory that disappears between pages is `NotFound` on the page that
/// discovers it; the memo keeps the prefix it merged and never publishes the
/// directory as absent — the prefix is knowledge the load may have used.
#[test]
fn a_directory_that_vanishes_between_pages_keeps_its_prefix() {
    let mem = Arc::new(MemLoaderIo::new());
    for name in ["a.ets", "b.ets", "c.ets"] {
        mem.add_file(format!("{ETS}/{name}"), "");
    }
    let memo = SeamMemo::new();
    let dir = Path::new(ETS);

    let first = memo
        .read_dir_page(mem.as_ref(), dir, 2)
        .expect("first page");
    assert!(first.more);
    assert!(mem.remove(ETS));

    let error = memo
        .read_dir_page(mem.as_ref(), dir, 2)
        .expect_err("the directory is gone");
    assert!(error.is_not_found(), "a vanished directory is not found");
    assert!(
        memo.dir_prefix(dir),
        "the accumulated prefix is still a prefix"
    );
    let listing = memo.read_dir(mem.as_ref(), dir, 2).expect("memo hit");
    assert!(listing.truncated());
    assert_eq!(listing.retained(), 2, "the merged prefix survives");
    assert!(
        memo.absent_dirs().is_empty(),
        "a directory with a prefix is never published as absent: {:?}",
        memo.absent_dirs()
    );

    // The same mid-enumeration failure for a real filesystem directory.
    let fs_root = tempfile::tempdir().expect("tempdir");
    for name in ["a.ets", "b.ets", "c.ets"] {
        std::fs::write(fs_root.path().join(name), "").expect("write");
    }
    let fs_dir = fs_root.path().to_path_buf();
    let fs_memo = SeamMemo::new();
    let first = fs_memo
        .read_dir_page(&FsLoaderIo, &fs_dir, 2)
        .expect("first page");
    assert!(first.more);
    std::fs::remove_dir_all(&fs_dir).expect("remove the directory");
    let error = fs_memo
        .read_dir_page(&FsLoaderIo, &fs_dir, 2)
        .expect_err("the directory is gone");
    assert!(error.is_not_found());
    assert!(fs_memo.dir_prefix(&fs_dir));
}

/// A provider I/O error mid-enumeration is the same shape: the pages already
/// merged are kept and the directory is reported as unlistable, never as
/// absent.
#[test]
fn a_provider_error_mid_enumeration_keeps_the_prefix_and_reports_unlistable() {
    let mem = Arc::new(MemLoaderIo::new());
    for name in ["a.ets", "b.ets", "c.ets"] {
        mem.add_file(format!("{ETS}/{name}"), "");
    }
    let memo = SeamMemo::new();
    let dir = Path::new(ETS);

    let first = memo
        .read_dir_page(mem.as_ref(), dir, 2)
        .expect("first page");
    assert!(first.more);
    mem.fail(ETS, "the store went away");

    let error = memo
        .read_dir_page(mem.as_ref(), dir, 2)
        .expect_err("the provider failed");
    assert!(!error.is_not_found(), "an I/O failure is not absence");
    // A later call is a memo hit: the failure is not retried.
    assert!(memo.read_dir_page(mem.as_ref(), dir, 2).is_err());
    assert!(
        memo.unlistable_dirs().iter().any(|(path, _)| path == dir),
        "the directory is reported as unlistable: {:?}",
        memo.unlistable_dirs()
    );
    assert!(memo.absent_dirs().is_empty());
    let listing = memo.read_dir(mem.as_ref(), dir, 2).expect("memo hit");
    assert!(listing.truncated());
    assert_eq!(listing.retained(), 2);
}

/// A first-page failure is not a prefix at all: `read_dir` answers the error,
/// and the directory is absent (a `NotFound`) or unlistable (anything else).
#[test]
fn a_first_page_failure_answers_the_error_and_not_a_prefix() {
    let mem = Arc::new(MemLoaderIo::new());
    mem.add_file(format!("{ETS}/a.ets"), "");
    mem.fail(ETS, "permission denied");
    let memo = SeamMemo::new();
    let dir = Path::new(ETS);
    assert!(memo.read_dir_page(mem.as_ref(), dir, 8).is_err());
    assert!(memo.read_dir(mem.as_ref(), dir, 8).is_err());
    assert!(!memo.dir_prefix(dir), "nothing was accumulated");
    assert_eq!(memo.unlistable_dirs().len(), 1);
    assert!(memo.absent_dirs().is_empty());

    // A path that is not a directory at all is absence, with no listing.
    let file = Path::new(ETS).join("a.ets");
    assert!(memo.read_dir(mem.as_ref(), &file, 8).is_err());
    assert_eq!(memo.absent_dirs(), vec![path_key(&file)]);
}

/// A provider that answers the cursor it was handed made no progress; the memo
/// treats it as a hard truncation instead of looping forever.
#[test]
fn a_stalled_provider_cursor_is_hard_truncation_not_an_infinite_loop() {
    /// A provider that always answers the same single entry and cursor.
    #[derive(Debug)]
    struct Stalled;

    impl LoaderIo for Stalled {
        fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
            Err(InputError::not_found(file))
        }

        fn read_dir_page(
            &self,
            dir: &Path,
            _limit: usize,
            _after: Option<&DirCursor>,
        ) -> Result<DirPage, InputError> {
            let entry = dir.join("same.ets");
            Ok(DirPage {
                listing: DirListing::new(vec![entry.clone()], Vec::new(), Vec::new()),
                next: Some(DirCursor::new(entry)),
            })
        }
    }

    let memo = SeamMemo::new();
    let dir = Path::new(ETS);
    let mut calls = 0;
    loop {
        let step = memo.read_dir_page(&Stalled, dir, 4).expect("page");
        calls += 1;
        if !step.more {
            break;
        }
        assert!(calls < 5, "the memo must not chase a stalled cursor");
    }
    assert_eq!(
        calls, 2,
        "the second page repeats the cursor and stops the walk"
    );
    assert!(
        memo.read_dir(&Stalled, dir, 4)
            .expect("memo hit")
            .truncated()
    );
}

/// A `LoadStep::Failed` generation is what a spent page budget produces, and
/// its report says the same thing: a shorter prefix, explicitly truncated.
#[test]
fn the_terminal_step_agrees_with_the_report_after_paging() {
    let io = wide_io(ETS, 7);
    let project = project();
    let sdk = SdkModel::empty();
    let mut loader = ProjectLoader::new(io.as_ref(), &project, &sdk).with_budget(LoadBudget {
        max_dir_entries: 2,
        // Three pages hold six entries; the seventh needs a fourth.
        max_dir_pages: 3,
        ..LoadBudget::default()
    });
    loader.start_project(&[], false);
    let terminal = run_to_terminal(&mut loader);
    let load = match terminal {
        LoadStep::Complete(load) | LoadStep::Failed(load) => load,
        other => panic!("unexpected terminal step: {other:?}"),
    };
    assert!(
        load.report.truncated,
        "the page budget was spent: {:?}",
        load.report
    );
    assert_eq!(load.targets, source_files(6));
}
