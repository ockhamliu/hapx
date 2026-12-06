use std::{
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};
use fs2::FileExt;

use crate::assets::{HAPX_SKILL, write_embedded_dir};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkOutcome {
    Created,
    Replaced,
    AlreadyLinked,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyOutcome {
    Created,
    Replaced,
    AlreadyCurrent,
}

pub fn refresh_managed_skill() -> Result<std::path::PathBuf> {
    refresh_managed_skill_at(&crate::paths::discover()?.data.join("skills/hapx"))
}

fn refresh_managed_skill_at(source: &Path) -> Result<PathBuf> {
    let parent = usable_parent(source);
    fs::create_dir_all(parent).with_context(|| {
        format!(
            "failed to create managed skill directory {}",
            parent.display()
        )
    })?;
    let lock_path = parent.join(".hapx.lock");
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("failed to open skill lock {}", lock_path.display()))?;
    FileExt::lock_exclusive(&lock)
        .with_context(|| format!("failed to acquire skill lock {}", lock_path.display()))?;
    refresh_managed_skill_locked(source)
}

fn refresh_managed_skill_locked(source: &Path) -> Result<PathBuf> {
    let existing = metadata_if_exists(source)?;
    if existing
        .as_ref()
        .is_some_and(|metadata| metadata.file_type().is_symlink() || !metadata.is_dir())
    {
        bail!(
            "managed skill source {} must be a directory",
            source.display()
        );
    }

    let staging = unused_sibling_path(source, "staging")?;
    if let Err(error) = write_embedded_dir(&HAPX_SKILL, &staging, &[])
        .with_context(|| format!("failed to stage managed skill at {}", staging.display()))
    {
        remove_path_if_exists(&staging).with_context(|| {
            format!(
                "{error:#}; additionally failed to remove staging directory {}",
                staging.display()
            )
        })?;
        return Err(error);
    }

    if existing.is_some() {
        replace_directory(source, &staging)?;
    } else if let Err(error) = fs::rename(&staging, source) {
        remove_path_if_exists(&staging)?;
        return Err(error)
            .with_context(|| format!("failed to activate managed skill at {}", source.display()));
    }

    source
        .canonicalize()
        .with_context(|| format!("failed to resolve managed skill at {}", source.display()))
}

fn replace_directory(destination: &Path, staged: &Path) -> Result<()> {
    let backup = unused_sibling_path(destination, "backup")?;
    fs::rename(destination, &backup)
        .with_context(|| format!("failed to preserve managed skill {}", destination.display()))?;
    if let Err(error) = fs::rename(staged, destination) {
        fs::rename(&backup, destination).with_context(|| {
            format!(
                "{error}; additionally failed to restore managed skill {} from {}",
                destination.display(),
                backup.display()
            )
        })?;
        remove_path_if_exists(staged)?;
        return Err(error).with_context(|| {
            format!(
                "failed to activate managed skill at {}",
                destination.display()
            )
        });
    }
    remove_path(&backup).with_context(|| {
        format!(
            "managed skill was refreshed, but failed to remove backup {}",
            backup.display()
        )
    })
}

pub fn link_skill(source: &Path, destination: &Path, force: bool) -> Result<LinkOutcome> {
    link_skill_with(source, destination, force, &create_dir_link)
}

pub fn copy_embedded_skill(destination: &Path, force: bool) -> Result<CopyOutcome> {
    let parent = usable_parent(destination);
    fs::create_dir_all(parent).with_context(|| {
        format!(
            "failed to create skill destination directory {}",
            parent.display()
        )
    })?;
    let staging = unused_sibling_path(destination, "staging")?;
    if let Err(error) = write_embedded_dir(&HAPX_SKILL, &staging, &[])
        .with_context(|| format!("failed to stage skill copy at {}", staging.display()))
    {
        remove_path_if_exists(&staging).with_context(|| {
            format!(
                "{error:#}; additionally failed to remove staging directory {}",
                staging.display()
            )
        })?;
        return Err(error);
    }

    let result = activate_skill_copy(&staging, destination, force);
    if let Err(cleanup_error) = remove_path_if_exists(&staging) {
        return match result {
            Ok(_) => Err(cleanup_error).with_context(|| {
                format!(
                    "skill copy completed, but failed to remove staging directory {}",
                    staging.display()
                )
            }),
            Err(error) => Err(cleanup_error).with_context(|| {
                format!(
                    "{error:#}; additionally failed to remove staging directory {}",
                    staging.display()
                )
            }),
        };
    }
    result
}

