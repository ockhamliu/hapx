// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The safe write path behind `hapx fmt`.
//!
//! Reading and replacing are separated so the command can parse and validate
//! **every** candidate before the first write. A replacement re-reads the
//! target and refuses a file whose bytes, length, modification time or inode
//! changed after it was planned; only then does it write a same-directory
//! temporary file, preserve the original permission bits, sync it and rename it
//! over the target.
//!
//! The target is never opened for writing through a symbolic link: reads use
//! `O_NOFOLLOW` on Unix and a pre-read `symlink_metadata` check everywhere, the
//! parent directory is re-canonicalized before the temporary file and again
//! before the rename, and a partial failure removes its temporary file. This is
//! one atomic file replacement, not a multi-file transaction.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::SystemTime,
};

use sha2::{Digest, Sha256};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

/// The identity and content digest of one file at read time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DocumentSnapshot {
    len: u64,
    modified: Option<SystemTime>,
    identity: Option<FileIdentity>,
    digest: [u8; 32],
}

impl DocumentSnapshot {
    fn from_metadata_and_bytes(metadata: &fs::Metadata, bytes: &[u8]) -> Self {
        Self {
            len: bytes.len() as u64,
            modified: metadata.modified().ok(),
            identity: identity(metadata),
            digest: Sha256::digest(bytes).into(),
        }
    }
}

/// The bytes read plus what the replacement must find again.
#[derive(Clone, Debug)]
pub(crate) struct DocumentImage {
    pub bytes: Vec<u8>,
    pub snapshot: DocumentSnapshot,
    pub permissions: fs::Permissions,
}

/// A structured replacement failure.
#[derive(Debug)]
pub(crate) enum ReplaceError {
    /// The target is no longer the file that was read and formatted.
    Stale,
    /// The filesystem refused an operation.
    Io(io::Error),
}

impl std::fmt::Display for ReplaceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stale => formatter
                .write_str("file changed after it was read; refusing to overwrite a stale file"),
            Self::Io(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ReplaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Stale => None,
        }
    }
}

impl From<io::Error> for ReplaceError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// The file operations the executor needs.
///
/// The trait exists so the failure and cancellation paths can be driven
/// deterministically by a recording implementation; production uses
/// [`SystemFormatIo`].
pub(crate) trait FormatIo: Sync {
    /// Read one planned document, never through a symbolic link.
    fn read(&self, path: &Path) -> io::Result<DocumentImage>;

    /// Replace `path` only if it is still `expected`.
    fn replace(
        &self,
        path: &Path,
        contents: &[u8],
        expected: &DocumentSnapshot,
    ) -> Result<(), ReplaceError>;
}

/// The production filesystem.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SystemFormatIo;

impl FormatIo for SystemFormatIo {
    fn read(&self, path: &Path) -> io::Result<DocumentImage> {
        read_document(path)
    }

    fn replace(
        &self,
        path: &Path,
        contents: &[u8],
        expected: &DocumentSnapshot,
    ) -> Result<(), ReplaceError> {
        atomic_replace(path, contents, expected, &|from, to| fs::rename(from, to))
    }
}

/// Read one regular file without following a final symbolic link.
pub(crate) fn read_document(path: &Path) -> io::Result<DocumentImage> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            if metadata.file_type().is_symlink() {
                "refusing to follow a symbolic link".to_owned()
            } else {
                "not a regular file".to_owned()
            },
        ));
    }
    let mut file = open_read_no_follow(path)?;
    let opened = file.metadata()?;
    if !opened.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    if bytes.len() as u64 != opened.len() {
        return Err(io::Error::other("file changed while it was being read"));
    }
    let snapshot = DocumentSnapshot::from_metadata_and_bytes(&opened, &bytes);
    Ok(DocumentImage {
        bytes,
        snapshot,
        permissions: opened.permissions(),
    })
}

fn open_read_no_follow(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NOFOLLOW);
    options.open(path)
}

/// Replace a file atomically after verifying it is unchanged.
///
/// `rename` is a parameter so the failure path (a failing rename after the
/// temporary file was written) can be tested without a fake filesystem.
pub(super) fn atomic_replace(
    path: &Path,
    contents: &[u8],
    expected: &DocumentSnapshot,
    rename: &dyn Fn(&Path, &Path) -> io::Result<()>,
) -> Result<(), ReplaceError> {
    let current = read_document(path)?;
    if current.snapshot != *expected {
        return Err(ReplaceError::Stale);
    }
    if current.permissions.readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "file is read-only; refusing to replace it",
        )
        .into());
    }
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no parent"))?;
    let directory = parent.canonicalize()?;
    let file_name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    // Rename inside the canonical parent. If the textual parent was swapped for
    // a symlink after the check below, this still writes the file that was read
    // rather than following the swapped path out of the project.
    let target = directory.join(file_name);

    let mut temporary = TemporaryFile::create(&directory, &target, contents, &current.permissions)?;

    // Narrow the stale window as far as a portable rename allows: check the
    // target and its canonical parent once more immediately before the rename.
    let current = read_document(path)?;
    if current.snapshot != *expected {
        return Err(ReplaceError::Stale);
    }
    if parent.canonicalize()? != directory {
        return Err(io::Error::other(
            "the target directory changed after it was checked; refusing to write",
        )
        .into());
    }
    rename(&temporary.path, &target)?;
    temporary.committed = true;
    Ok(())
}

/// A same-directory temporary file that removes itself unless committed.
struct TemporaryFile {
    path: PathBuf,
    committed: bool,
}

impl TemporaryFile {
    fn create(
        directory: &Path,
        target: &Path,
        contents: &[u8],
        permissions: &fs::Permissions,
    ) -> io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let name = target
            .file_name()
            .map_or_else(|| "document".into(), |name| name.to_string_lossy());
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = directory.join(format!(
            ".{name}.hapx-fmt-{}-{sequence}.tmp",
            std::process::id()
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&path)?;
        let mut temporary = Self {
            path,
            committed: false,
        };
        file.write_all(contents)?;
        file.set_permissions(permissions.clone())?;
        file.sync_all()?;
        temporary.committed = false;
        Ok(temporary)
    }
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(unix)]
type FileIdentity = (u64, u64);

#[cfg(not(unix))]
type FileIdentity = ();

#[cfg(unix)]
fn identity(metadata: &fs::Metadata) -> Option<FileIdentity> {
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn identity(_metadata: &fs::Metadata) -> Option<FileIdentity> {
    None
}
