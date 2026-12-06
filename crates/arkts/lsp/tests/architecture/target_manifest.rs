//! The manifest is the only source of test-target registration.
//!
//! `crates/arkts/lsp/Cargo.toml` sets `autotests = false` and lists every
//! integration target as an explicit `[[test]] name/path` entry. This target
//! is the guard for that contract:
//!
//! * every registered `path` exists and stays inside `tests/`;
//! * every `tests/**/*.rs` file is registered, except the shared, non-target
//!   includes under `tests/support/` — and each of those must be named by at
//!   least one `#[path = "..."]` in a registered target, so the exemption is a
//!   positive rule (an orphan file there still fails) rather than a blind spot;
//! * target names and paths are unique;
//!
//! The scan is recursive: the responsibility tree nests targets two levels deep
//! (`tests/protocol/configuration/*.rs`), and a scanner that read one directory
//! would miss both the files and the duplicate names they make possible.
//!
//! # What is checked versus what is parsed
//!
//! [`parse_manifest`], [`target_files`] and [`validate`] are pure so the
//! boundary and failure cases — a missing entry, a duplicate name, a path that
//! does not exist — are exercised on synthetic input without editing the real
//! manifest. The test at the bottom runs the same functions on this crate.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

/// The directory shared, non-target includes live under (`tests/support/`).
///
/// A file here is compiled *into* the targets that include it through
/// `#[path = "..."]`, so it cannot be a `[[test]]` of its own. It is therefore
/// exempt from the registration rule — and [`validate_support`] replaces that
/// rule with a positive one: every file here must be included by at least one
/// registered target, and every `#[path]` must resolve to a file below
/// `tests/`.
const SUPPORT_DIR: &str = "tests/support";

/// The crate root (`crates/arkts/lsp`).
fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Resolve a manifest path against the crate root, never against the cwd.
///
/// Cargo resolves a `[[test]] path` relative to the package root, so
/// `tests/...` means `crates/arkts/lsp/tests/...` regardless of where the test
/// binary is started from. An already-absolute path is returned unchanged
/// (`Path::join` replaces the base).
fn resolve(root: &Path, path: &str) -> PathBuf {
    root.join(path)
}

/// One `[[test]]` entry: its target name and its manifest path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    name: String,
    path: String,
}

impl Entry {
    fn new(name: &str, path: &str) -> Entry {
        Entry {
            name: name.to_owned(),
            path: path.to_owned(),
        }
    }
}

/// Every `[[test]]` entry of a manifest, in file order.
///
/// Only `name` and `path` are read; a `[[test]]` block that is missing either
/// is an error naming the block's index, because a registration without a path
/// is exactly the silent drop this guard exists to refuse.
fn parse_manifest(text: &str) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    let mut current: Option<(Option<String>, Option<String>)> = None;
    let mut index = 0usize;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('#') || trimmed.is_empty() {
            continue;
        }
        if trimmed == "[[test]]" {
            flush(&mut entries, current.take(), index)?;
            index += 1;
            current = Some((None, None));
            continue;
        }
        if trimmed.starts_with('[') {
            flush(&mut entries, current.take(), index)?;
            current = None;
            continue;
        }
        let Some((name, path)) = current.as_mut() else {
            continue;
        };
        if let Some(value) = quoted_value(trimmed, "name") {
            *name = Some(value);
        } else if let Some(value) = quoted_value(trimmed, "path") {
            *path = Some(value);
        }
    }
    flush(&mut entries, current.take(), index)?;
    Ok(entries)
}

/// Append `current` when it is complete; `Err` when it is not.
fn flush(
    entries: &mut Vec<Entry>,
    current: Option<(Option<String>, Option<String>)>,
    index: usize,
) -> Result<(), String> {
    let Some((name, path)) = current else {
        return Ok(());
    };
    let name = name.ok_or_else(|| format!("[[test]] entry {index} has no `name`"))?;
    let path = path.ok_or_else(|| format!("[[test]] entry {index} (`{name}`) has no `path`"))?;
    entries.push(Entry::new(&name, &path));
    Ok(())
}

