// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Integration tests for publishing a snapshot pair.
//!
//! `install_snapshot` publishes `catalog.json` and `provenance.json` as one
//! release: a failure while publishing either file must leave the previously
//! installed, mutually consistent pair in place. Tests are hermetic and inject
//! the second-file failure with a directory occupying the staging name
//! `provenance.json.tmp`, which cannot be replaced with a file.

use std::{fs, path::Path};

use index::{
    DEFAULT_ROOT,
    snapshot::{CATALOG_FILE, PROVENANCE_FILE, install_snapshot},
};
use sha2::{Digest as _, Sha256};

/// A minimal valid catalog whose serialized bytes end with a newline.
fn catalog_json(page_url: &str) -> String {
    let doc = index::model::DocTree {
        url_base: "https://example.test/doc/".to_owned(),
        categories: vec![index::model::Category {
            slug: "docs-test".to_owned(),
            title: "Test".to_owned(),
            tree: index::model::Node::Dir {
                name: "guides".to_owned(),
                children: vec![index::model::Node::page("a", page_url, "")],
            },
        }],
    };
    format!("{}\n", serde_json::to_string(&doc).unwrap())
}

/// Write a fresh staging file and return its path.
fn stage(dir: &Path, name: &str, content: &str) -> std::path::PathBuf {
    let source = dir.join(name);
    fs::write(&source, content).unwrap();
    source
}

fn read(path: &Path) -> Vec<u8> {
    fs::read(path).expect("the file must be readable")
}

fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// The `catalog_sha256` recorded inside `provenance.json`.
fn recorded_digest(snapshot: &Path) -> String {
    let value: serde_json::Value =
        serde_json::from_slice(&read(&snapshot.join(PROVENANCE_FILE))).unwrap();
    value["catalog_sha256"].as_str().unwrap().to_owned()
}

/// Everything in `dir` except the names the tests themselves created as
/// failure seams; a publish must leave exactly the snapshot pair behind.
fn entries_except(dir: &Path, seams: &[&str]) -> Vec<String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| !seams.contains(&name.as_str()))
        .collect();
    entries.sort();
    entries
}

/// The reproduction: with an old, consistent `catalog.json` /
/// `provenance.json` pair installed, a second-file (provenance) publication
/// failure must keep both old files byte for byte — the catalog must not be
/// replaced while the provenance record still describes the old one.
#[test]
fn second_file_failure_keeps_the_previous_consistent_pair() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = dir.path().join("snapshot");
    let old_text = catalog_json("guides/old.md");
    let old_source = stage(dir.path(), "old.json", &old_text);
    install_snapshot(&old_source, &snapshot, None, 1_000).unwrap();
    let catalog_before = read(&snapshot.join(CATALOG_FILE));
    let provenance_before = read(&snapshot.join(PROVENANCE_FILE));
    assert_eq!(
        sha256(&catalog_before),
        recorded_digest(&snapshot),
        "the fixture pair must be consistent before the failing publish"
    );

    // Fault seam: the provenance staging name is occupied by a directory, so
    // writing the new provenance fails after the catalog was published.
    fs::create_dir(snapshot.join("provenance.json.tmp")).unwrap();

    // The issue's new catalog: the old bytes plus a trailing space — valid
    // JSON, but with a digest that differs from the installed catalog.
    let new_text = format!("{old_text} ");
    let new_source = stage(dir.path(), "new.json", &new_text);
    let error = install_snapshot(&new_source, &snapshot, None, 2_000)
        .expect_err("the provenance publication must fail");
    assert!(
        error.to_string().contains("provenance.json.tmp"),
        "the failure must name the unusable staging file: {error}"
    );

    // The old pair survives unchanged: no mixed snapshot.
    assert_eq!(
        read(&snapshot.join(CATALOG_FILE)),
        catalog_before,
        "a failed provenance publication must not leave the new catalog in place"
    );
    assert_eq!(
        read(&snapshot.join(PROVENANCE_FILE)),
        provenance_before,
        "the provenance record must keep its old bytes"
    );
    assert_eq!(
        sha256(&read(&snapshot.join(CATALOG_FILE))),
        recorded_digest(&snapshot),
        "the rolled-back pair must still describe each other"
    );
    // Nothing of the failed publish survives next to the seam directory.
    assert_eq!(
        entries_except(&snapshot, &["provenance.json.tmp"]),
        [CATALOG_FILE, PROVENANCE_FILE]
    );
}

