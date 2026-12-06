//! In-memory directory-listing memo for resolution.
//!
//! The cache itself performs no IO: it memoizes listings read through an
//! [`InputView`] (frozen inputs) or, for the loader-boundary convenience
//! [`read`](DirCache::read), through the production [`FsLoaderIo`] provider.
//! Entries are sorted and immutable once read; failed reads are not cached, so
//! a caller may retry after the inputs grow.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::path::{Path, PathBuf};

use crate::base_db::{
    DEFAULT_DIR_ENTRY_LIMIT, DirAnswer, DirListing, FsLoaderIo, InputError, InputView, LoaderIo,
    path_key,
};

/// Deterministic cache: each directory is read at most once; entries are
/// sorted by file name.
#[derive(Debug, Clone, Default)]
pub struct DirCache {
    entries: HashMap<PathBuf, DirListing>,
}

impl DirCache {
    pub fn new() -> DirCache {
        DirCache::default()
    }

    /// Return the cached contents of `root`, listing it through the
    /// production filesystem provider only on a miss.
    ///
    /// The cache is consulted first: a directory that was listed once is
    /// answered from the memo even if it has since disappeared, which is what
    /// "Deterministic cache: each directory is read at most once" promises.
    ///
    /// Kept for the loader boundary and for callers that still resolve against
    /// the real filesystem; query code passes the snapshot's inputs to
    /// [`read_from`](Self::read_from) instead.
    pub fn read(&mut self, root: &Path) -> Result<&DirListing, InputError> {
        match self.entries.entry(path_key(root)) {
            Entry::Occupied(entry) => Ok(entry.into_mut()),
            Entry::Vacant(entry) => {
                let listing = FsLoaderIo.read_dir(root, DEFAULT_DIR_ENTRY_LIMIT)?;
                Ok(entry.insert(listing))
            }
        }
    }

    /// Return the contents of `root` according to `view`, memoized.
    ///
    /// The key is the absolute spelling of `root` ([`path_key`], which needs no
    /// IO and resolves no symlinks), so relative and absolute spellings of the
    /// same directory share one entry. `None` means the view does not know the
    /// directory (missing, unreadable, or not loaded yet); the miss is not
    /// cached, so a later call with richer inputs can answer.
    pub fn read_from(&mut self, view: &dyn InputView, root: &Path) -> Option<&DirListing> {
        let key = path_key(root);
        if self.entries.contains_key(&key) {
            return self.entries.get(&key);
        }
        let listing = view.dir(root)?;
        Some(self.insert(root, listing))
    }

    /// [`read_from`](Self::read_from) with the view's answer kept whole: a
    /// directory the view could not read ([`DirAnswer::Unavailable`]) is
    /// passed through instead of collapsing into "not there". Only listings
    /// are memoized; a "missing" or "unavailable" answer is not cached, so a
    /// later call with richer inputs can answer.
    pub fn read_answer(&mut self, view: &dyn InputView, root: &Path) -> DirAnswer {
        let key = path_key(root);
        if let Some(listing) = self.entries.get(&key) {
            return DirAnswer::Listed(listing.clone());
        }
        match view.answer_dir(root) {
            DirAnswer::Listed(listing) => {
                self.entries.insert(key, listing.clone());
                DirAnswer::Listed(listing)
            }
            answer => answer,
        }
    }

    /// The cached contents of `root`, without touching any provider.
    pub fn get(&self, root: &Path) -> Option<&DirListing> {
        self.entries.get(&path_key(root))
    }

    fn insert(&mut self, root: &Path, listing: DirListing) -> &DirListing {
        self.entries.entry(path_key(root)).or_insert(listing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_db::{Inputs, MemLoaderIo};

    #[test]
    fn memoizes_a_view_listing_and_never_re_reads_it() {
        let mut inputs = Inputs::new();
        inputs.set_dir(
            Path::new("/p/src"),
            DirListing::new(vec![PathBuf::from("/p/src/a.ets")], Vec::new(), Vec::new()),
        );
        let mut cache = DirCache::new();
        assert!(cache.get(Path::new("/p/src")).is_none());
        let first = cache
            .read_from(&inputs, Path::new("/p/src"))
            .expect("listing")
            .files
            .clone();
        inputs.set_dir(
            Path::new("/p/src"),
            DirListing::new(
                vec![
                    PathBuf::from("/p/src/a.ets"),
                    PathBuf::from("/p/src/late.ets"),
                ],
                Vec::new(),
                Vec::new(),
            ),
        );
        let second = cache
            .read_from(&inputs, Path::new("/p/src"))
            .expect("cached")
            .files
            .clone();
        assert_eq!(first, second, "a cached listing never changes");
    }

    #[test]
    fn a_miss_is_not_cached_so_a_richer_view_can_answer_later() {
        let mut cache = DirCache::new();
        let empty = Inputs::new();
        assert!(cache.read_from(&empty, Path::new("/p/src")).is_none());
        assert!(cache.get(Path::new("/p/src")).is_none());

        let mut loaded = Inputs::new();
        loaded.set_dir(Path::new("/p/src"), DirListing::default());
        assert!(
            cache.read_from(&loaded, Path::new("/p/src")).is_some(),
            "the retry after the inputs grew succeeds"
        );
    }

    #[test]
    fn the_loader_boundary_reader_reports_missing_directories() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("a.ets"), "a").expect("write");
        let mut cache = DirCache::new();
        assert!(cache.read(dir.path()).expect("read").has_file("a.ets"));
        assert!(cache.read(&dir.path().join("nope")).is_err());
        assert!(cache.get(&dir.path().join("nope")).is_none());
    }

    #[test]
    fn a_directory_read_through_a_memory_provider_matches_the_view() {
        let io = MemLoaderIo::new();
        io.add_file("/p/src/a.ets", "a");
        let mut inputs = Inputs::new();
        inputs.set_dir(
            Path::new("/p/src"),
            io.read_dir(Path::new("/p/src"), DEFAULT_DIR_ENTRY_LIMIT)
                .expect("fixture listing"),
        );
        let mut cache = DirCache::new();
        assert_eq!(
            cache
                .read_from(&inputs, Path::new("/p/src"))
                .expect("listing")
                .files,
            vec![PathBuf::from("/p/src/a.ets")]
        );
    }
}
