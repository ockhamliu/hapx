use std::{fs, io::ErrorKind, path::PathBuf};

use anyhow::{Context, Result};

use crate::paths::AppPaths;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResetTarget {
    pub kind: &'static str,
    pub path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResetPlan {
    pub targets: Vec<ResetTarget>,
}

impl ResetPlan {
    pub fn new(paths: &AppPaths, keep_config: bool) -> Self {
        let mut targets = Vec::new();
        if !keep_config {
            targets.extend([
                ResetTarget {
                    kind: "config",
                    path: paths.config_file(),
                },
                ResetTarget {
                    kind: "config schema",
                    path: paths.config.join("config.schema.json"),
                },
            ]);
        }
        targets.extend([
            ResetTarget {
                kind: "toolchains",
                path: paths.data.join("toolchains"),
            },
            ResetTarget {
                kind: "skills",
                path: paths.data.join("skills"),
            },
            ResetTarget {
                kind: "documentation data",
                path: paths.data.join("docs"),
            },
            ResetTarget {
                kind: "logs",
                path: paths.logs(),
            },
            // `state/locks` is deliberately not a reset target. Project locks
            // are advisory file locks, and on Unix a lock is bound to the open
            // file's inode: unlinking a live lock file lets the next command
            // create a fresh inode and take a second exclusive lock while the
            // first command is still running. Empty lock files are
            // harmless leftovers, and `ProjectLock` recreates the directory on
            // demand, so reset leaves them alone instead of guessing whether a
            // holder exists.
            ResetTarget {
                kind: "runtime",
                path: paths.runtime.join("emulator"),
            },
        ]);
        Self { targets }
    }

    pub fn execute(&self) -> Result<usize> {
        let mut removed = 0;
        for target in &self.targets {
            let metadata = match fs::symlink_metadata(&target.path) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!("failed to inspect reset target {}", target.path.display())
                    });
                }
            };
            let result = if metadata.is_dir() && !metadata.file_type().is_symlink() {
                fs::remove_dir_all(&target.path)
            } else {
                fs::remove_file(&target.path)
            };
            result.with_context(|| format!("failed to remove {}", target.path.display()))?;
            removed += 1;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use std::{fs, path::Path};

    use super::*;

    fn fixture(root: &Path) -> AppPaths {
        AppPaths {
            home: Some(root.to_path_buf()),
            config: root.join("config"),
            data: root.join("data"),
            cache: root.join("cache"),
            state: root.join("state"),
            runtime: root.join("runtime"),
        }
    }

    #[test]
    fn reset_plan_names_every_hapx_owned_target() {
        let paths = fixture(Path::new("/tmp/hapx-test"));
        let plan = ResetPlan::new(&paths, false);

        assert_eq!(plan.targets.len(), 7);
        assert_eq!(plan.targets[0].path, paths.config_file());
        assert_eq!(plan.targets[2].path, paths.data.join("toolchains"));
        assert_eq!(plan.targets[6].path, paths.runtime.join("emulator"));
    }

    #[test]
    fn reset_plan_never_targets_the_project_lock_directory() {
        let paths = fixture(Path::new("/tmp/hapx-test"));
        let lock_dir = paths.state.join("locks");

        for keep_config in [false, true] {
            let plan = ResetPlan::new(&paths, keep_config);
            assert!(
                plan.targets.iter().all(|target| target.path != lock_dir),
                "reset must not unlink project locks; it would break their inode-bound exclusivity"
            );
            assert!(plan.targets.iter().all(|target| target.kind != "locks"));
        }
    }

    #[test]
    fn keep_config_excludes_the_config_and_schema() {
        let paths = fixture(Path::new("/tmp/hapx-test"));
        let plan = ResetPlan::new(&paths, true);

        assert_eq!(plan.targets.len(), 5);
        assert!(plan.targets.iter().all(|target| target.kind != "config"));
        assert!(
            plan.targets
                .iter()
                .all(|target| target.kind != "config schema")
        );
    }

    #[test]
    fn execution_removes_owned_children_but_preserves_category_roots() {
        let directory = tempfile::tempdir().unwrap();
        let paths = fixture(directory.path());
        let plan = ResetPlan::new(&paths, false);
        for target in &plan.targets {
            if target.path.extension().is_some() {
                fs::create_dir_all(target.path.parent().unwrap()).unwrap();
                fs::write(&target.path, "managed").unwrap();
            } else {
                fs::create_dir_all(&target.path).unwrap();
                fs::write(target.path.join("managed"), "managed").unwrap();
            }
        }
        fs::write(paths.data.join("unrelated"), "keep").unwrap();
        let lock_dir = paths.state.join("locks");
        fs::create_dir_all(&lock_dir).unwrap();
        fs::write(lock_dir.join("held.lock"), "").unwrap();

        assert_eq!(plan.execute().unwrap(), 7);
        assert!(plan.targets.iter().all(|target| !target.path.exists()));
        assert!(paths.data.is_dir());
        assert!(
            lock_dir.join("held.lock").is_file(),
            "reset must leave project lock files in place"
        );
        assert_eq!(
            fs::read_to_string(paths.data.join("unrelated")).unwrap(),
            "keep"
        );
        assert_eq!(plan.execute().unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn execution_unlinks_managed_links_without_following_them() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let paths = fixture(directory.path());
        fs::create_dir_all(&paths.data).unwrap();
        fs::write(external.path().join("installation"), "keep").unwrap();
        symlink(external.path(), paths.data.join("toolchains")).unwrap();

        let plan = ResetPlan::new(&paths, true);
        assert_eq!(plan.execute().unwrap(), 1);
        assert!(!paths.data.join("toolchains").exists());
        assert_eq!(
            fs::read_to_string(external.path().join("installation")).unwrap(),
            "keep"
        );
    }
}