/// The quoted value of `key = "value"`, when `line` is exactly that.
fn quoted_value(line: &str, key: &str) -> Option<String> {
    let rest = line.strip_prefix(key)?.trim_start();
    let rest = rest.strip_prefix('=')?.trim();
    let inner = rest.strip_prefix('"')?.strip_suffix('"')?;
    Some(inner.to_owned())
}

/// Every `tests/**/*.rs` file below `root`, relative to `root`, sorted.
///
/// `tests/support/**` is excluded: those files are included through
/// `#[path = "..."] mod support;` by several targets and are not targets
/// themselves.
fn target_files(root: &Path) -> Result<Vec<String>, String> {
    let tests = root.join("tests");
    if !tests.is_dir() {
        return Err(format!("missing tests directory: {}", tests.display()));
    }
    let mut found = Vec::new();
    let mut stack = vec![tests.clone()];
    while let Some(next) = stack.pop() {
        let entries =
            std::fs::read_dir(&next).map_err(|error| format!("{}: {error}", next.display()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let relative = path
                    .strip_prefix(root)
                    .expect("a path below the crate root")
                    .to_string_lossy()
                    .replace('\\', "/");
                found.push(relative);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Check one manifest against the tree it registers.
///
/// Entry paths are resolved against `root` (the crate root), not the process
/// cwd, so running the binary directly from any directory checks the same
/// files. The errors are all returned, not just the first: a migration that
/// forgot three entries should say three, not make the operator rediscover
/// them one build at a time.
fn validate(root: &Path, entries: &[Entry], files: &[String]) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    let mut names: BTreeMap<&str, usize> = BTreeMap::new();
    let mut paths: BTreeMap<&str, usize> = BTreeMap::new();
    for entry in entries {
        *names.entry(entry.name.as_str()).or_default() += 1;
        *paths.entry(entry.path.as_str()).or_default() += 1;
    }
    for (name, count) in &names {
        if *count > 1 {
            errors.push(format!("target name `{name}` is registered {count} times"));
        }
    }
    for (path, count) in &paths {
        if *count > 1 {
            errors.push(format!("path `{path}` is registered {count} times"));
        }
    }
    let registered: BTreeSet<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
    for entry in entries {
        if !entry.path.starts_with("tests/") {
            errors.push(format!(
                "target `{}` has path `{}`, which is not below tests/",
                entry.name, entry.path
            ));
        }
        let resolved = resolve(root, &entry.path);
        if !resolved.is_file() {
            errors.push(format!(
                "target `{}` names `{}`, which does not exist at {}",
                entry.name,
                entry.path,
                resolved.display()
            ));
        }
    }
    let actual: BTreeSet<&str> = files
        .iter()
        .map(String::as_str)
        .filter(|path| !path.starts_with(SUPPORT_DIR))
        .collect();
    for missing in actual.difference(&registered) {
        errors.push(format!(
            "`{missing}` is a tests file with no [[test]] entry"
        ));
    }
    for stale in registered.difference(&actual) {
        errors.push(format!("`{stale}` is registered but is not a tests file"));
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Every `#[path = "…"]` include below `tests/`, as `(includer, included)`.
///
/// Both sides are `tests/`-relative paths with `/` separators. The include is
/// resolved against the including file's directory, so the two-level
/// `tests/protocol/configuration/*.rs` files can include
/// `../../support/configuration.rs` without a second convention.
fn path_includes(root: &Path, files: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut includes = Vec::new();
    for file in files {
        if file.starts_with(SUPPORT_DIR) {
            continue;
        }
        let path = root.join(file);
        let text = std::fs::read_to_string(&path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let parent = Path::new(file)
            .parent()
            .map(|parent| parent.to_string_lossy().replace('\\', "/"))
            .unwrap_or_default();
        for line in text.lines() {
            let trimmed = line.trim();
            let Some(rest) = trimmed.strip_prefix("#[path") else {
                continue;
            };
            let Some(start) = rest.find('"') else {
                continue;
            };
            let Some(end) = rest[start + 1..].find('"') else {
                continue;
            };
            let raw = &rest[start + 1..start + 1 + end];
            includes.push((file.clone(), normalize(&parent, raw)?));
        }
    }
    includes.sort();
    Ok(includes)
}

/// `include` resolved against `base`, both `tests/`-relative.
///
/// A `..` that would leave `tests/` is an error: an include outside the test
/// tree is not a test include.
fn normalize(base: &str, include: &str) -> Result<String, String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in base.split('/').chain(include.split('/')) {
        match part {
            "" | "." => continue,
            ".." => {
                if parts.pop().is_none() {
                    return Err(format!(
                        "#[path = \"{include}\"] escapes tests/ (from {base})"
                    ));
                }
            }
            other => parts.push(other),
        }
    }
    Ok(parts.join("/"))
}

/// The `tests/support/**` rule: every shared include is included, nothing else.
fn validate_support(
    files: &[String],
    includes: &[(String, String)],
    entries: &[Entry],
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    let known: BTreeSet<&str> = files.iter().map(String::as_str).collect();
    let registered: BTreeSet<&str> = entries.iter().map(|entry| entry.path.as_str()).collect();
    for (includer, included) in includes {
        if !known.contains(included.as_str()) {
            errors.push(format!(
                "`{includer}` includes `{included}`, which does not exist"
            ));
        }
        if registered.contains(included.as_str()) {
            errors.push(format!(
                "`{includer}` includes `{included}`, which is also a registered target"
            ));
        }
    }
    let included: BTreeSet<&str> = includes
        .iter()
        .map(|(_, included)| included.as_str())
        .collect();
    for file in files {
        if file.starts_with(SUPPORT_DIR) && !included.contains(file.as_str()) {
            errors.push(format!(
                "`{file}` is a shared include no target includes; move it under the target that \
                 owns it or delete it"
            ));
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

#[test]
fn the_manifest_registers_every_target_and_nothing_else() {
    let root = crate_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read Cargo.toml");
    assert!(
        manifest.contains("autotests = false"),
        "Cargo.toml must turn auto-discovery off: the manifest is the only registration"
    );
    let entries = parse_manifest(&manifest).expect("the real manifest parses");
    let files = target_files(&root).expect("the tests tree is readable");
    assert!(
        !entries.is_empty(),
        "the manifest must register test targets"
    );
    if let Err(errors) = validate(&root, &entries, &files) {
        panic!(
            "the target manifest is inconsistent:\n{}",
            errors.join("\n")
        );
    }
    let includes = path_includes(&root, &files).expect("the #[path] includes are readable");
    assert!(
        !includes.is_empty(),
        "the shared support includes must be found, or the rule below is vacuous"
    );
    if let Err(errors) = validate_support(&files, &includes, &entries) {
        panic!(
            "the shared include rule is violated:\n{}",
            errors.join("\n")
        );
    }
}

#[test]
fn a_shared_include_no_target_includes_is_refused() {
    let files = vec![
        "tests/syntax/a.rs".to_owned(),
        "tests/support/orphan.rs".to_owned(),
    ];
    let entries = vec![Entry::new("a", "tests/syntax/a.rs")];
    let errors =
        validate_support(&files, &[], &entries).expect_err("an orphaned shared include is refused");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("tests/support/orphan.rs")),
        "{errors:?}"
    );
}

#[test]
fn an_include_that_names_no_file_is_refused() {
    let files = vec![
        "tests/syntax/a.rs".to_owned(),
        "tests/support/configuration.rs".to_owned(),
    ];
    let entries = vec![Entry::new("a", "tests/syntax/a.rs")];
    let includes = vec![(
        "tests/syntax/a.rs".to_owned(),
        "tests/support/gone.rs".to_owned(),
    )];
    let errors = validate_support(&files, &includes, &entries)
        .expect_err("an include of a missing file is refused");
    assert!(
        errors.iter().any(|error| error.contains("does not exist")),
        "{errors:?}"
    );
}

#[test]
fn a_shared_include_named_by_a_target_is_covered() {
    let files = vec![
        "tests/syntax/a.rs".to_owned(),
        "tests/protocol/configuration/b.rs".to_owned(),
        "tests/support/configuration.rs".to_owned(),
    ];
    let entries = vec![
        Entry::new("a", "tests/syntax/a.rs"),
        Entry::new("b", "tests/protocol/configuration/b.rs"),
    ];
    let includes = vec![
        (
            "tests/protocol/configuration/b.rs".to_owned(),
            "tests/support/configuration.rs".to_owned(),
        ),
        (
            "tests/syntax/a.rs".to_owned(),
            "tests/support/configuration.rs".to_owned(),
        ),
    ];
    assert_eq!(validate_support(&files, &includes, &entries), Ok(()));
    assert_eq!(
        normalize(
            "tests/protocol/configuration",
            "../../support/configuration.rs"
        ),
        Ok("tests/support/configuration.rs".to_owned())
    );
    assert!(
        normalize("tests/syntax", "../../../outside.rs").is_err(),
        "an include that leaves tests/ is refused"
    );
}

#[test]
fn a_missing_entry_is_refused() {
    let entries = vec![Entry::new("a", "tests/syntax/a.rs")];
    let files = vec![
        "tests/syntax/a.rs".to_owned(),
        "tests/syntax/b.rs".to_owned(),
    ];
    let errors =
        validate(&crate_root(), &entries, &files).expect_err("the unregistered file is refused");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("tests/syntax/b.rs")),
        "{errors:?}"
    );
}

#[test]
fn a_duplicate_name_or_path_is_refused() {
    let entries = vec![
        Entry::new("same", "tests/syntax/a.rs"),
        Entry::new("same", "tests/features/b.rs"),
    ];
    let files = vec![
        "tests/syntax/a.rs".to_owned(),
        "tests/features/b.rs".to_owned(),
    ];
    let errors =
        validate(&crate_root(), &entries, &files).expect_err("a duplicate name is refused");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("registered 2 times")),
        "{errors:?}"
    );

    let entries = vec![
        Entry::new("a", "tests/syntax/a.rs"),
        Entry::new("b", "tests/syntax/a.rs"),
    ];
    let errors =
        validate(&crate_root(), &entries, &files[..1]).expect_err("a duplicate path is refused");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("is registered 2 times")),
        "{errors:?}"
    );
}

