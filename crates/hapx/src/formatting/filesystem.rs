// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! The injected filesystem used by plan discovery.
//!
//! The trait is deliberately read-only: a plan cannot create, modify or delete
//! a file even by accident, so "no writes and no temporary files during
//! discovery" is a property of the type system rather than a convention. Tests
//! substitute a recording or in-memory implementation; production uses
//! [`SystemPlanFileSystem`].
//!
//! Every read is bounded. [`PlanFileSystem::read_to_string`] must refuse a file
//! larger than the given limit instead of returning it, so the traversal's read
//! budget also bounds memory.

use std::{
    ffi::OsString,
    fmt, fs, io,
    io::Read,
    path::{Path, PathBuf},
};

/// What a directory entry or path is, without following a symlink.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlanFileType {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// A symbolic link. Never followed by discovery.
    Symlink,
    /// A socket, FIFO, device or other non-document entry.
    Other,
}

/// The metadata discovery needs from a path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlanMetadata {
    /// The path's type as reported by `symlink_metadata`.
    pub file_type: PlanFileType,
}

/// One entry returned by [`PlanFileSystem::read_dir`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlanDirEntry {
    /// The entry's file name, without its parent.
    pub name: OsString,
    /// The entry's type, without following a symlink.
    pub file_type: PlanFileType,
}

/// A bounded read failure.
#[derive(Debug)]
pub(crate) enum ReadError {
    /// The file could not be read.
    Io(io::Error),
    /// The file is larger than the caller's remaining read budget.
    TooLarge,
}

impl fmt::Display for ReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(formatter, "{error}"),
            Self::TooLarge => write!(formatter, "read budget exceeded"),
        }
    }
}

impl std::error::Error for ReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::TooLarge => None,
        }
    }
}

/// The read-only filesystem operations formatting discovery needs.
pub(crate) trait PlanFileSystem {
    /// Metadata for `path`, never following a final symlink.
    fn metadata(&self, path: &Path) -> io::Result<PlanMetadata>;

    /// Entries in `path`, in whatever order the platform returns them.
    ///
    /// Discovery sorts them before use; the trait does not require order.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PlanDirEntry>>;

    /// Read a UTF-8 text file of at most `max_bytes` bytes.
    ///
    /// An implementation must return [`ReadError::TooLarge`] when the file is
    /// longer than `max_bytes`; it must not read the whole file first.
    fn read_to_string(&self, path: &Path, max_bytes: u64) -> Result<String, ReadError>;

    /// Resolve `.`/`..` and symlinks to a canonical absolute path.
    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;
}

/// The production filesystem.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SystemPlanFileSystem;

impl PlanFileSystem for SystemPlanFileSystem {
    fn metadata(&self, path: &Path) -> io::Result<PlanMetadata> {
        Ok(PlanMetadata {
            file_type: file_type(fs::symlink_metadata(path)?.file_type()),
        })
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<PlanDirEntry>> {
        fs::read_dir(path)?
            .map(|entry| {
                let entry = entry?;
                Ok(PlanDirEntry {
                    name: entry.file_name(),
                    file_type: file_type(entry.file_type()?),
                })
            })
            .collect()
    }

    fn read_to_string(&self, path: &Path, max_bytes: u64) -> Result<String, ReadError> {
        let file = fs::File::open(path).map_err(ReadError::Io)?;
        // Read one byte past the limit so an over-budget file is detected
        // without trusting its metadata.
        let mut bytes = Vec::new();
        file.take(max_bytes.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(ReadError::Io)?;
        if bytes.len() as u64 > max_bytes {
            return Err(ReadError::TooLarge);
        }
        String::from_utf8(bytes)
            .map_err(|error| ReadError::Io(io::Error::new(io::ErrorKind::InvalidData, error)))
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        fs::canonicalize(path)
    }
}

fn file_type(file_type: fs::FileType) -> PlanFileType {
    if file_type.is_file() {
        PlanFileType::File
    } else if file_type.is_dir() {
        PlanFileType::Directory
    } else if file_type.is_symlink() {
        PlanFileType::Symlink
    } else {
        PlanFileType::Other
    }
}
