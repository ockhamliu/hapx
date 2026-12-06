//! Structural guards for the shared configuration-language boundary.
//!
//! The crate exists so the language server and the CLI/formatter use exactly
//! one JSON/JSON5/JSONC lexer and parser, with no return edge into the LSP and
//! no filesystem/network in the syntax or layout code. These guards pin the
//! facts a `cargo check` would otherwise let drift:
//!
//! 1. the runtime dependency set is the guarded literal;
//! 2. the grammar and layout sources contain no IO, no process/network and no
//!    value-serialisation round trip (`serde_json::to_*`, `json!`);
//! 3. the language server depends on this crate and no longer owns a second
//!    `config_lang/syntax.rs`;
//! 4. the parser has exactly one owner in the workspace.

use std::fs;
use std::path::{Path, PathBuf};

const DEPENDENCIES: &[&str] = &[
    "hapx-format",
    "json5",
    "serde_json",
    "text-size",
    "unicode-ident",
];

const IO_OR_VALUE_ROUND_TRIP: &[&str] = &[
    "std::fs",
    "std::process",
    "std::net",
    "std::env",
    "read_to_string",
    "serde_json::to_string",
    "serde_json::to_vec",
    "serde_json::to_value",
    "json!(",
];

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

/// Source files below `src/`, recursively, in a stable order.
fn sources(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        let mut entries = fs::read_dir(&directory)
            .unwrap_or_else(|error| panic!("read {}: {error}", directory.display()))
            .map(|entry| entry.expect("directory entry").path())
            .collect::<Vec<_>>();
        entries.sort();
        for path in entries {
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// The dependency keys of one manifest section, in manifest order.
fn section_names(manifest: &str, section: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut inside = false;
    for line in manifest.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            inside = trimmed == format!("[{section}]");
            continue;
        }
        if !inside || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, _)) = trimmed.split_once('=') else {
            continue;
        };
        names.push(key.trim().to_owned());
    }
    names
}

#[test]
fn the_runtime_dependencies_are_the_guarded_literal() {
    let manifest = read(&crate_root().join("Cargo.toml"));
    assert_eq!(
        section_names(&manifest, "dependencies"),
        DEPENDENCIES,
        "adding or reordering a runtime dependency is an explicit edit of this guard"
    );
}

#[test]
fn the_grammar_and_layout_sources_do_no_io_and_never_serialise_a_value() {
    let root = crate_root();
    let files = sources(&root.join("src"));
    assert!(!files.is_empty());
    for path in files {
        let source = read(&path);
        for forbidden in IO_OR_VALUE_ROUND_TRIP {
            assert!(
                !source.contains(forbidden),
                "{} contains {forbidden:?}; configuration parsing/formatting must stay \
                 IO-free and must never round-trip through serde_json::Value",
                path.display()
            );
        }
    }
}

#[test]
fn the_language_server_consumes_the_shared_parser_instead_of_owning_a_copy() {
    let workspace = crate_root()
        .parent()
        .expect("crates directory")
        .to_path_buf();
    let lsp_manifest = read(&workspace.join("arkts/lsp/Cargo.toml"));
    assert!(
        section_names(&lsp_manifest, "dependencies")
            .iter()
            .any(|name| name == "hapx-config"),
        "the language server must depend on hapx-config"
    );
    assert!(
        !workspace
            .join("arkts/lsp/src/config_lang/syntax.rs")
            .exists(),
        "the language server must not keep a second configuration parser"
    );
    assert!(
        workspace.join("config/src/syntax.rs").is_file(),
        "the shared configuration parser must exist in hapx-config"
    );
}

#[test]
fn the_parser_has_exactly_one_owner_in_the_workspace() {
    let workspace = crate_root()
        .parent()
        .expect("crates directory")
        .to_path_buf();
    let mut owners = Vec::new();
    let mut pending = vec![workspace];
    while let Some(directory) = pending.pop() {
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().is_some_and(|name| name == "target") {
                    continue;
                }
                pending.push(path);
            } else if path.file_name().is_some_and(|name| name == "syntax.rs") {
                let source = read(&path);
                if source.contains("struct Lexer<") && source.contains("impl Cst") {
                    owners.push(path);
                }
            }
        }
    }
    owners.sort();
    assert_eq!(
        owners,
        vec![crate_root().join("src/syntax.rs")],
        "the lossless configuration lexer/parser has exactly one owner"
    );
}