fn activate_skill_copy(staging: &Path, destination: &Path, force: bool) -> Result<CopyOutcome> {
    let existing = metadata_if_exists(destination)?;
    if existing.as_ref().is_some_and(fs::Metadata::is_dir)
        && directories_equal(staging, destination)?
    {
        return Ok(CopyOutcome::AlreadyCurrent);
    }
    if existing.is_some() && !force {
        bail!(
            "{} already exists and differs from the bundled hapx skill; use --force to replace it",
            destination.display()
        );
    }
    if existing.as_ref().is_some_and(fs::Metadata::is_dir) && !is_hapx_skill_directory(destination)?
    {
        bail!(
            "{} is not a hapx skill directory and will not be replaced",
            destination.display()
        );
    }

    if existing.is_some() {
        replace_directory(destination, staging)?;
        Ok(CopyOutcome::Replaced)
    } else {
        fs::rename(staging, destination).with_context(|| {
            format!("failed to activate skill copy at {}", destination.display())
        })?;
        Ok(CopyOutcome::Created)
    }
}

fn link_skill_with(
    source: &Path,
    destination: &Path,
    force: bool,
    create_link: &dyn Fn(&Path, &Path) -> Result<()>,
) -> Result<LinkOutcome> {
    let source = source
        .canonicalize()
        .with_context(|| format!("skill source {} does not exist", source.display()))?;

    if points_to(destination, &source)? {
        return Ok(LinkOutcome::AlreadyLinked);
    }

    let existing = metadata_if_exists(destination)?;
    if existing.as_ref().is_some_and(fs::Metadata::is_dir)
        && destination
            .canonicalize()
            .with_context(|| format!("failed to resolve destination {}", destination.display()))?
            == source
    {
        bail!(
            "link destination {} is the managed skill source",
            destination.display()
        );
    }

    if existing.is_some() && !force {
        bail!(
            "{} already exists and is not linked to {}; use --force to replace it",
            destination.display(),
            source.display()
        );
    }
    if existing.as_ref().is_some_and(fs::Metadata::is_dir) && !is_hapx_skill_directory(destination)?
    {
        bail!(
            "{} is not a hapx skill directory and will not be replaced",
            destination.display()
        );
    }

    fs::create_dir_all(usable_parent(destination))?;
    let Some(_) = existing else {
        create_link_with_context(&source, destination, create_link)?;
        return Ok(LinkOutcome::Created);
    };

    let backup = unused_sibling_path(destination, "backup")?;
    fs::rename(destination, &backup).with_context(|| {
        format!(
            "failed to preserve existing destination {}",
            destination.display()
        )
    })?;
    if let Err(error) = create_link_with_context(&source, destination, create_link) {
        fs::rename(&backup, destination).with_context(|| {
            format!(
                "{error:#}; additionally failed to restore {} from {}",
                destination.display(),
                backup.display()
            )
        })?;
        return Err(error);
    }
    remove_path(&backup).with_context(|| {
        format!(
            "skill was relinked, but failed to remove backup {}",
            backup.display()
        )
    })?;
    Ok(LinkOutcome::Replaced)
}

fn create_link_with_context(
    source: &Path,
    destination: &Path,
    create_link: &dyn Fn(&Path, &Path) -> Result<()>,
) -> Result<()> {
    create_link(source, destination).with_context(|| {
        format!(
            "failed to link {} to {}",
            destination.display(),
            source.display()
        )
    })
}

fn unused_sibling_path(destination: &Path, purpose: &str) -> Result<PathBuf> {
    let parent = usable_parent(destination);
    let file_name = destination
        .file_name()
        .unwrap_or_else(|| OsStr::new("skill"));
    for attempt in 0..1000 {
        let mut backup_name = OsString::from(".");
        backup_name.push(file_name);
        backup_name.push(format!(".hapx-{purpose}-{}-{attempt}", std::process::id()));
        let backup = parent.join(backup_name);
        if metadata_if_exists(&backup)?.is_none() {
            return Ok(backup);
        }
    }
    bail!(
        "could not allocate a backup path next to {}",
        destination.display()
    )
}

