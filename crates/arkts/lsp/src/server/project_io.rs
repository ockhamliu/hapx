//! A project enumeration stops at another project's manifest, even before the
//! workspace has loaded that nested context.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::base_db::{DirCursor, DirListing, DirPage, InputError, LoaderIo};
use crate::project::scope::{ProjectProfileKind, classify_project_profile};

#[derive(Debug)]
pub(super) struct ProjectIo {
    inner: Arc<dyn LoaderIo>,
    /// The provider below the shared cache: a boundary probe must not
    /// singleflight behind a project read, because the state owner has to
    /// answer control messages while that read is in flight.
    raw: Arc<dyn LoaderIo>,
    root: PathBuf,
    boundaries: Mutex<BTreeMap<PathBuf, bool>>,
    isolate: bool,
    inputs: Arc<super::private_inputs::Lease>,
}

impl ProjectIo {
    pub(super) fn wrap(
        inner: Arc<dyn LoaderIo>,
        raw: Arc<dyn LoaderIo>,
        root: &Path,
        isolate: bool,
        inputs: Arc<super::private_inputs::Lease>,
    ) -> Arc<dyn LoaderIo> {
        Arc::new(Self {
            inner,
            raw,
            isolate,
            inputs,
            root: root.to_path_buf(),
            boundaries: Mutex::new(BTreeMap::new()),
        })
    }

    fn nested(&self, path: &Path) -> bool {
        if !self.isolate || path == self.root || !path.starts_with(&self.root) {
            return false;
        }
        if let Some(nested) = self
            .boundaries
            .lock()
            .expect("project IO boundaries")
            .get(path)
            .copied()
        {
            return nested;
        }
        let profile = path.join("build-profile.json5");
        // A directory without a manifest is not a boundary, and probing a
        // missing path through the provider would both pollute the load's read
        // set and wait behind an unrelated in-flight read. Only an existing
        // small manifest is classified; contention uses the provider below the
        // shared flight so the state owner never waits on it.
        let own_boundary = match self.inner.file_size(&profile) {
            Some(bytes) if bytes <= 4 * 1024 * 1024 => {
                let text = if self.inner.input_is_reading(&profile) {
                    self.raw.read_text(&profile)
                } else {
                    self.inner.read_text(&profile)
                };
                text.is_ok_and(|text| {
                    !matches!(
                        classify_project_profile(&text, &profile),
                        ProjectProfileKind::ModuleLevel
                    )
                })
            }
            _ => false,
        };
        let nested = own_boundary || path.parent().is_some_and(|parent| self.nested(parent));
        self.boundaries
            .lock()
            .expect("project IO boundaries")
            .insert(path.to_path_buf(), nested);
        nested
    }
}

impl LoaderIo for ProjectIo {
    fn file_version(&self, file: &Path) -> Option<[u8; 32]> {
        self.inner.file_version(file)
    }
    fn file_size(&self, file: &Path) -> Option<u64> {
        self.inner.file_size(file)
    }
    fn canonical_dir(&self, dir: &Path) -> Option<PathBuf> {
        self.inner.canonical_dir(dir)
    }
    fn read_link(&self, path: &Path) -> Option<PathBuf> {
        self.inner.read_link(path)
    }
    fn input_is_reading(&self, file: &Path) -> bool {
        self.inner.input_is_reading(file)
    }
    fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
        if file.parent().is_some_and(|parent| self.nested(parent)) {
            return Err(InputError::not_found(file));
        }
        self.inputs
            .read(self.inner.as_ref(), file)
            .map(|text| text.shared())
    }
    fn read_bytes(&self, file: &Path, limit: usize) -> Result<Arc<[u8]>, InputError> {
        // The same visibility gate as text; a media-preview byte read is not a
        // text generation, so it goes straight to the inner provider (no text
        // cache can hold a PNG).
        if file.parent().is_some_and(|parent| self.nested(parent)) {
            return Err(InputError::not_found(file));
        }
        self.inner.read_bytes(file, limit)
    }
    fn read_file_text(&self, file: &Path) -> Result<crate::text::FileText, InputError> {
        if file.parent().is_some_and(|parent| self.nested(parent)) {
            return Err(InputError::not_found(file));
        }
        self.inputs.read(self.inner.as_ref(), file)
    }
    fn backing_policy(&self) -> Option<&crate::text::BackingPolicy> {
        self.inner.backing_policy()
    }
    fn backing_ledger(&self) -> Option<Arc<crate::text::BackingLedger>> {
        self.inner.backing_ledger()
    }
    fn read_dir_page(
        &self,
        dir: &Path,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        if self.nested(dir) {
            return Ok(DirPage::complete(DirListing::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )));
        }
        self.inner.read_dir_page(dir, limit, after)
    }
    fn read_dir_page_snapshot(
        &self,
        dir: &Path,
        limit: usize,
        budget_bytes: usize,
    ) -> Result<Option<crate::base_db::DirPageSnapshot>, InputError> {
        if self.nested(dir) {
            return Ok(Some(crate::base_db::DirPageSnapshot::Uncached {
                page: DirPage::complete(DirListing::new(Vec::new(), Vec::new(), Vec::new())),
                entries: 0,
            }));
        }
        self.inner.read_dir_page_snapshot(dir, limit, budget_bytes)
    }
    fn read_dir_page_from(
        &self,
        snapshot: &crate::base_db::DirSnapshot,
        limit: usize,
        after: Option<&DirCursor>,
    ) -> Result<DirPage, InputError> {
        if self.nested(snapshot.dir()) {
            return Ok(DirPage::complete(DirListing::new(
                Vec::new(),
                Vec::new(),
                Vec::new(),
            )));
        }
        self.inner.read_dir_page_from(snapshot, limit, after)
    }
}

#[derive(Default)]
pub(super) struct PhysicalInputs {
    logical: std::collections::HashSet<PathBuf>,
    physical: std::collections::HashMap<PathBuf, PathBuf>,
}

impl PhysicalInputs {
    pub(super) fn record(&mut self, io: &dyn LoaderIo, paths: impl IntoIterator<Item = PathBuf>) {
        let paths: std::collections::HashSet<_> = paths.into_iter().collect();
        self.logical.retain(|path| paths.contains(path));
        self.physical.retain(|_, path| paths.contains(path));
        for path in paths {
            if self.logical.insert(path.clone()) {
                let physical = io.canonical_dir(&path).unwrap_or_else(|| path.clone());
                self.physical.entry(physical).or_insert(path);
            }
        }
    }

    pub(super) fn logical(&self, physical: &Path) -> Option<&Path> {
        self.physical.get(physical).map(PathBuf::as_path)
    }
}
