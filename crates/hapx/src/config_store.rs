//! Shared format-preserving, atomic configuration storage.
use std::{
    fs,
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};
use toml_edit::{DocumentMut, Item, TableLike};

pub(crate) const SCHEMA: &str = include_str!("../schemas/config.schema.json");
const DIRECTIVE: &str = "#:schema ./config.schema.json";

/// Follow existing links, but never replace a dangling or inaccessible link.
pub(crate) fn target(path: &Path) -> Result<PathBuf> {
    match fs::canonicalize(path) {
        Ok(target) => Ok(target),
        Err(error) if error.kind() == ErrorKind::NotFound => target_after_missing(path),
        Err(error) => Err(error).with_context(|| format!("cannot resolve {}", path.display())),
    }
}

fn target_after_missing(path: &Path) -> Result<PathBuf> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => bail!(
            "configuration symlink target does not exist: {}",
            path.display()
        ),
        Ok(_) => target_in_parent(path),
        Err(error) if error.kind() == ErrorKind::NotFound => target_in_parent(path),
        Err(error) => Err(error).with_context(|| format!("cannot inspect {}", path.display())),
    }
}

// Resolve the parent so initial creation and replacement use the same lock path.
fn target_in_parent(path: &Path) -> Result<PathBuf> {
    let Some((parent, name)) = path.parent().zip(path.file_name()) else {
        return Ok(path.to_path_buf());
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    match fs::canonicalize(parent) {
        Ok(parent) => Ok(parent.join(name)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(path.to_path_buf()),
        Err(error) => Err(error).with_context(|| format!("cannot resolve {}", parent.display())),
    }
}

/// Keep a stable lock inode beside the target so concurrent read/modify/write
/// operations serialize even when the configuration itself is atomically replaced.
pub(crate) fn with_lock<T>(path: &Path, edit: impl FnOnce() -> Result<T>) -> Result<T> {
    let resolved = target(path)?;
    let parent = resolved
        .parent()
        .context("configuration path has no parent")?;
    fs::create_dir_all(parent)?;
    let mut name = resolved
        .file_name()
        .context("configuration path has no filename")?
        .to_os_string();
    name.push(".hapx-lock");
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(parent.join(name))
        .with_context(|| {
            format!(
                "cannot create a configuration lock next to {}",
                path.display()
            )
        })?;
    fs2::FileExt::lock_exclusive(&lock)
        .with_context(|| format!("cannot lock {}", path.display()))?;
    // Dropping the file releases the lock on success and every error path.
    edit()
}

pub(crate) fn write_atomically(path: &Path, contents: &[u8]) -> Result<()> {
    let target = target(path)?;
    let parent = target
        .parent()
        .context("configuration path has no parent")?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".hapx-config-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .with_context(|| {
            format!(
                "cannot create a temporary configuration next to {}",
                path.display()
            )
        })?;
    temporary.write_all(contents)?;
    if let Ok(metadata) = fs::metadata(&target) {
        temporary
            .as_file()
            .set_permissions(metadata.permissions())?;
    }
    #[cfg(not(windows))]
    temporary
        .persist(&target)
        .map_err(|error| error.error)
        .with_context(|| format!("cannot replace configuration {}", path.display()))?;

    #[cfg(windows)]
    {
        let mut attempts = 0;
        loop {
            match temporary.persist(&target) {
                Ok(_) => break,
                Err(error)
                    if error.error.kind() == ErrorKind::PermissionDenied && attempts < 50 =>
                {
                    // Another command can still have the old file open for the
                    // instant this rename runs; Windows refuses to replace an
                    // open destination. Retry briefly instead of failing the
                    // edit.
                    attempts += 1;
                    temporary = error.file;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(error) => {
                    return Err(error.error).with_context(|| {
                        format!("cannot replace configuration {}", path.display())
                    });
                }
            }
        }
    }

    Ok(())
}

/// Patch only changed semantic keys, retaining the original document's comments.
pub(crate) fn save(path: &Path, value: &toml::Value, user: bool) -> Result<()> {
    let resolved = target(path)?;
    let original = match fs::read_to_string(&resolved) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut document = original
        .parse::<DocumentMut>()
        .with_context(|| format!("cannot parse configuration {}", path.display()))?;
    let before = original.parse::<toml::Value>()?;
    let desired = toml_edit::ser::to_document(value)?;
    merge(document.as_table_mut(), desired.as_table(), &before, value);
    let mut body = document.to_string();
    if user {
        if !body.lines().any(|line| line.trim() == DIRECTIVE) {
            body = format!("{DIRECTIVE}\n{body}");
        }
        write_atomically(
            &resolved
                .parent()
                .context("configuration path has no parent")?
                .join("config.schema.json"),
            SCHEMA.as_bytes(),
        )?;
    }
    write_atomically(&resolved, body.as_bytes())
}

fn merge(
    current: &mut dyn TableLike,
    desired: &dyn TableLike,
    before: &toml::Value,
    after: &toml::Value,
) {
    let obsolete: Vec<_> = current
        .iter()
        .filter(|(key, _)| after.get(*key).is_none())
        .map(|(key, _)| key.to_owned())
        .collect();
    for key in obsolete {
        current.remove(&key);
    }
    for (key, replacement) in desired.iter() {
        if before.get(key) == after.get(key) {
            continue;
        }
        if let (Some(existing), Some(wanted), Some(old), Some(new)) = (
            current.get_mut(key).and_then(Item::as_table_like_mut),
            replacement.as_table_like(),
            before.get(key).filter(|v| v.is_table()),
            after.get(key).filter(|v| v.is_table()),
        ) {
            merge(existing, wanted, old, new);
        } else {
            let mut replacement = replacement.clone();
            if let (Some(old), Some(new)) = (
                current.get(key).and_then(Item::as_value),
                replacement.as_value_mut(),
            ) {
                *new.decor_mut() = old.decor().clone();
            }
            current.insert(key, replacement);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_preserve_inline_comments_and_unrelated_values() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let text = "# header\nother = 'keep' # trailing\nohpm = { registry = 'https://old.example/', extra = 'retain' } # inline\n";
        fs::write(&path, text).unwrap();
        let mut value: toml::Value = text.parse().unwrap();
        value["ohpm"]["registry"] = "https://new.example/".into();
        save(&path, &value, false).unwrap();
        let saved = fs::read_to_string(&path).unwrap();
        for fragment in [
            "# header",
            "other = 'keep' # trailing",
            "# inline",
            "extra = 'retain'",
        ] {
            assert!(saved.contains(fragment), "{saved}");
        }
        assert_eq!(saved.parse::<toml::Value>().unwrap(), value);
    }

    #[test]
    fn invalid_documents_and_schema_failures_leave_configuration_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "broken = [").unwrap();
        let value: toml::Value = "key = 'value'".parse().unwrap();
        assert!(save(&path, &value, false).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "broken = [");
        fs::write(&path, "# original\nkey = 'old'\n").unwrap();
        fs::create_dir(dir.path().join("config.schema.json")).unwrap();
        assert!(save(&path, &value, true).is_err());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# original\nkey = 'old'\n"
        );
        assert!(!fs::read_dir(dir.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
    }

    #[cfg(unix)]
    #[test]
    fn first_write_resolves_the_parent_alias_before_locking() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("actual");
        fs::create_dir(&parent).unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(&parent, &alias).unwrap();

        let path = alias.join("config.toml");
        let first_target = target(&path).unwrap();
        fs::write(parent.join("config.toml"), "").unwrap();

        // The writer created the file after the other writer observed ENOENT.
        assert_eq!(first_target, target_after_missing(&path).unwrap());
        assert_eq!(first_target, target(&path).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn links_and_permissions_survive_and_dangling_links_are_rejected() {
        use std::os::unix::{fs::PermissionsExt, fs::symlink};
        let dir = tempfile::tempdir().unwrap();
        let target_dir = dir.path().join("actual");
        fs::create_dir(&target_dir).unwrap();
        let actual = target_dir.join("config.toml");
        let link = dir.path().join("linked.toml");
        fs::write(&actual, "key = 'old'").unwrap();
        fs::set_permissions(&actual, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&actual, &link).unwrap();
        let value: toml::Value = "schema_version = 1\nkey = 'new'".parse().unwrap();
        save(&link, &value, true).unwrap();
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::metadata(&actual).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(target_dir.join("config.schema.json").is_file());
        let dangling = dir.path().join("dangling.toml");
        symlink(dir.path().join("missing.toml"), &dangling).unwrap();
        assert!(save(&dangling, &value, false).is_err());
        assert!(
            fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
}

#[cfg(test)]
mod concurrency_tests {
    use super::*;

    #[test]
    fn read_modify_write_transactions_preserve_concurrent_updates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let threads: Vec<_> = (0..8)
            .map(|index| {
                let path = path.clone();
                std::thread::spawn(move || {
                    with_lock(&path, || {
                        let mut value = crate::toolchain::read_config(&path)?
                            .unwrap_or_else(|| toml::Value::Table(Default::default()));
                        value
                            .as_table_mut()
                            .unwrap()
                            .insert(format!("key{index}"), toml::Value::Integer(index));
                        save(&path, &value, false)
                    })
                    .unwrap()
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let value = crate::toolchain::read_config(&path).unwrap().unwrap();
        assert_eq!(value.as_table().unwrap().len(), 8);
        assert!(!fs::read_dir(dir.path()).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .ends_with(".tmp")
        }));
    }
}
