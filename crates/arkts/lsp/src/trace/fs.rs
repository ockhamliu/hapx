//! The filesystem the trace writer uses.
//!
//! The recorder touches the disk through [`TraceFs`] rather than through
//! `std::fs` directly for one reason: exclusive creation, retention and the
//! disable-on-failure rule are the parts of the recorder that are hardest to
//! get right and least observable, and their failure modes (a directory that
//! cannot be created, a write that fails with a full disk, a name that already
//! exists, a listing that fails halfway through pruning) cannot be produced
//! portably on a real filesystem. The seam lets a hermetic test drive each of
//! them deterministically; production uses [`RealTraceFs`], whose only policy
//! is the permission tightening below.

use std::{
    fs::OpenOptions,
    io::{self, Write},
    path::Path,
};

/// One directory entry, as retention decides on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The file name, without any parent directory.
    pub name: String,
    /// The entry's size in bytes.
    pub len: u64,
    /// Whether the entry is a regular file (never true for a directory or a
    /// symlink).
    pub regular: bool,
    /// Whether the entry is a symbolic link.
    pub symlink: bool,
}

/// The disk operations the trace recorder performs.
pub trait TraceFs: Send + Sync + 'static {
    /// Create `dir` and every missing parent.
    fn create_dir_all(&self, dir: &Path) -> io::Result<()>;
    /// Exclusively create `path` and return a writer for it.
    ///
    /// Fails with [`io::ErrorKind::AlreadyExists`] when any entry — a file, a
    /// directory or a symlink — already occupies the path. The recorder never
    /// opens an existing log for append: a name collision means another
    /// session owns that file, and the answer is a new identity, not a merge.
    fn create_new(&self, path: &Path) -> io::Result<Box<dyn Write + Send>>;
    /// List the direct children of `dir`.
    fn list(&self, dir: &Path) -> io::Result<Vec<Entry>>;
    /// Remove the file at `path`.
    fn remove_file(&self, path: &Path) -> io::Result<()>;
}

/// The production filesystem.
///
/// Directory creation tightens the mode to `0700` and files are created
/// `0600`: a trace contains complete protocol traffic, including file paths
/// and source text a client sent, so it is readable by its owner only. The
/// modes are applied at creation; an existing directory keeps whatever mode it
/// already has.
#[derive(Debug, Default)]
pub struct RealTraceFs;

impl RealTraceFs {
    /// The production filesystem.
    pub fn new() -> RealTraceFs {
        RealTraceFs
    }
}

