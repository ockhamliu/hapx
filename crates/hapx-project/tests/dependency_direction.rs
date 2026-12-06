//! Dependency-direction proof for the shared project model.
//!
//! The crate must stay a leaf: no `hapx`, `arkts-lsp`, LSP protocol or analysis
//! database dependency, and no implicit IO in its library sources. Both facts
//! are checked here rather than only in review prose, so a future import fails
//! CI instead of silently re-coupling the consumers.

use std::fs;
use std::path::{Path, PathBuf};

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn source_files(dir: &Path, files: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            source_files(&path, files);
        } else if path.extension().and_then(|extension| extension.to_str()) == Some("rs") {
            files.push(path);
        }
    }
}

#[test]
fn the_manifest_declares_only_parsing_and_digest_primitives() {
    let manifest = fs::read_to_string(manifest_dir().join("Cargo.toml")).unwrap();
    let dependencies = manifest
        .split("[dependencies]")
        .nth(1)
        .expect("a [dependencies] section")
        .split("\n[")
        .next()
        .unwrap();
    let declared: Vec<&str> = dependencies
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split('=').next().map(str::trim))
        .collect();

    // `sha2` is a primitive, not a consumer: the dependency-fact generation and
    // the module-config identity are digests of a canonical fact encoding
    // It drags in no project, analysis or protocol type, which is
    // what the leaf rule in this test actually protects.
    assert_eq!(
        declared,
        ["json5", "sha2", "serde", "serde_json"],
        "the shared model must remain a leaf crate: no hapx/arkts-lsp/LSP/analysis dependency"
    );
    assert!(
        !dependencies.contains("path ="),
        "a path dependency would couple the shared model to a consumer"
    );
}

#[test]
fn the_library_sources_name_no_consumer_or_analysis_database() {
    let mut files = Vec::new();
    source_files(&manifest_dir().join("src"), &mut files);
    assert!(!files.is_empty());

    for file in files {
        let source = fs::read_to_string(&file).unwrap();
        for forbidden in [
            "hapx::",
            "arkts_lsp",
            "lsp_types",
            "lsp_server",
            "base_db",
            "analysis::",
        ] {
            assert!(
                !source.contains(forbidden),
                "{} names `{forbidden}`, which the shared project model must not depend on",
                file.display()
            );
        }
    }
}

#[test]
fn the_library_sources_contain_no_implicit_io() {
    let mut files = Vec::new();
    source_files(&manifest_dir().join("src"), &mut files);

    for file in files {
        let source = fs::read_to_string(&file).unwrap();
        for forbidden in ["std::fs", "File::open", "read_to_string(", "read_dir("] {
            assert!(
                !source.contains(forbidden),
                "{} performs implicit IO (`{forbidden}`); the shared model takes text and \
                 receives observations through an injected predicate",
                file.display()
            );
        }
    }
}
