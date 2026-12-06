use std::{
    collections::hash_map::DefaultHasher,
    fs::{self, File, OpenOptions},
    hash::{Hash, Hasher},
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result};
use fs2::FileExt;

use crate::output::{self, Status};

pub struct ProjectLock {
    _file: File,
}

impl ProjectLock {
    pub fn acquire(project_root: &Path, quiet: bool) -> Result<Self> {
        Self::acquire_in(
            project_root,
            &crate::paths::discover()?.state.join("locks"),
            quiet,
        )
    }

    fn acquire_in(project_root: &Path, lock_dir: &Path, quiet: bool) -> Result<Self> {
        fs::create_dir_all(lock_dir).with_context(|| {
            format!(
                "failed to create the hapx lock directory {}",
                lock_dir.display()
            )
        })?;
        let path = lock_path(project_root, lock_dir);
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("failed to open project lock {}", path.display()))?;

        match file.try_lock_exclusive() {
            Ok(()) => {}
            Err(error) if is_lock_busy(&error) => {
                output::status_unless_quiet(
                    quiet,
                    Status::Waiting,
                    "for another project command to finish",
                );
                file.lock_exclusive().with_context(|| {
                    format!("failed to acquire project lock {}", path.display())
                })?;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("failed to acquire project lock {}", path.display()));
            }
        }

        Ok(Self { _file: file })
    }
}

/// `fs2` reports a Windows lock conflict as the raw `ERROR_LOCK_VIOLATION`
/// instead of `WouldBlock`. Treat both spellings as "busy", so a second
/// command waits for the first instead of failing outright.
fn is_lock_busy(error: &std::io::Error) -> bool {
    if error.kind() == ErrorKind::WouldBlock {
        return true;
    }
    #[cfg(windows)]
    if error.raw_os_error() == Some(33) {
        return true;
    }
    false
}

fn lock_path(project_root: &Path, lock_dir: &Path) -> PathBuf {
    let canonical = project_root
        .canonicalize()
        .unwrap_or_else(|_| project_root.to_path_buf());
    let mut hasher = DefaultHasher::new();
    canonical.hash(&mut hasher);
    lock_dir.join(format!("{:016x}.lock", hasher.finish()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{paths::AppPaths, storage::ResetPlan};

    #[test]
    fn locks_are_stored_outside_the_project_and_are_exclusive() {
        let project = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let lock_dir = state.path().join("locks");
        let path = lock_path(project.path(), &lock_dir);

        let first = ProjectLock::acquire_in(project.path(), &lock_dir, true).unwrap();
        assert!(path.starts_with(state.path()));
        assert!(!path.starts_with(project.path()));

        let second = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        assert!(is_lock_busy(&second.try_lock_exclusive().unwrap_err()));

        drop(first);
        second.try_lock_exclusive().unwrap();
    }

    /// `self reset` must not unlink a live project lock. Unix locks bind
    /// to the inode, so deleting the lock file and recreating the same path
    /// hands a competing command a fresh inode — and a second exclusive lock —
    /// while the first project command is still running.
    #[test]
    fn audit_reset_does_not_break_an_active_project_lock() {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let paths = AppPaths {
            home: Some(home.path().to_path_buf()),
            config: home.path().join("config"),
            data: home.path().join("data"),
            cache: home.path().join("cache"),
            state: home.path().join("state"),
            runtime: home.path().join("runtime"),
        };
        let lock_dir = paths.state.join("locks");
        let first = ProjectLock::acquire_in(project.path(), &lock_dir, true).unwrap();

        ResetPlan::new(&paths, false).execute().unwrap();

        // Reopen the same path exactly like a second project command: recreate
        // the directory, then create/open the lock file at the same path.
        fs::create_dir_all(&lock_dir).unwrap();
        let path = lock_path(project.path(), &lock_dir);
        let second = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let competing = second.try_lock_exclusive();
        assert!(
            competing.is_err(),
            "a second exclusive project lock was acquired while the first is alive"
        );
        assert!(is_lock_busy(&competing.unwrap_err()));

        // Releasing the original command must hand the lock over normally.
        drop(first);
        second.try_lock_exclusive().unwrap();
    }

    #[test]
    fn different_projects_use_different_locks() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();

        assert_ne!(
            lock_path(first.path(), state.path()),
            lock_path(second.path(), state.path())
        );
    }
}
