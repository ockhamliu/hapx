// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Helpers for publishing a generated catalog alongside its provenance.
//!
//! A failed or degenerate refresh leaves the previous snapshot in place.
//! The adjacent `provenance.json` records the source root, fetch time, digest,
//! category count and page count.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use crate::DEFAULT_ROOT;
use crate::count_pages;
use crate::model::DocTree;
use crate::validate_catalog;

pub const CATALOG_FILE: &str = "catalog.json";
pub const PROVENANCE_FILE: &str = "provenance.json";

/// Machine-readable provenance recorded next to a refreshed snapshot: which
/// upstream root produced it, when, its content digest and its size.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SnapshotProvenance {
    /// Root index URL the snapshot was fetched from.
    pub source_root: String,
    /// Seconds since the Unix epoch at fetch time.
    pub retrieved_unix: u64,
    /// Lowercase hex SHA-256 of the catalog file bytes.
    pub catalog_sha256: String,
    /// Number of top-level categories.
    pub categories: usize,
    /// Number of page leaves.
    pub pages: usize,
}

/// Fetch the upstream indexes and install a refreshed snapshot.
///
/// The catalog is staged inside `snapshot_dir` and installed only after it
/// validates ([`crate::validate_catalog`]), so a failure — unreachable
/// upstream, corrupt response, empty catalog — keeps the previous snapshot
/// intact. `retrieved_unix` is supplied by the caller to keep this module free
/// of wall-clock reads.
pub fn refresh_snapshot(
    snapshot_dir: &Path,
    root: Option<&str>,
    verbose: bool,
    retrieved_unix: u64,
) -> Result<SnapshotProvenance> {
    refresh_snapshot_with(
        snapshot_dir,
        root,
        verbose,
        retrieved_unix,
        &crate::fetch::fetch_text,
    )
}

/// [`refresh_snapshot`] with the text fetcher injected, so a refresh can run
/// hermetically against recorded fixtures and still exercise the real staging,
/// language selection, validation and paired install.
pub fn refresh_snapshot_with(
    snapshot_dir: &Path,
    root: Option<&str>,
    verbose: bool,
    retrieved_unix: u64,
    fetch: crate::fetch::TextFetcher<'_>,
) -> Result<SnapshotProvenance> {
    let staged = staged_path(snapshot_dir);
    // A previous interrupted run must not decide the outcome of this one.
    let _ = fs::remove_file(&staged);
    let result = crate::sync_with(&staged, root, verbose, fetch);
    let provenance = match result {
        Ok(_) => install_snapshot(&staged, snapshot_dir, root, retrieved_unix),
        Err(error) => Err(error),
    };
    match fs::remove_file(&staged) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("remove {}", staged.display())),
    }
    provenance
}

/// Validate a freshly generated catalog file and install it as the snapshot
/// together with its provenance, as one publish.
///
/// A source that does not parse or is not a usable catalog is rejected before
/// anything is written. Each file reaches its name through a staging file and
/// a rename that preserves the previous content; a failure at either file rolls
/// the pair back in reverse order, so a new catalog is never left next to the
/// provenance record of a different snapshot. A name occupied by
/// content this call cannot read — a directory, a link that fails to open — is
/// refused before anything of this call is placed, and a first install that
/// fails leaves no orphan behind. On success no temporary file survives.
pub fn install_snapshot(
    source_catalog: &Path,
    snapshot_dir: &Path,
    root: Option<&str>,
    retrieved_unix: u64,
) -> Result<SnapshotProvenance> {
    let bytes =
        fs::read(source_catalog).with_context(|| format!("read {}", source_catalog.display()))?;
    let source = std::str::from_utf8(&bytes).context("catalog snapshot is not valid UTF-8")?;
    let doc: DocTree = serde_json::from_str(source)
        .context("freshly generated documentation catalog is invalid")?;
    validate_catalog(&doc).context("freshly generated documentation catalog is unusable")?;
    let pages = doc
        .categories
        .iter()
        .map(|category| count_pages(&category.tree))
        .sum();
    let provenance = SnapshotProvenance {
        source_root: root.unwrap_or(DEFAULT_ROOT).to_owned(),
        retrieved_unix,
        catalog_sha256: format!("{:x}", Sha256::digest(&bytes)),
        categories: doc.categories.len(),
        pages,
    };

    fs::create_dir_all(snapshot_dir)
        .with_context(|| format!("create {}", snapshot_dir.display()))?;
    let provenance_json = format!(
        "{}\n",
        serde_json::to_string(&provenance).context("serialize provenance")?
    );
    publish_pair(
        &snapshot_dir.join(CATALOG_FILE),
        &bytes,
        &snapshot_dir.join(PROVENANCE_FILE),
        provenance_json.as_bytes(),
    )?;
    Ok(provenance)
}

