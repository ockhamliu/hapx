//! Structural guard for the syntax crate's dependency direction.
//!
//! `arkts-syntax` exists so the language server and the formatter share one
//! lexer and parser without either depending on the other. That only holds
//! while the crate is a **leaf**: if it ever gains a dependency on `arkts-lsp`,
//! `hapx`, the project model, the analysis database, the LSP protocol types,
//! the mmap crate or the formatter's document algebra, the cycle this issue
//! removes comes back — and it would come back silently, because a `cargo
//! check` would still pass.
//!
//! The guard pins two things:
//!
//! 1. the manifest's whole dependency set is `text-size` and `unicode-ident`
//!    (checked section by section, so a `[dev-dependencies]` or
//!    `[build-dependencies]` entry cannot slip past), and the language server
//!    manifest depends on this crate — the direction is consumer → syntax;
//! 2. no production source names a crate that would reverse it, no source
//!    reaches the filesystem or the network, and the crate has no `build.rs`.
//!
//! It reads the files itself instead of shelling out to `cargo metadata`: a
//! test that needs cargo to check cargo would fail for the wrong reasons in a
//! sandboxed CI, and the manifest is the thing whose text is being pinned.

use std::fs;
use std::path::{Path, PathBuf};

/// The crate's whole runtime dependency set, in the order the manifest lists
/// them. Adding a dependency is an explicit edit here as well as there.
const DEPENDENCIES: &[&str] = &["text-size", "unicode-ident"];

/// Crates that would reverse or widen the dependency direction. None of them
/// may ever appear as a dependency key of this crate.
const FORBIDDEN_CRATES: &[&str] = &[
    "arkts-lsp",
    "arkts_lsp",
    "hapx",
    "hapx-format",
    "hapx_format",
    "hapx-project",
    "hapx_project",
    "hapx-debug",
    "hapx_debug",
    "hapx-io",
    "hapx_io",
    "arkts-mmap-text",
    "arkts_mmap_text",
    "lsp-types",
    "lsp_types",
    "lsp-server",
    "lsp_server",
    "serde",
    "serde_json",
    "tempfile",
];

/// Crate-relative root proof: the guard runs from the crate it is about.
#[test]
fn the_guard_asks_about_the_syntax_crate() {
    let root = crate_root();
    assert!(
        root.ends_with(Path::new("crates/arkts/syntax")),
        "this guard belongs to crates/arkts/syntax, ran from {root:?}"
    );
}

#[test]
fn the_manifest_depends_on_the_two_syntax_crates_and_nothing_else() {
    let manifest = read(&crate_root().join("Cargo.toml"));
    let dependencies = dependency_names(&manifest);
    assert_eq!(
        dependencies, DEPENDENCIES,
        "the syntax crate's dependency set is the guarded literal: adding one \
         requires editing this list and justifying the direction"
    );

    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        let declared = section_names(&manifest, section);
        for name in &declared {
            assert!(
                DEPENDENCIES.contains(&name.as_str()),
                "[{section}] may not declare `{name}`: the syntax layer is a leaf"
            );
        }
    }

    // Comments may name the crates this section forbids (the manifest explains
    // why they are absent); only a declaration could form an edge.
    let declarations = blank_hash_comments(&manifest);
    for forbidden in FORBIDDEN_CRATES {
        assert!(
            !declarations.contains(forbidden),
            "the manifest names `{forbidden}`, which reverses or widens the dependency direction"
        );
    }
}

#[test]
fn the_language_server_depends_on_this_crate_not_the_reverse() {
    let lsp_manifest = read(&crate_root().join("../lsp/Cargo.toml"));
    assert!(
        lsp_manifest.contains("arkts-syntax = { path = \"../syntax\" }"),
        "arkts-lsp must depend on arkts-syntax; the reverse edge is what  removes"
    );

    let workspace = read(&crate_root().join("../../../Cargo.toml"));
    assert!(
        workspace.contains("\"crates/arkts/syntax\""),
        "the workspace must build this crate as a member"
    );
}

#[test]
fn no_production_source_names_a_crate_that_would_reverse_the_direction() {
    let sources = rust_sources(&crate_root().join("src"));
    assert!(
        !sources.is_empty(),
        "the scan must see the crate's sources, not an empty walk"
    );
    let mut violations = Vec::new();
    for path in sources {
        let relative = path
            .strip_prefix(crate_root())
            .expect("the walk starts at the crate root")
            .to_string_lossy()
            .replace('\\', "/");
        let code = blank_comments(&read(&path));
        for token in FORBIDDEN_CRATES.iter().copied().chain([
            "std::fs",
            "std::io",
            "std::net",
            "std::process",
        ]) {
            if code.contains(token) {
                violations.push(format!("src/{relative}: `{token}`"));
            }
        }
        assert!(
            !code.contains("extern crate"),
            "src/{relative}: a 2024-edition crate uses paths, not `extern crate`"
        );
    }
    assert!(
        violations.is_empty(),
        "the syntax layer must stay protocol-, server- and IO-free: {violations:?}"
    );
}

#[test]
fn the_crate_has_no_build_script() {
    assert!(
        !crate_root().join("build.rs").exists(),
        "a build script would run arbitrary IO before the syntax layer exists"
    );
}

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("read {path:?}: {error}"))
}

/// Every dependency key in `[dependencies]` and its table form.
fn dependency_names(manifest: &str) -> Vec<String> {
    section_names(manifest, "dependencies")
}

/// The keys of one dependency section, honouring `[name]` tables
/// (`[dependencies.foo]`) that Cargo also accepts.
fn section_names(manifest: &str, section: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut current = String::new();
    for line in manifest.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            current = line.trim_matches(['[', ']']).to_string();
            if let Some(rest) = current.strip_prefix(&format!("{section}.")) {
                names.push(rest.to_string());
            }
            continue;
        }
        if current != section {
            continue;
        }
        let Some((name, _)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if !name.is_empty() {
            names.push(name.to_string());
        }
    }
    names
}

/// Every `.rs` file below `dir`, recursively.
fn rust_sources(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<PathBuf> = fs::read_dir(&dir)
            .unwrap_or_else(|error| panic!("read {dir:?}: {error}"))
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .collect();
        entries.sort();
        for entry in entries {
            if entry.is_dir() {
                stack.push(entry);
            } else if entry.extension().is_some_and(|extension| extension == "rs") {
                out.push(entry);
            }
        }
    }
    out.sort();
    out
}

/// Blank `#` comments in a Cargo manifest so prose cannot fail the scan.
fn blank_hash_comments(source: &str) -> String {
    source
        .lines()
        .map(|line| line.split('#').next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Blank line and block comments so prose cannot fail (or fake) the scan.
fn blank_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut rest = source;
    while let Some(character) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("/*") {
            match after.find("*/") {
                Some(end) => rest = &after[end + 2..],
                None => break,
            }
        } else if let Some(after) = rest.strip_prefix("//") {
            match after.find('\n') {
                Some(end) => {
                    out.push('\n');
                    rest = &after[end + 1..];
                }
                None => break,
            }
        } else {
            out.push(character);
            rest = &rest[character.len_utf8()..];
        }
    }
    out
}