fn usable_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn metadata_if_exists(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

fn is_hapx_skill_directory(path: &Path) -> Result<bool> {
    let skill_path = path.join("SKILL.md");
    let contents = match fs::read_to_string(&skill_path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(error).with_context(|| format!("failed to read {}", skill_path.display()));
        }
    };
    let mut lines = contents.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Ok(false);
    }
    let mut is_hapx = false;
    for line in lines {
        let line = line.trim();
        if line == "---" {
            return Ok(is_hapx);
        }
        if let Some(name) = line.strip_prefix("name:") {
            is_hapx = name.trim().trim_matches(['\'', '"']) == "hapx";
        }
    }
    Ok(false)
}

fn directories_equal(left: &Path, right: &Path) -> Result<bool> {
    let mut left_entries = fs::read_dir(left)
        .with_context(|| format!("failed to read {}", left.display()))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    let mut right_entries = fs::read_dir(right)
        .with_context(|| format!("failed to read {}", right.display()))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<std::io::Result<Vec<_>>>()?;
    left_entries.sort_unstable();
    right_entries.sort_unstable();
    if left_entries != right_entries {
        return Ok(false);
    }

    for name in left_entries {
        let left_entry = left.join(&name);
        let right_entry = right.join(name);
        let left_metadata = fs::symlink_metadata(&left_entry)?;
        let right_metadata = fs::symlink_metadata(&right_entry)?;
        if left_metadata.file_type().is_symlink() || right_metadata.file_type().is_symlink() {
            return Ok(false);
        }
        if left_metadata.is_dir() != right_metadata.is_dir()
            || left_metadata.is_file() != right_metadata.is_file()
        {
            return Ok(false);
        }
        if left_metadata.is_dir() {
            if !directories_equal(&left_entry, &right_entry)? {
                return Ok(false);
            }
        } else if fs::read(&left_entry)? != fs::read(&right_entry)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn remove_path(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_type().is_symlink() {
        remove_link(path)?;
    } else if metadata.is_file() {
        fs::remove_file(path)?;
    } else {
        fs::remove_dir_all(path)?;
    }
    Ok(())
}

/// A Windows directory link is removed with `RemoveDirectory`; `remove_file`
/// reports `ERROR_ACCESS_DENIED` for it. A file link still needs `DeleteFile`,
/// so try that first and fall back only for the directory-link error.
fn remove_link(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => fs::remove_dir(path),
        Err(error) => Err(error),
    }
}

fn remove_path_if_exists(path: &Path) -> Result<()> {
    if metadata_if_exists(path)?.is_some() {
        remove_path(path)?;
    }
    Ok(())
}

fn points_to(link: &Path, expected: &Path) -> Result<bool> {
    let Some(metadata) = metadata_if_exists(link)? else {
        return Ok(false);
    };
    if !metadata.file_type().is_symlink() {
        return Ok(false);
    }
    match link.canonicalize() {
        Ok(target) => Ok(target == expected),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => {
            Err(error).with_context(|| format!("failed to resolve link {}", link.display()))
        }
    }
}

#[cfg(unix)]
fn create_dir_link(target: &Path, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link).map_err(Into::into)
}