/// A failure before anything was published (the catalog staging name is
/// unusable) leaves the old pair untouched and creates no artifacts.
#[test]
fn first_file_failure_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = dir.path().join("snapshot");
    let old_source = stage(dir.path(), "old.json", &catalog_json("guides/old.md"));
    install_snapshot(&old_source, &snapshot, None, 1_000).unwrap();
    let catalog_before = read(&snapshot.join(CATALOG_FILE));
    let provenance_before = read(&snapshot.join(PROVENANCE_FILE));

    fs::create_dir(snapshot.join("catalog.json.tmp")).unwrap();
    let new_source = stage(dir.path(), "new.json", &catalog_json("guides/new.md"));
    install_snapshot(&new_source, &snapshot, None, 2_000)
        .expect_err("the catalog publication must fail");

    assert_eq!(read(&snapshot.join(CATALOG_FILE)), catalog_before);
    assert_eq!(read(&snapshot.join(PROVENANCE_FILE)), provenance_before);
    assert_eq!(
        entries_except(&snapshot, &["catalog.json.tmp"]),
        [CATALOG_FILE, PROVENANCE_FILE]
    );
}

/// The very first install failing on the second file must not leave a new
/// catalog orphan: nothing existed before, so nothing of this call may
/// exist after.
#[test]
fn failed_first_install_leaves_no_catalog_orphan() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = dir.path().join("snapshot");
    fs::create_dir(&snapshot).unwrap();
    fs::create_dir(snapshot.join("provenance.json.tmp")).unwrap();

    let source = stage(dir.path(), "new.json", &catalog_json("guides/new.md"));
    install_snapshot(&source, &snapshot, None, 2_000)
        .expect_err("the provenance publication must fail");

    assert!(
        !snapshot.join(CATALOG_FILE).exists(),
        "a failed first install must roll the brand-new catalog back out"
    );
    assert!(!snapshot.join(PROVENANCE_FILE).exists());
    assert!(
        entries_except(&snapshot, &["provenance.json.tmp"]).is_empty(),
        "a rolled-back first install must leave nothing but the seam behind"
    );
}

/// A name occupied by content this call cannot preserve — here the old
/// provenance itself is a directory — is refused, and the catalog published
/// before the refusal is rolled back to exactly the bytes found there.
#[test]
fn unreadable_occupant_refuses_the_publish() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = dir.path().join("snapshot");
    fs::create_dir(&snapshot).unwrap();
    let catalog_path = snapshot.join(CATALOG_FILE);
    fs::write(&catalog_path, b"{\"not\":\"a catalog yet\"}\n").unwrap();
    fs::create_dir(snapshot.join(PROVENANCE_FILE)).unwrap();

    let source = stage(dir.path(), "new.json", &catalog_json("guides/new.md"));
    install_snapshot(&source, &snapshot, None, 2_000)
        .expect_err("an unpreserveable provenance name must refuse the publish");

    assert_eq!(
        read(&catalog_path),
        b"{\"not\":\"a catalog yet\"}\n",
        "refusing the publish must not touch the file that was already there"
    );
    // Only the seam artifacts remain; the failed call staged nothing new.
    assert_eq!(
        entries_except(&snapshot, &[PROVENANCE_FILE]),
        [CATALOG_FILE]
    );
}

