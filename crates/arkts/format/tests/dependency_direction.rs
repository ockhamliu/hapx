//! Structural guard for the formatter's dependency direction.
//!
//! `arkts-format` exists so the CLI and the language server share
//! one protocol- and IO-free source formatter. That only holds while the
//! crate's production dependency set is exactly `arkts-syntax` +
//! `hapx-format`: if it ever gains the language server, the CLI, the project
//! model, LSP protocol types or a filesystem/process adapter, the direction
//! reverses and a `cargo check` would still pass.
//!
//! The guard reads the manifest and sources itself. It does not shell out to
//! `cargo tree` or `cargo metadata`: a test that needs cargo to check cargo
//! fails for the wrong reasons in a sandbox.

use std::fs;
use std::path::{Path, PathBuf};

/// Runtime dependencies, in manifest order.
const DEPENDENCIES: &[&str] = &["arkts-syntax", "hapx-format"];

/// Test-only dependencies. The corpus loader is dev-only and never reaches a
/// production build.
const DEV_DEPENDENCIES: &[&str] = &["hapx-format-test-support"];

/// Crates/features that would reverse or widen the direction.
const FORBIDDEN_CRATES: &[&str] = &[
    "arkts-lsp",
    "arkts_lsp",
    "hapx",
    "hapx-project",
    "hapx_project",
    "hapx-debug",
    "hapx_debug",
    "lsp-types",
    "lsp_types",
    "lsp-server",
    "lsp_server",
    "serde",
    "serde_json",
    "tempfile",
];

/// Source-level tokens. `hapx_format`/`hapx-format` is the allowed document
/// algebra, so the source scan looks for the CLI root (`hapx::`) instead of
/// the bare prefix that would also match it.
const FORBIDDEN_SOURCE: &[&str] = &[
    "arkts_lsp",
    "arkts-lsp",
    "hapx::",
    "hapx_project",
    "hapx-project",
    "hapx_debug",
    "hapx-debug",
    "lsp_types",
    "lsp-types",
    "lsp_server",
    "lsp-server",
    "serde",
    "serde_json",
    "tempfile",
    "std::fs",
    "std::io",
    "std::net",
    "std::process",
    "Path",
    "PathBuf",
    "tokio",
    "async_std",
];

#[test]
fn the_guard_asks_about_the_arkts_format_crate() {
    let root = crate_root();
    assert!(
        root.ends_with(Path::new("crates/arkts/format")),
        "this guard belongs to crates/arkts/format, ran from {root:?}"
    );
}

#[test]
fn runtime_dependencies_are_exactly_syntax_and_the_document_algebra() {
    let manifest = read(&crate_root().join("Cargo.toml"));
    assert_eq!(
        section_names(&manifest, "dependencies"),
        DEPENDENCIES,
        "the runtime dependency set is the guarded literal"
    );
    assert_eq!(
        section_names(&manifest, "dev-dependencies"),
        DEV_DEPENDENCIES,
        "the corpus seam is the only dev dependency"
    );
    assert!(
        section_names(&manifest, "build-dependencies").is_empty(),
        "the formatter needs no build script dependency"
    );

    let declarations = blank_hash_comments(&manifest);
    for forbidden in FORBIDDEN_CRATES {
        assert!(
            !declares_dependency(&declarations, forbidden),
            "the manifest declares `{forbidden}`, reversing the dependency direction"
        );
    }
}

#[test]
fn no_production_source_names_io_protocol_or_a_path() {
    let sources = rust_sources(&crate_root().join("src"));
    assert!(!sources.is_empty(), "the scan must see production sources");
    let mut violations = Vec::new();
    for path in sources {
        let relative = path
            .strip_prefix(crate_root())
            .expect("walk starts at the crate root")
            .to_string_lossy()
            .replace('\\', "/");
        let code = blank_comments(&read(&path));
        for token in FORBIDDEN_SOURCE {
            if code.contains(token) {
                violations.push(format!("src/{relative}: `{token}`"));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "the formatter must stay protocol-, server-, path- and IO-free: {violations:?}"
    );
}

#[test]
fn the_crate_has_no_build_script_and_is_a_workspace_member() {
    assert!(
        !crate_root().join("build.rs").exists(),
        "a build script would run arbitrary IO before the formatter exists"
    );
    let workspace = read(&crate_root().join("../../../Cargo.toml"));
    assert!(
        workspace.contains("\"crates/arkts/format\""),
        "the workspace must build this crate as a member"
    );
}

#[test]
fn the_language_server_consumes_the_formatter_through_the_104_edge() {
    let lsp_manifest = read(&crate_root().join("../lsp/Cargo.toml"));
    assert!(
        lsp_manifest.contains("arkts-format = { path = \"../format\" }"),
        "the  formatting handlers must consume arkts-format through this crate's public edge"
    );
    // The edge is one-way: this crate's own runtime dependency guard above
    // still refuses `arkts-lsp`, so the consumer cannot become a dependency.
    let own_manifest = read(&crate_root().join("Cargo.toml"));
    assert!(
        !declares_dependency(&blank_hash_comments(&own_manifest), "arkts-lsp"),
        "arkts-format must never depend back on the language server"
    );
}

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap_or_else(|error| panic!("read {path:?}: {error}"))
}

fn declares_dependency(manifest: &str, name: &str) -> bool {
    section_names(manifest, "dependencies")
        .into_iter()
        .chain(section_names(manifest, "dev-dependencies"))
        .chain(section_names(manifest, "build-dependencies"))
        .any(|candidate| candidate == name)
}

/// The keys of one dependency section, honouring `[dependencies.foo]` tables.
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

fn blank_hash_comments(source: &str) -> String {
    source
        .lines()
        .map(|line| {
            if line.trim_start().starts_with('#') {
                String::new()
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn blank_comments(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let mut chars = source.chars().peekable();
    let mut in_line = false;
    let mut in_block = false;
    while let Some(ch) = chars.next() {
        if in_line {
            if ch == '\n' {
                in_line = false;
                out.push('\n');
            } else {
                out.push(' ');
            }
            continue;
        }
        if in_block {
            if ch == '*' && chars.peek() == Some(&'/') {
                chars.next();
                in_block = false;
                out.push_str("  ");
            } else {
                out.push(if ch == '\n' { '\n' } else { ' ' });
            }
            continue;
        }
        if ch == '/' && chars.peek() == Some(&'/') {
            chars.next();
            in_line = true;
            out.push_str("  ");
        } else if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            in_block = true;
            out.push_str("  ");
        } else {
            out.push(ch);
        }
    }
    out
}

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