/// What rolling back one published snapshot file owes the directory.
///
/// Decided from what the preserve step read before the overwrite: only a name
/// this call created is removed, everything else is restored byte for byte.
enum Undo {
    /// The name was free before this call, so cleanup removes the file again.
    RemoveCreated(PathBuf),
    /// The name held a previous file, preserved under a temporary sibling
    /// before this call overwrote it; the preserved bytes go back.
    Restore { target: PathBuf, preserved: PathBuf },
}

/// Publish the catalog and its provenance as one pair.
///
/// A failure at either file unwinds the files already placed, in reverse order,
/// and never touches a name this call did not publish.
fn publish_pair(
    catalog: &Path,
    catalog_bytes: &[u8],
    provenance: &Path,
    provenance_bytes: &[u8],
) -> Result<()> {
    let mut undo: Vec<Undo> = Vec::new();
    let outcome = (|| -> Result<()> {
        undo.push(place(catalog, catalog_bytes)?);
        undo.push(place(provenance, provenance_bytes)?);
        Ok(())
    })();
    match outcome {
        Ok(()) => {
            // The preserved copies only insure against a rollback; a
            // published pair leaves no hidden file behind.
            for entry in &undo {
                if let Undo::Restore { preserved, .. } = entry {
                    let _ = fs::remove_file(preserved);
                }
            }
            Ok(())
        }
        Err(error) => {
            for entry in undo.iter().rev() {
                match entry {
                    Undo::RemoveCreated(path) => {
                        let _ = fs::remove_file(path);
                    }
                    Undo::Restore { target, preserved } => {
                        if fs::rename(preserved, target).is_err()
                            && fs::copy(preserved, target).is_err()
                        {
                            // Keep the preserved copy: losing the previous
                            // catalog to a failed rollback would be worse
                            // than leaving one sidecar behind.
                            continue;
                        }
                        let _ = fs::remove_file(preserved);
                    }
                }
            }
            Err(error)
        }
    }
}

/// Stage the new bytes, preserve whatever the name holds, and move it in.
///
/// The preserved copy decides the rollback: a free name is this call's to
/// remove, a previous file is restored, and an unreadable occupant refuses the
/// publish here instead of letting a later step destroy it.
fn place(target: &Path, bytes: &[u8]) -> Result<Undo> {
    let stage = target.with_extension("json.tmp");
    if let Err(error) =
        fs::write(&stage, bytes).with_context(|| format!("write {}", stage.display()))
    {
        let _ = fs::remove_file(&stage);
        return Err(error);
    }
    let preserved = match preserve_previous(target) {
        Ok(previous) => previous,
        Err(error) => {
            let _ = fs::remove_file(&stage);
            return Err(error);
        }
    };
    if let Err(error) =
        fs::rename(&stage, target).with_context(|| format!("install {}", target.display()))
    {
        let _ = fs::remove_file(&stage);
        if let Some(previous) = &preserved {
            let _ = fs::remove_file(previous);
        }
        return Err(error);
    }
    Ok(match preserved {
        Some(previous) => Undo::Restore {
            target: target.to_path_buf(),
            preserved: previous,
        },
        None => Undo::RemoveCreated(target.to_path_buf()),
    })
}

/// Copy what `target` currently holds to a temporary sibling, if anything.
///
/// `Ok(None)` means the name was free, so the rollback owns the file it
/// publishes. `Err` means it holds something this call cannot preserve — a
/// directory, a link that fails to open; publishing over it would destroy
/// content this call never read.
fn preserve_previous(target: &Path) -> Result<Option<PathBuf>> {
    let preserved = target.with_extension("json.previous.tmp");
    match fs::copy(target, &preserved) {
        Ok(_) => Ok(Some(preserved)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            let _ = fs::remove_file(&preserved);
            Err(error).with_context(|| format!("preserve {}", target.display()))
        }
    }
}