/// A provenance name held by a self-referential symlink cannot be opened for
/// preservation and must refuse the publish. Treating "could not read" as
/// "nothing was there" would instead rename straight over the link and
/// publish — deleting an occupant this call never read.
#[test]
#[cfg(unix)]
fn link_loop_occupant_refuses_instead_of_being_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = dir.path().join("snapshot");
    fs::create_dir(&snapshot).unwrap();
    let provenance_path = snapshot.join(PROVENANCE_FILE);
    std::os::unix::fs::symlink(&provenance_path, &provenance_path).unwrap();

    let source = stage(dir.path(), "new.json", &catalog_json("guides/new.md"));
    install_snapshot(&source, &snapshot, None, 2_000)
        .expect_err("an unpreserveable provenance link must refuse the publish");

    assert!(
        !snapshot.join(CATALOG_FILE).exists(),
        "the catalog placed before the refusal must be rolled back"
    );
    let occupant = fs::symlink_metadata(&provenance_path).unwrap();
    assert!(
        occupant.is_symlink(),
        "the occupying link must survive untouched, not be renamed over"
    );
    assert_eq!(entries_except(&snapshot, &[]), [PROVENANCE_FILE]);
}

/// Success path of the pair publish, including a rerun after a rolled-back
/// failure: once the seam is gone, the new pair is published consistently and
/// no temporary artifact survives.
#[test]
fn successful_refresh_publishes_one_consistent_pair() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = dir.path().join("snapshot");
    let old_source = stage(dir.path(), "old.json", &catalog_json("guides/old.md"));
    install_snapshot(&old_source, &snapshot, None, 1_000).unwrap();

    // Fail once, then clear the seam and retry.
    fs::create_dir(snapshot.join("provenance.json.tmp")).unwrap();
    let new_text = catalog_json("guides/new.md");
    let new_source = stage(dir.path(), "new.json", &new_text);
    install_snapshot(
        &new_source,
        &snapshot,
        Some("https://example.test/root.txt"),
        2_000,
    )
    .expect_err("the seam must still fail the first attempt");
    fs::remove_dir(snapshot.join("provenance.json.tmp")).unwrap();

    let provenance = install_snapshot(
        &new_source,
        &snapshot,
        Some("https://example.test/root.txt"),
        2_000,
    )
    .expect("the retry after the seam is gone must publish");

    let catalog_bytes = read(&snapshot.join(CATALOG_FILE));
    assert_eq!(catalog_bytes, new_text.as_bytes());
    assert_eq!(provenance.catalog_sha256, sha256(&catalog_bytes));
    assert_eq!(provenance.source_root, "https://example.test/root.txt");
    let value: serde_json::Value =
        serde_json::from_slice(&read(&snapshot.join(PROVENANCE_FILE))).unwrap();
    assert_eq!(value["catalog_sha256"], provenance.catalog_sha256);
    assert_eq!(value["source_root"], "https://example.test/root.txt");
    assert_ne!(value["source_root"].as_str(), Some(DEFAULT_ROOT));
    assert_eq!(value["retrieved_unix"], 2_000);

    // The rerun replaced its own previous pair and left nothing else behind.
    assert_eq!(
        entries_except(&snapshot, &[]),
        [CATALOG_FILE, PROVENANCE_FILE]
    );
}

/// Rewriting the identical bytes is still a success: the pair is republished,
/// stays consistent, and no sidecar of the preserved old copy survives.
#[test]
fn rewriting_the_same_bytes_keeps_the_directory_clean() {
    let dir = tempfile::tempdir().unwrap();
    let snapshot = dir.path().join("snapshot");
    let text = catalog_json("guides/same.md");
    let first = stage(dir.path(), "a.json", &text);
    install_snapshot(&first, &snapshot, None, 1_000).unwrap();
    let catalog_bytes = read(&snapshot.join(CATALOG_FILE));

    let second = stage(dir.path(), "b.json", &text);
    let provenance = install_snapshot(&second, &snapshot, None, 2_000).unwrap();
    assert_eq!(read(&snapshot.join(CATALOG_FILE)), catalog_bytes);
    assert_eq!(provenance.catalog_sha256, sha256(&catalog_bytes));
    assert_eq!(
        entries_except(&snapshot, &[]),
        [CATALOG_FILE, PROVENANCE_FILE]
    );
}