#[cfg(windows)]
fn create_dir_link(target: &Path, link: &Path) -> Result<()> {
    std::os::windows::fs::symlink_dir(target, link).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn creates_an_idempotent_directory_link() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let destination = directory.path().join("nested/hapx");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("SKILL.md"), "skill").unwrap();

        assert_eq!(
            link_skill(&source, &destination, false).unwrap(),
            LinkOutcome::Created
        );
        assert_eq!(
            link_skill(&source, &destination, false).unwrap(),
            LinkOutcome::AlreadyLinked
        );
        assert!(
            fs::symlink_metadata(&destination)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(destination.join("SKILL.md")).unwrap(),
            "skill"
        );
    }

    #[test]
    fn copies_the_complete_embedded_skill_idempotently() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("export/hapx");

        assert_eq!(
            copy_embedded_skill(&destination, false).unwrap(),
            CopyOutcome::Created
        );
        assert_eq!(
            copy_embedded_skill(&destination, false).unwrap(),
            CopyOutcome::AlreadyCurrent
        );
        assert!(destination.join("SKILL.md").is_file());
        let reference = "references/docs.md";
        assert_eq!(
            fs::read(destination.join(reference)).unwrap(),
            HAPX_SKILL.get_file(reference).unwrap().contents()
        );
        assert!(
            !fs::symlink_metadata(&destination)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    #[test]
    fn force_refreshes_an_older_copied_skill_and_removes_stale_files() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("hapx");
        fs::create_dir(&destination).unwrap();
        fs::write(
            destination.join("SKILL.md"),
            "---\nname: hapx\ndescription: old\n---\n",
        )
        .unwrap();
        fs::write(destination.join("obsolete.txt"), "old").unwrap();

        assert!(copy_embedded_skill(&destination, false).is_err());
        assert_eq!(
            copy_embedded_skill(&destination, true).unwrap(),
            CopyOutcome::Replaced
        );
        assert!(!destination.join("obsolete.txt").exists());
        assert_ne!(
            fs::read_to_string(destination.join("SKILL.md")).unwrap(),
            "---\nname: hapx\ndescription: old\n---\n"
        );
    }

    #[test]
    fn force_copy_refuses_to_replace_an_unrelated_directory() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("hapx");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("keep"), "user data").unwrap();

        let error = copy_embedded_skill(&destination, true).unwrap_err();

        assert!(error.to_string().contains("not a hapx skill directory"));
        assert_eq!(
            fs::read_to_string(destination.join("keep")).unwrap(),
            "user data"
        );
    }

    #[test]
    fn force_copy_replaces_a_file_destination() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("hapx");
        fs::write(&destination, "old file").unwrap();

        assert!(copy_embedded_skill(&destination, false).is_err());
        assert_eq!(
            copy_embedded_skill(&destination, true).unwrap(),
            CopyOutcome::Replaced
        );
        assert!(destination.join("SKILL.md").is_file());
    }

    #[test]
    fn copied_skill_does_not_depend_on_the_managed_source() {
        let directory = tempfile::tempdir().unwrap();
        let managed = directory.path().join("managed/hapx");
        let destination = directory.path().join("export/hapx");
        refresh_managed_skill_at(&managed).unwrap();

        copy_embedded_skill(&destination, false).unwrap();
        fs::write(managed.join("SKILL.md"), "changed managed source").unwrap();

        assert_ne!(
            fs::read_to_string(destination.join("SKILL.md")).unwrap(),
            "changed managed source"
        );
    }

    #[test]
    fn refreshes_the_embedded_skill_in_a_managed_directory() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("skills/hapx");
        assert_eq!(
            refresh_managed_skill_at(&source).unwrap(),
            source.canonicalize().unwrap()
        );
        assert!(source.join("SKILL.md").is_file());

        fs::write(source.join("SKILL.md"), "changed").unwrap();
        refresh_managed_skill_at(&source).unwrap();
        assert_ne!(
            fs::read_to_string(source.join("SKILL.md")).unwrap(),
            "changed"
        );
    }

    #[test]
    fn refreshing_removes_files_that_are_no_longer_embedded() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("skills/hapx");
        refresh_managed_skill_at(&source).unwrap();
        fs::write(source.join("obsolete.txt"), "old").unwrap();

        refresh_managed_skill_at(&source).unwrap();

        assert!(!source.join("obsolete.txt").exists());
        assert!(source.join("SKILL.md").is_file());
    }

    #[test]
    fn concurrent_refreshes_leave_one_complete_managed_skill() {
        let directory = tempfile::tempdir().unwrap();
        let source = Arc::new(directory.path().join("skills/hapx"));
        let barrier = Arc::new(Barrier::new(6));
        let threads = (0..6)
            .map(|_| {
                let source = Arc::clone(&source);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    refresh_managed_skill_at(&source)
                })
            })
            .collect::<Vec<_>>();

        // Join every refresher before observing the directory: a refresh renames
        // the managed skill aside before activating its replacement, so an
        // observer that read it between those two renames would see it missing.
        let resolved = threads
            .into_iter()
            .map(|thread| thread.join().unwrap().unwrap())
            .collect::<Vec<_>>();
        let expected = source.canonicalize().unwrap();
        assert!(
            resolved.iter().all(|path| path == &expected),
            "{resolved:?} should all resolve to {}",
            expected.display()
        );
        assert!(source.join("SKILL.md").is_file());
        let names = fs::read_dir(source.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        assert!(names.contains(&OsString::from("hapx")));
        assert!(names.contains(&OsString::from(".hapx.lock")));
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn refuses_to_replace_the_managed_source_with_a_link_to_itself() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        fs::create_dir(&source).unwrap();
        let error = link_skill(&source, &source, true).unwrap_err();
        assert!(error.to_string().contains("managed skill source"));
        assert!(source.is_dir());
    }

    #[test]
    fn replacing_an_existing_directory_requires_force() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let destination = directory.path().join("hapx");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(
            destination.join("SKILL.md"),
            "---\nname: hapx\ndescription: old\n---\n",
        )
        .unwrap();
        fs::write(destination.join("keep"), "old").unwrap();

        let error = link_skill(&source, &destination, false).unwrap_err();
        assert!(error.to_string().contains("use --force"));
        assert_eq!(
            link_skill(&source, &destination, true).unwrap(),
            LinkOutcome::Replaced
        );
        assert!(
            fs::symlink_metadata(&destination)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert!(!destination.join("keep").exists());
    }

    #[test]
    fn force_refuses_to_replace_an_unrelated_directory() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let destination = directory.path().join("hapx");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("keep"), "user data").unwrap();

        let error = link_skill(&source, &destination, true).unwrap_err();

        assert!(error.to_string().contains("not a hapx skill directory"));
        assert_eq!(
            fs::read_to_string(destination.join("keep")).unwrap(),
            "user data"
        );
    }

    #[test]
    fn a_failed_relink_restores_the_existing_skill_directory() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let destination = directory.path().join("hapx");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(
            destination.join("SKILL.md"),
            "---\nname: hapx\ndescription: old\n---\n",
        )
        .unwrap();
        fs::write(destination.join("keep"), "old").unwrap();

        let error = link_skill_with(&source, &destination, true, &|_, _| {
            bail!("injected link failure")
        })
        .unwrap_err();

        assert!(format!("{error:#}").contains("injected link failure"));
        assert_eq!(fs::read_to_string(destination.join("keep")).unwrap(), "old");
        assert!(destination.is_dir());
    }

    #[test]
    fn a_failed_managed_skill_activation_restores_the_previous_directory() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("hapx");
        let missing_staging = directory.path().join("missing-staging");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("keep"), "old").unwrap();

        assert!(replace_directory(&destination, &missing_staging).is_err());

        assert_eq!(fs::read_to_string(destination.join("keep")).unwrap(), "old");
    }

    #[test]
    fn malformed_skill_frontmatter_does_not_authorize_directory_replacement() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("SKILL.md"),
            "---\nname: hapx\nmissing closing delimiter\n",
        )
        .unwrap();
        assert!(!is_hapx_skill_directory(directory.path()).unwrap());
    }

    #[test]
    fn replaces_a_dangling_link_with_force() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let destination = directory.path().join("hapx");
        fs::create_dir(&source).unwrap();
        create_dir_link(&directory.path().join("missing"), &destination).unwrap();

        assert!(link_skill(&source, &destination, false).is_err());
        assert_eq!(
            link_skill(&source, &destination, true).unwrap(),
            LinkOutcome::Replaced
        );
        assert_eq!(
            destination.canonicalize().unwrap(),
            source.canonicalize().unwrap()
        );
    }

    #[test]
    fn sibling_paths_do_not_collide_with_an_existing_backup() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("hapx");
        let first = unused_sibling_path(&destination, "backup").unwrap();
        fs::write(&first, "occupied").unwrap();
        assert_ne!(unused_sibling_path(&destination, "backup").unwrap(), first);
    }

    #[test]
    fn inspection_only_treats_not_found_as_an_absent_path() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("file");
        fs::write(&file, "not a directory").unwrap();

        assert!(
            metadata_if_exists(&directory.path().join("missing"))
                .unwrap()
                .is_none()
        );
        let child = metadata_if_exists(&file.join("child"));
        // Windows reports a path through a non-directory as
        // `ERROR_PATH_NOT_FOUND`, which Rust maps to `NotFound`; on Unix the
        // same inspection is `ENOTDIR` and stays an error.
        #[cfg(windows)]
        assert!(child.unwrap().is_none());
        #[cfg(not(windows))]
        assert!(child.is_err());
    }
}
