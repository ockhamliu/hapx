//! The anti-materialisation guard for [`FsLoaderIo`]'s directory scan.
//!
//! `LoaderIo::read_dir_page` may keep only the stable smallest `limit` entries
//! of a directory *while reading it*; a `read_dir -> collect -> sort ->
//! take(limit)` implementation answers the same listing but materialises the
//! whole directory first. The difference is invisible to every behavioural
//! assertion, so this file observes it where it actually lives: the process
//! allocator.
//!
//! The test arms a tracking allocator around one `read_dir` (the
//! single-shot contract, which is now the first page) and one `read_dir_page`
//!  of a directory far wider than the limit,
//! and asserts the peak live heap during those calls stays under a threshold no
//! correct streaming scan can reach. A mutation back to collect-sort-take
//! allocates one path per entry and fails the assertion.
//!
//! The binary holds exactly **one** test on purpose: tests in one binary share
//! the process allocator, so a second test running concurrently could be the
//! allocation the peak measurement sees. The allocator is process-local, so a
//! different test binary cannot pollute it either.
//!
//! [`FsLoaderIo`]: arkts_lsp::base_db::FsLoaderIo

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use arkts_lsp::base_db::{FsLoaderIo, LoaderIo};

/// A pass-through allocator that records the peak live heap while armed.
struct PeakTracking;

/// Whether allocations are currently measured.
static ARMED: AtomicBool = AtomicBool::new(false);
/// Live bytes, maintained on every allocation so the baseline is exact.
static LIVE: AtomicIsize = AtomicIsize::new(0);
/// The highest [`LIVE`] observed while [`ARMED`].
static PEAK: AtomicIsize = AtomicIsize::new(0);

unsafe impl GlobalAlloc for PeakTracking {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            let size = layout.size() as isize;
            let live = LIVE.fetch_add(size, Ordering::Relaxed) + size;
            if ARMED.load(Ordering::Relaxed) {
                PEAK.fetch_max(live, Ordering::Relaxed);
            }
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size() as isize, Ordering::Relaxed);
        unsafe { System.dealloc(pointer, layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = unsafe { System.realloc(pointer, layout, new_size) };
        if !moved.is_null() {
            let delta = new_size as isize - layout.size() as isize;
            let live = LIVE.fetch_add(delta, Ordering::Relaxed) + delta;
            if ARMED.load(Ordering::Relaxed) {
                PEAK.fetch_max(live, Ordering::Relaxed);
            }
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: PeakTracking = PeakTracking;

#[test]
fn a_very_wide_directory_is_scanned_without_materialising_it() {
    /// Entries the directory holds: far more than the limit below.
    const WIDTH: usize = 12_000;
    /// The retention limit the read asks for.
    const LIMIT: usize = 8;
    /// The peak live-heap ceiling for the measured calls. A streaming scan
    /// holds at most `LIMIT` paths (well under 4 KiB here); a whole-directory
    /// `Vec<PathBuf>` for this width is over a megabyte.
    const MAX_PEAK_BYTES: isize = 256 * 1024;

    let dir = tempfile::tempdir().expect("tempdir");
    for index in 0..WIDTH {
        std::fs::write(dir.path().join(format!("f{index:06}.ets")), b"").expect("write");
    }

    // Warm the path: the measurement is about retained entries, not the first
    // filesystem touch.
    let warm = FsLoaderIo.read_dir(dir.path(), LIMIT).expect("warm read");
    assert_eq!(warm.retained(), LIMIT);

    let baseline = LIVE.load(Ordering::SeqCst);
    PEAK.store(baseline, Ordering::SeqCst);
    ARMED.store(true, Ordering::SeqCst);
    // The single-shot contract: the first page, a live continuation
    // mapped to truncation.
    let listing = FsLoaderIo
        .read_dir(dir.path(), LIMIT)
        .expect("bounded read");
    // The paging protocol: the same page, with the continuation
    // cursor instead of the truncation flag.
    let page = FsLoaderIo
        .read_dir_page(dir.path(), LIMIT, None)
        .expect("bounded page");
    ARMED.store(false, Ordering::SeqCst);
    let peak = PEAK.load(Ordering::SeqCst);

    assert_eq!(
        listing.retained(),
        LIMIT,
        "the scan must retain exactly the limit when the directory is wider"
    );
    assert!(listing.truncated(), "a 12,000-entry directory is truncated");
    assert_eq!(
        listing.files,
        (0..LIMIT)
            .map(|index| dir.path().join(format!("f{index:06}.ets")))
            .collect::<Vec<_>>(),
        "the retained set is the stable smallest prefix"
    );
    assert_eq!(
        page.listing.files, listing.files,
        "the page holds the same stable smallest prefix"
    );
    assert!(
        !page.listing.truncated(),
        "a page boundary is not truncation"
    );
    assert!(
        page.next.is_some(),
        "the page carries the continuation cursor"
    );

    let peak_delta = peak - baseline;
    assert!(
        peak_delta < MAX_PEAK_BYTES,
        "a streaming scan retains at most {LIMIT} entries, but {peak_delta} bytes were live at \
         once: the directory was materialised before the retention limit applied"
    );
}