impl TraceFs for RealTraceFs {
    fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        builder.create(dir)
    }

    fn create_new(&self, path: &Path) -> io::Result<Box<dyn Write + Send>> {
        let mut options = OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let file = options.open(path)?;
        Ok(Box::new(file))
    }

    fn list(&self, dir: &Path) -> io::Result<Vec<Entry>> {
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let metadata = entry.metadata()?;
            entries.push(Entry {
                name: entry.file_name().to_string_lossy().into_owned(),
                len: metadata.len(),
                regular: metadata.is_file(),
                symlink: metadata.file_type().is_symlink(),
            });
        }
        Ok(entries)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::{
        collections::{BTreeMap, BTreeSet},
        path::PathBuf,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicU64, Ordering},
            mpsc,
        },
    };

    use super::*;

    /// The in-memory filesystem the recorder tests write into.
    ///
    /// Every failure mode is switchable: `fail_open` refuses to create a file,
    /// `fail_create_dir` refuses to create the directory, `fail_after` fails a
    /// write once that many bytes are in the file (a portable stand-in for a
    /// full disk), `fail_flush` fails every flush, `always_collide` makes every
    /// exclusive create report `AlreadyExists`, `fail_list` and `fail_remove`
    /// refuse their operation, and `gate` parks the writer inside a write so a
    /// test can overflow the queue while the writer is provably busy.
    pub(crate) struct MemoryFs {
        state: Arc<Mutex<State>>,
        pub(crate) fail_open: AtomicBool,
        pub(crate) fail_create_dir: AtomicBool,
        pub(crate) fail_after: AtomicU64,
        pub(crate) fail_flush: AtomicBool,
        pub(crate) always_collide: AtomicBool,
        pub(crate) fail_list: AtomicBool,
        pub(crate) fail_remove: AtomicBool,
        gate: Mutex<Option<Arc<Gate>>>,
        opens: Mutex<Vec<PathBuf>>,
    }

    impl Default for MemoryFs {
        fn default() -> MemoryFs {
            MemoryFs {
                state: Arc::default(),
                fail_open: AtomicBool::new(false),
                fail_create_dir: AtomicBool::new(false),
                // Every failure mode off: a write fails only when a test asks.
                fail_after: AtomicU64::new(u64::MAX),
                fail_flush: AtomicBool::new(false),
                always_collide: AtomicBool::new(false),
                fail_list: AtomicBool::new(false),
                fail_remove: AtomicBool::new(false),
                gate: Mutex::new(None),
                opens: Mutex::new(Vec::new()),
            }
        }
    }

    #[derive(Default)]
    struct State {
        files: BTreeMap<PathBuf, Vec<u8>>,
        dirs: BTreeSet<PathBuf>,
        symlinks: BTreeSet<PathBuf>,
    }

    /// A one-shot gate: the first write signals `blocked` and waits for
    /// `release`. The senders/receivers are the test's handles on it.
    pub(crate) struct Gate {
        blocked: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }

    impl Gate {
        /// A gate plus the test's two ends of it.
        pub(crate) fn new() -> (Arc<Gate>, mpsc::Receiver<()>, mpsc::Sender<()>) {
            let (blocked_tx, blocked_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            (
                Arc::new(Gate {
                    blocked: blocked_tx,
                    release: Mutex::new(release_rx),
                }),
                blocked_rx,
                release_tx,
            )
        }
    }

    impl MemoryFs {
        /// A fresh filesystem with every failure mode switched off.
        pub(crate) fn new() -> MemoryFs {
            MemoryFs {
                fail_after: AtomicU64::new(u64::MAX),
                ..MemoryFs::default()
            }
        }

        /// Park the writer inside its next write until the returned sender
        /// fires.
        pub(crate) fn gate(&self, gate: Arc<Gate>) {
            *self.gate.lock().unwrap_or_else(|error| error.into_inner()) = Some(gate);
        }

        /// Every file the recorder tried to create, in order.
        pub(crate) fn opens(&self) -> Vec<PathBuf> {
            self.opens
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
        }

        /// The bytes of one file.
        pub(crate) fn bytes(&self, path: &Path) -> Vec<u8> {
            self.state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .files
                .get(path)
                .cloned()
                .unwrap_or_default()
        }

        /// The text of one file.
        pub(crate) fn text(&self, path: &Path) -> String {
            String::from_utf8(self.bytes(path)).expect("trace files are UTF-8")
        }

        /// Every file path currently present.
        pub(crate) fn paths(&self) -> Vec<PathBuf> {
            self.state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .files
                .keys()
                .cloned()
                .collect()
        }

        /// Every directory currently present.
        pub(crate) fn dirs(&self) -> Vec<PathBuf> {
            self.state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .dirs
                .iter()
                .cloned()
                .collect()
        }

        /// Whether any entry (file, directory or symlink) exists at `path`.
        pub(crate) fn present(&self, path: &Path) -> bool {
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.files.contains_key(path)
                || state.dirs.contains(path)
                || state.symlinks.contains(path)
        }

        /// Put a file (or a symlink, or a directory) into the filesystem
        /// without going through the recorder.
        pub(crate) fn plant_file(&self, path: &Path, bytes: &[u8]) {
            self.state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .files
                .insert(path.to_path_buf(), bytes.to_vec());
        }

        /// Plant an entry that is not a regular file.
        pub(crate) fn plant_symlink(&self, path: &Path) {
            self.state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .symlinks
                .insert(path.to_path_buf());
        }

        /// Plant a directory entry.
        pub(crate) fn plant_dir(&self, path: &Path) {
            self.state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .dirs
                .insert(path.to_path_buf());
        }
    }

    impl TraceFs for MemoryFs {
        fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
            if self.fail_create_dir.load(Ordering::SeqCst) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated directory creation failure",
                ));
            }
            self.state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .dirs
                .insert(dir.to_path_buf());
            Ok(())
        }

        fn create_new(&self, path: &Path) -> io::Result<Box<dyn Write + Send>> {
            if self.fail_open.load(Ordering::SeqCst) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated open failure",
                ));
            }
            self.opens
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .push(path.to_path_buf());
            let gate = self
                .gate
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .take();
            let state = Arc::clone(&self.state);
            {
                let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
                let occupied = self.always_collide.load(Ordering::SeqCst)
                    || state.files.contains_key(path)
                    || state.symlinks.contains(path)
                    || state.dirs.contains(path);
                if occupied {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "simulated exclusive-create collision",
                    ));
                }
                state.files.insert(path.to_path_buf(), Vec::new());
            }
            Ok(Box::new(MemoryWriter {
                state,
                path: path.to_path_buf(),
                fail_after: self.fail_after.load(Ordering::SeqCst),
                fail_flush: self.fail_flush.load(Ordering::SeqCst),
                gate,
            }))
        }

        fn list(&self, dir: &Path) -> io::Result<Vec<Entry>> {
            if self.fail_list.load(Ordering::SeqCst) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated listing failure",
                ));
            }
            let state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            let mut entries = Vec::new();
            for (path, bytes) in &state.files {
                if path.parent() == Some(dir) {
                    entries.push(Entry {
                        name: name_of(path),
                        len: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
                        regular: true,
                        symlink: state.symlinks.contains(path),
                    });
                }
            }
            for path in &state.symlinks {
                if path.parent() == Some(dir) && !state.files.contains_key(path) {
                    entries.push(Entry {
                        name: name_of(path),
                        len: 0,
                        regular: false,
                        symlink: true,
                    });
                }
            }
            for path in &state.dirs {
                if path.parent() == Some(dir) {
                    entries.push(Entry {
                        name: name_of(path),
                        len: 0,
                        regular: false,
                        symlink: false,
                    });
                }
            }
            Ok(entries)
        }

        fn remove_file(&self, path: &Path) -> io::Result<()> {
            if self.fail_remove.load(Ordering::SeqCst) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "simulated removal failure",
                ));
            }
            self.state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .files
                .remove(path);
            Ok(())
        }
    }

    fn name_of(path: &Path) -> String {
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// A writer that appends into the in-memory state, optionally parking once
    /// and failing after a byte budget.
    struct MemoryWriter {
        state: Arc<Mutex<State>>,
        path: PathBuf,
        fail_after: u64,
        fail_flush: bool,
        gate: Option<Arc<Gate>>,
    }

    impl Write for MemoryWriter {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            if let Some(gate) = self.gate.take() {
                let _ = gate.blocked.send(());
                let release = gate
                    .release
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let _ = release.recv();
            }
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            let file = state.files.entry(self.path.clone()).or_default();
            if file.len() as u64 >= self.fail_after {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "simulated disk full",
                ));
            }
            file.extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                return Err(io::Error::new(
                    io::ErrorKind::StorageFull,
                    "simulated flush failure",
                ));
            }
            Ok(())
        }
    }
}