fn staged_path(snapshot_dir: &Path) -> std::path::PathBuf {
    snapshot_dir.join("catalog.refresh.tmp")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_catalog() -> String {
        let doc = DocTree {
            url_base: "https://example.test/doc/".to_owned(),
            categories: vec![crate::model::Category {
                slug: "docs-test".to_owned(),
                title: "Test".to_owned(),
                tree: crate::model::Node::Dir {
                    name: "指南".to_owned(),
                    children: vec![
                        crate::model::Node::page("a", "guides/a.md", ""),
                        crate::model::Node::page("b", "guides/b.md", "说明"),
                    ],
                },
            }],
        };
        format!("{}\n", serde_json::to_string(&doc).unwrap())
    }

    fn stage(dir: &Path, content: &str) -> PathBuf {
        let source = dir.join("staged.json");
        fs::write(&source, content).unwrap();
        source
    }

    fn read_provenance(dir: &Path) -> serde_json::Value {
        let text = fs::read_to_string(dir.join(PROVENANCE_FILE)).unwrap();
        serde_json::from_str(&text).unwrap()
    }

    fn snapshot_entries(dir: &Path) -> Vec<String> {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        entries
    }

    #[test]
    fn installs_catalog_and_provenance_together() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = dir.path().join("snapshot");
        let source = stage(dir.path(), &valid_catalog());

        let provenance = install_snapshot(&source, &snapshot, None, 1_700_000_000).unwrap();

        assert_eq!(provenance.categories, 1);
        assert_eq!(provenance.pages, 2);
        assert_eq!(provenance.source_root, DEFAULT_ROOT);
        assert_eq!(provenance.retrieved_unix, 1_700_000_000);
        assert_eq!(provenance.catalog_sha256, {
            let bytes = fs::read(snapshot.join(CATALOG_FILE)).unwrap();
            format!("{:x}", Sha256::digest(&bytes))
        });
        let recorded = read_provenance(&snapshot);
        assert_eq!(recorded["catalog_sha256"], provenance.catalog_sha256);
        assert_eq!(recorded["source_root"], DEFAULT_ROOT);

        // No temporary files survive a successful install.
        assert_eq!(
            snapshot_entries(&snapshot),
            ["catalog.json", "provenance.json"]
        );
    }

    #[test]
    fn refuses_unusable_catalogs_and_keeps_the_previous_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = dir.path().join("snapshot");
        let source = stage(dir.path(), &valid_catalog());
        install_snapshot(&source, &snapshot, None, 1).unwrap();
        let before = fs::read(snapshot.join(CATALOG_FILE)).unwrap();

        for (name, content) in [
            ("empty categories", r#"{"c":[]}"#.to_owned()),
            (
                "no pages",
                r#"{"c":[{"s":"a","t":"A","r":{"n":"d","k":[]}}]}"#.to_owned(),
            ),
            (
                "colliding ids",
                r#"{"c":[{"s":"a","t":"A","r":{"n":"d","k":[{"n":"x","u":"https://e.test/faq.md"},{"n":"y","u":"https://e.test/other/faq.md"}]}}]}"#
                    .to_owned(),
            ),
            ("garbage", "not json at all".to_owned()),
        ] {
            let bad = stage(dir.path(), &content);
            let error = install_snapshot(&bad, &snapshot, None, 2)
                .expect_err("{name} must be refused");
            assert!(!error.to_string().is_empty());
            assert_eq!(fs::read(snapshot.join(CATALOG_FILE)).unwrap(), before, "{name}");
            assert_eq!(read_provenance(&snapshot)["catalog_sha256"], {
                format!("{:x}", Sha256::digest(&before))
            }, "{name}");
            // The rejected attempt left no partial artifacts behind.
            assert!(!snapshot.join("catalog.json.tmp").exists(), "{name}");
            let _ = fs::remove_file(bad);
        }
    }

    #[test]
    fn refresh_overwrites_an_existing_snapshot_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let snapshot = dir.path().join("快照 dir with spaces");
        let first = stage(dir.path(), &valid_catalog());
        install_snapshot(&first, &snapshot, None, 1).unwrap();

        let second_text = valid_catalog().replace("guides/b.md", "guides/c.md");
        let second = dir.path().join("staged2.json");
        fs::write(&second, &second_text).unwrap();
        let provenance =
            install_snapshot(&second, &snapshot, Some("https://example.test/root.txt"), 2).unwrap();

        assert_eq!(provenance.source_root, "https://example.test/root.txt");
        assert_eq!(
            fs::read_to_string(snapshot.join(CATALOG_FILE)).unwrap(),
            second_text
        );
        assert_eq!(
            snapshot_entries(&snapshot),
            ["catalog.json", "provenance.json"]
        );
    }
}