#[test]
fn a_misplaced_or_missing_path_is_refused() {
    let entries = vec![
        Entry::new("outside", "src/lib.rs"),
        Entry::new("gone", "tests/syntax/gone.rs"),
    ];
    let files = Vec::new();
    let root = crate_root();
    let errors = validate(&root, &entries, &files).expect_err("bad paths are refused");
    assert!(
        errors
            .iter()
            .any(|error| error.contains("not below tests/")),
        "{errors:?}"
    );
    assert!(
        errors.iter().any(|error| error.contains("does not exist")),
        "{errors:?}"
    );
    let resolved = resolve(&root, "tests/syntax/gone.rs");
    assert!(
        resolved.is_absolute(),
        "the missing path is resolved against the crate root: {resolved:?}"
    );
    let resolved_display = resolved.to_string_lossy();
    assert!(
        errors
            .iter()
            .any(|error| error.contains(resolved_display.as_ref())),
        "the failure must name the resolved absolute path {resolved:?}: {errors:?}"
    );
}

#[test]
fn a_test_block_without_a_path_is_refused() {
    let manifest = "[[test]]\nname = \"lonely\"\n";
    let error = parse_manifest(manifest).expect_err("a block without a path is refused");
    assert!(error.contains("has no `path`"), "{error}");
}
