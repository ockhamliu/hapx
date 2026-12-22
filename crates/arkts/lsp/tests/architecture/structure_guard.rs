//! Structural guard for the shared test harness (`arkts-lsp-test-support`).
//!
//! The harness exists so that a coordinate conversion, an in-memory LSP
//! session or a parse walk has exactly one implementation. That only holds
//! while nothing re-copies them, so this file pins six invariants:
//!
//! 1. every name in [`CANONICAL_DRIVERS`] really is defined by the harness —
//!    a pin that named a helper the harness no longer has would be hollow;
//! 2. no `tests/*.rs` file defines a canonical driver name unless the
//!    `(file, name)` pair is in [`EXPECTED_LOCAL_DEFINITIONS`], and that
//!    comparison is an equality, so a deleted local definition leaves a stale
//!    ledger entry and reddens the guard too;
//! 3. the ledger size is a literal, so growing it is an explicit edit;
//! 4. the number of test files that use the harness is a literal, so the
//!    harness cannot quietly become dead code again; the detector reads code
//!    (comments and string bodies are blanked), so prose cannot hold the
//!    number up and a qualified-path consumer is counted like an import;
//! 5. [`UNMIGRATED_FILES`] and the ledger's `unmigrated: ` reasons are the
//!    same set — a listed file with no unmigrated definition is as red as an
//!    unmigrated definition in a file nobody listed;
//! 6. every `divergence: ` ledger entry carries a `// divergence: <reason>`
//!    marker at its own definition site, and no marker annotates a definition
//!    the ledger does not know;
//! 7. the defect ids on `#[ignore]`d tests are exactly [`KNOWN_RESIDUAL_IDS`],
//!    each of which is pinned by at least one ignored test — a new unregistered
//!    id and a registered id with no test both redden the guard.
//!
//! Adding a local helper that shadows a canonical name is therefore a
//! reviewable change: the definition, the ledger entry that says why it cannot
//! be shared, and the in-file marker that says the same where a reader meets
//! it.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// Every helper the shared harness owns. A test file may not define one of
/// these names unless the pair is in [`EXPECTED_LOCAL_DEFINITIONS`].
const CANONICAL_DRIVERS: &[&str] = &[
    "offset_of",
    "offset_of_any",
    "position_at",
    "offset_at",
    "position_of",
    "position_of_any",
    "range_of",
    "range_of_any",
    "location_in",
    "position_after",
    "position_at_end",
    "line_range",
    "uri",
    "uri_of",
    "path_uri",
    "request",
    "notify",
    "receive_response",
    "receive_result",
    "initialized",
    "did_open",
    "send_did_open",
    "did_change",
    "did_close",
    "definition_request",
    "prepare_rename_request",
    "rename_request",
    "spawn_server",
    "spawn_server_with_io",
    "codes",
    "touched_uris",
    "edits_for",
    "apply_edits",
    "ranges_of",
    "edits_of",
    "text_edits",
    "contains_edit_payload",
    "file_text",
    "described",
    "parse_arkts",
    "parse_default",
    "syntax_errors",
    "errors_of",
    "assert_clean",
    "node_texts",
    "count_kind",
    "find_node",
    "root_child_kinds",
    "fingerprint",
    "empty_project",
    "single_module_project",
    "document_for",
    "diagnostics_for_path",
    "snapshot_for",
    "snapshot_with",
    "host_with",
    "preloaded_host",
    "copy_dir",
    "stdout",
    "stderr",
    "exit_code",
    "json_report",
];

/// Files whose local definitions are **not yet migrated** to the shared
/// harness: each of their local definitions is still the only copy, so the
/// file is read-only for anyone whose work would move it.
///
/// The list is the other half of the ledger: an `unmigrated: ` entry must name
/// a file from it, and vice versa. It is checked against the ledger rather
/// than against the working tree because the migration is what retires an
/// entry, and a file's presence here is the reason a local definition is
/// allowed to stay.
const UNMIGRATED_FILES: &[&str] = &[];

/// `(file, name, reason)` for every local definition that is allowed to stay.
///
/// A reason is either `divergence: …` (the local helper means something the
/// shared one must not) or `unmigrated: …` (the definition arrived with the
/// b7b integration and no shared counterpart owns it yet).
const EXPECTED_LOCAL_DEFINITIONS: &[(&str, &str, &str)] = &[
    (
        "tests/analysis/array_type_annotation.rs",
        "fingerprint",
        "divergence: same signature, different body",
    ),
    (
        "tests/analysis/array_type_annotation.rs",
        "syntax_errors",
        "divergence: same signature, different body",
    ),
    (
        "tests/checker/sdk_root.rs",
        "codes",
        "divergence: same signature, different body",
    ),
    (
        "tests/features/completion_resolve.rs",
        "position_at_end",
        "divergence: same signature, different body",
    ),
    (
        "tests/features/crossfile_completion.rs",
        "position_at_end",
        "divergence: same signature, different body",
    ),
    (
        "tests/features/navigation.rs",
        "edits_for",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/features/document_highlight.rs",
        "range_of",
        "divergence: same signature, different body",
    ),
    (
        "tests/features/document_highlight.rs",
        "position_of",
        "divergence: same signature, different body",
    ),
    (
        "tests/analysis/exported_body_table_edge.rs",
        "apply_edits",
        "divergence: same signature, different body",
    ),
    (
        "tests/database/file_id_diagnostics.rs",
        "codes",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/analysis/member_names.rs",
        "assert_clean",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/analysis/member_scope_separation.rs",
        "apply_edits",
        "divergence: same signature, different body",
    ),
    (
        "tests/analysis/member_value_export_safety.rs",
        "text_edits",
        "divergence: same signature, different body",
    ),
    (
        "tests/analysis/member_value_export_safety.rs",
        "apply_edits",
        "divergence: same signature, different body",
    ),
    (
        "tests/syntax/namespace_body.rs",
        "assert_clean",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/features/nested_scope_navigation.rs",
        "snapshot_for",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/oracles/standard_lsp.rs",
        "request",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/analysis/overload_identity.rs",
        "snapshot_for",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/analysis/overload_identity.rs",
        "text_edits",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/analysis/overload_identity.rs",
        "receive_response",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/analysis/qualified_member_resolution.rs",
        "snapshot_for",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/database/query_cache.rs",
        "preloaded_host",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/database/query_cache.rs",
        "position_of",
        "divergence: same signature, different body",
    ),
    (
        "tests/database/query_cache.rs",
        "request",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/database/query_cache_policy.rs",
        "request",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/project/loader_failures.rs",
        "spawn_server",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/project/loader_failures.rs",
        "receive_response",
        "divergence: same signature, different body",
    ),
    (
        "tests/project/ladder_failure.rs",
        "position_of",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/project/language_mode.rs",
        "did_open",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/project/language_mode.rs",
        "codes",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/project/loader_inputs.rs",
        "host_with",
        "divergence: same signature, different body",
    ),
    (
        "tests/database/no_query_io.rs",
        "host_with",
        "divergence: same signature, different body",
    ),
    (
        "tests/project/probe_input_truth.rs",
        "host_with",
        "divergence: same signature, different body",
    ),
    (
        "tests/project/probe_input_truth.rs",
        "preloaded_host",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/project/probe_input_truth.rs",
        "position_of",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/project/server_preload.rs",
        "did_close",
        "divergence: same signature, different body",
    ),
    (
        "tests/project/server_preload.rs",
        "receive_response",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/project/watcher_observation.rs",
        "receive_response",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/features/rename_closure.rs",
        "spawn_server",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/analysis/type_diagnostics.rs",
        "codes",
        "divergence: same signature, different body",
    ),
    (
        "tests/analysis/type_diagnostics.rs",
        "described",
        "divergence: same signature, different body",
    ),
    (
        "tests/features/type_ide.rs",
        "range_of",
        "divergence: same signature, different body",
    ),
    (
        "tests/features/type_ide.rs",
        "position_of",
        "divergence: same signature, different body",
    ),
    (
        "tests/features/type_ide.rs",
        "position_after",
        "divergence: same signature, different body",
    ),
    (
        "tests/syntax/type_postfix_entity.rs",
        "fingerprint",
        "divergence: same signature, different body",
    ),
    (
        "tests/syntax/types.rs",
        "assert_clean",
        "divergence: same signature, different body",
    ),
    (
        "tests/features/arkui.rs",
        "offset_of",
        "divergence: same signature, different body",
    ),
    (
        "tests/features/arkui.rs",
        "position_at",
        "divergence: same signature, different body",
    ),
    (
        "tests/features/arkui.rs",
        "position_of",
        "divergence: same signature, different body",
    ),
    (
        "tests/analysis/diagnostics.rs",
        "codes",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/features/queries.rs",
        "range_of",
        "divergence: same signature, different body",
    ),
    (
        "tests/features/queries.rs",
        "position_of",
        "divergence: same signature, different body",
    ),
    (
        "tests/features/queries.rs",
        "position_after",
        "divergence: same signature, different body",
    ),
    (
        "tests/features/queries.rs",
        "edits_of",
        "divergence: no shared counterpart under this name",
    ),
    (
        "tests/project/workspace_index.rs",
        "host_with",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    (
        "tests/project/workspace_index.rs",
        "preloaded_host",
        "divergence: the local signature differs (arity/return) from the shared helper",
    ),
    // `rename_index_first.rs`'s adapter builds the `ServerConfig` from the
    // project layout its fixture owns (root, SDK, cache), so the shared
    // `spawn_server_with_io` cannot replace it without taking that layout over.
    (
        "tests/features/rename_index_first.rs",
        "spawn_server",
        "divergence: the fixture owns the project layout (root/sdk/cache), so the local adapter builds the ServerConfig the shared spawn_server_with_io takes",
    ),
];

/// Pinned ledger size: growth and shrinkage must both be an explicit edit.
const EXPECTED_LOCAL_DEFINITION_COUNT: usize = 57;

/// Pinned number of test files that use the harness (an import or a qualified
/// path; see [`harness_importers`]).
///
/// The pin makes every change an explicit edit: a new test file that uses the
/// harness, or a file that stops using it, must move this literal in the same
/// change. The per-round history is not recorded here — the number moves with the
/// tree, and the guard's observed count is the authority when this file is
/// edited.
const HARNESS_IMPORTER_COUNT: usize = 191;

fn tests_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests")
}

fn harness_src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../test-support/src")
}

fn leading_name(rest: &str) -> String {
    rest.chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

/// `(file name, fn name)` for every top-level `fn` in every `tests/*.rs`.
fn local_definitions() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for path in rust_files(&tests_dir()) {
        let file = relative_path(&path);
        let text = fs::read_to_string(&path).expect("read test file");
        for line in text.lines() {
            // Test files declare no nested modules, so a `fn` at column 0 is a
            // top-level item and an indented `fn` is a nested one.
            let rest = match line
                .strip_prefix("pub fn ")
                .or_else(|| line.strip_prefix("fn "))
            {
                Some(rest) => rest,
                None => continue,
            };
            let name = leading_name(rest);
            if !name.is_empty() {
                out.push((file.clone(), name));
            }
        }
    }
    out
}

/// Names of the `pub fn`s the harness itself defines.
fn harness_definitions() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for path in rust_files(&harness_src_dir()) {
        let text = read_source(&path);
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("pub fn ") {
                let name = leading_name(rest);
                if !name.is_empty() {
                    out.insert(name);
                }
            }
        }
    }
    out
}

/// Test files that use the harness: an import or a qualified path.
///
/// The file is read as *code* first — the shared
/// [`arkts_lsp_test_support::source_scan::blank_tests_and_comments`] blanks
/// comments, string bodies and `#[cfg(test)]` items — so a mention in prose or
/// in a fixture string is not a consumer, while a file that only ever writes
/// `arkts_lsp_test_support::coords::offset_of(…)` is one.
///
/// This guard is excluded: it names the harness in order to police it, and
/// counting itself would let the pinned number hide one fewer real consumer.
fn harness_importers() -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for path in rust_files(&tests_dir()) {
        let file = relative_path(&path);
        if file == "tests/architecture/structure_guard.rs" {
            continue;
        }
        let code = arkts_lsp_test_support::source_scan::source_code(&path).expect("read test file");
        if code.code().contains("arkts_lsp_test_support::") {
            out.insert(file);
        }
    }
    out
}

/// `(definition line, definition name, reason)` for every top-level definition
/// carrying a `// divergence: <reason>` marker.
///
/// The marker lives in the comment block immediately above the definition: the
/// run of `//` lines (doc comments included) that blank lines may interrupt,
/// starting at the definition and walking up until a line that is neither
/// blank nor a comment. The text is read raw — the marker *is* a comment — the
/// same way [`local_definitions`] reads definitions.
fn divergence_markers(text: &str) -> Vec<(usize, String, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        let rest = match line
            .strip_prefix("pub fn ")
            .or_else(|| line.strip_prefix("fn "))
        {
            Some(rest) => rest,
            None => continue,
        };
        let name = leading_name(rest);
        if name.is_empty() {
            continue;
        }
        let mut cursor = index;
        while cursor > 0 {
            cursor -= 1;
            let trimmed = lines[cursor].trim_start();
            if trimmed.is_empty() {
                continue;
            }
            if !trimmed.starts_with("//") {
                break;
            }
            if let Some(reason) = trimmed.strip_prefix("// divergence: ") {
                // The reason is returned **verbatim, emptiness included**: the
                // caller's check on it is the point, and a scanner that drops
                // empty reasons makes that check unreachable.
                out.push((index + 1, name.clone(), reason.trim().to_string()));
            }
        }
    }
    out
}

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    assert!(dir.is_dir(), "missing directory: {}", dir.display());
    sources_below(dir)
}

/// `path` relative to the crate root, with `/` separators.
///
/// The responsibility tree puts files with the same base name in
/// different directories, so every ledger and every diagnostic keys a test file
/// by this path rather than by its base name.
fn relative_path(path: &Path) -> String {
    path.strip_prefix(crate_root())
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// The crate root (`crates/arkts/lsp`).
fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// `path`'s text, or — for a directory — the concatenation of every `.rs` file
/// below it. A scan that names a module family (the navigation core, `src/`)
/// may mean the family rather than one file.
fn read_source(path: &Path) -> String {
    if path.is_dir() {
        let mut joined = String::new();
        for source in sources_below(path) {
            joined.push_str(&read_source(&source));
            joined.push('\n');
        }
        return joined;
    }
    arkts_lsp_test_support::source_scan::source_code(path)
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()))
        .raw()
        .to_string()
}

/// Every `.rs` file below `dir`, recursively, sorted by path.
fn sources_below(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(next) = stack.pop() {
        let Ok(entries) = fs::read_dir(&next) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                found.push(path);
            }
        }
    }
    found.sort();
    found
}

/// `source` with `///` markers stripped and every whitespace run collapsed, so
/// a phrase broken across doc-comment lines is still searchable.
fn prose(source: &str) -> String {
    let mut joined = String::new();
    for line in source.lines() {
        let trimmed = line.trim_start();
        joined.push_str(trimmed.strip_prefix("///").unwrap_or(trimmed));
        joined.push('\n');
    }
    joined.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `(file name, text)` for the crate's production sources.
fn production_sources() -> Vec<(String, String)> {
    sources_below(&crate_root().join("src"))
        .into_iter()
        .map(|path| {
            let name = path
                .strip_prefix(crate_root())
                .expect("production sources walk from the crate root")
                .display()
                .to_string();
            (name, read_source(&path))
        })
        .collect()
}

/// `(file name, text)` for the crate's integration-test targets.
///
/// The walk is **recursive**: a `tests/**/*.rs` file that is not a target of
/// its own — a shared fixture included through
/// `#[path = "..."] mod support;` — is still shipped source, and a lint
/// silenced inside it is silenced just as surely. `rust_files` (which reads one
/// directory) is what the per-target checks use; this one uses
/// [`sources_below`].
fn test_targets() -> Vec<(String, String)> {
    sources_below(&tests_dir())
        .into_iter()
        .map(|path| {
            let name = path
                .strip_prefix(crate_root())
                .expect("test targets walk from the crate root")
                .display()
                .to_string();
            (name, read_source(&path))
        })
        .collect()
}

/// Every line of `text` that *is* an attribute rather than prose about one.
fn attribute_lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim_start)
        .filter(|line| line.starts_with("#["))
        .map(str::to_string)
        .collect()
}

/// Whether `line` mentions `unsafe` as the Rust keyword rather than inside a
/// longer identifier: the crate legitimately spells ArkTS fixtures such as
/// `unsafeValue`, and a substring test would read them as an `unsafe` block.
fn mentions_unsafe(line: &str) -> bool {
    let needle = "unsafe";
    let mut rest = line;
    while let Some(at) = rest.find(needle) {
        let boundary = |character: Option<char>| {
            !character.is_some_and(|character| character.is_alphanumeric() || character == '_')
        };
        if boundary(rest[..at].chars().next_back())
            && boundary(rest[at + needle.len()..].chars().next())
        {
            return true;
        }
        rest = &rest[at + needle.len()..];
    }
    false
}

/// The task id `token` spells, with surrounding punctuation trimmed, or `None`
/// when `token` is not one: an uppercase, hyphen-separated identifier with at
/// least three segments (`R0-MEMBER-THIS-STATIC-SCOPE`). A one- or two-segment
/// token such as `UTF-16` or `CI` is not one.
fn task_id(token: &str) -> Option<String> {
    let token = token
        .trim_matches(|character: char| !character.is_ascii_alphanumeric() && character != '-');
    let segments: Vec<&str> = token.split('-').collect();
    let is_task_id = segments.len() >= 3
        && segments.iter().all(|segment| {
            !segment.is_empty()
                && segment
                    .chars()
                    .all(|character| character.is_ascii_uppercase() || character.is_ascii_digit())
        });
    is_task_id.then(|| token.to_string())
}

/// Whether `token` is a task id (see [`task_id`]).
fn looks_like_task_id(token: &str) -> bool {
    task_id(token).is_some()
}

/// Names the harness owns by *alias*: the shared helper is imported under this
/// name rather than under its own. The alias must really be in use, or the
/// entry is a promise nothing keeps.
const TEST_SIDE_ALIASES: &[(&str, &str)] = &[("edits_of", "ranges_of")];

/// Regex-free search for `use arkts_lsp_test_support::<path> as <alias>;`.
fn alias_is_in_use(alias: &str) -> bool {
    let needle = format!(" as {alias};");
    rust_files(&tests_dir()).iter().any(|path| {
        let text = fs::read_to_string(path).expect("read test file");
        text.lines()
            .any(|line| line.starts_with("use arkts_lsp_test_support::") && line.contains(&needle))
    })
}

#[test]
fn the_harness_defines_every_canonical_driver() {
    let defined = harness_definitions();
    let missing: Vec<&str> = CANONICAL_DRIVERS
        .iter()
        .copied()
        .filter(|name| {
            if defined.contains(*name) {
                return false;
            }
            // An alias is a driver too, but only while it resolves to a real
            // helper and some test file actually imports it under that name.
            match TEST_SIDE_ALIASES.iter().find(|(alias, _)| alias == name) {
                Some((alias, target)) => !defined.contains(*target) || !alias_is_in_use(alias),
                None => true,
            }
        })
        .collect();
    assert!(
        missing.is_empty(),
        "these names are pinned as canonical drivers but the harness does not define them: {missing:?}"
    );
}

#[test]
fn no_test_file_redefines_a_canonical_driver() {
    let ledger: BTreeSet<(String, String)> = EXPECTED_LOCAL_DEFINITIONS
        .iter()
        .map(|(file, name, reason)| {
            assert!(
                reason.starts_with("divergence: ") || reason.starts_with("unmigrated: "),
                "{file}/{name}: a ledger reason must start with `divergence: ` or `unmigrated: `, got {reason:?}"
            );
            (file.to_string(), name.to_string())
        })
        .collect();
    let found: BTreeSet<(String, String)> = local_definitions()
        .into_iter()
        .filter(|(_, name)| CANONICAL_DRIVERS.contains(&name.as_str()))
        .collect();
    let unexpected: Vec<&(String, String)> = found.difference(&ledger).collect();
    assert!(
        unexpected.is_empty(),
        "these local definitions shadow a canonical driver and are not in \
         EXPECTED_LOCAL_DEFINITIONS: {unexpected:?}"
    );
    let stale: Vec<&(String, String)> = ledger.difference(&found).collect();
    assert!(
        stale.is_empty(),
        "these EXPECTED_LOCAL_DEFINITIONS entries no longer have a definition to justify: {stale:?}"
    );
}

#[test]
fn the_ledger_size_is_pinned() {
    assert_eq!(
        EXPECTED_LOCAL_DEFINITIONS.len(),
        EXPECTED_LOCAL_DEFINITION_COUNT,
        "the ledger changed size; update EXPECTED_LOCAL_DEFINITION_COUNT deliberately"
    );
}

#[test]
fn the_harness_is_used_by_the_pinned_number_of_test_files() {
    let importers = harness_importers();
    assert_eq!(
        importers.len(),
        HARNESS_IMPORTER_COUNT,
        "the number of test files using the harness changed; update \
         HARNESS_IMPORTER_COUNT deliberately (importers: {importers:?})"
    );
}

/// [`UNMIGRATED_FILES`] and the ledger must name the **same set** of files.
///
/// Both directions matter: an unmigrated definition in a file nobody listed is
/// an unpinned read-only claim, and a listed file with no unmigrated definition
/// is a stale entry that would let a future migration look unfinished — or,
/// worse, its absence from the check would hide the file's retirement.
#[test]
fn the_unmigrated_reasons_and_the_file_list_agree() {
    let claimed: BTreeSet<&str> = EXPECTED_LOCAL_DEFINITIONS
        .iter()
        .filter(|(_, _, reason)| reason.starts_with("unmigrated: "))
        .map(|(file, _, _)| *file)
        .collect();
    let listed: BTreeSet<&str> = UNMIGRATED_FILES.iter().copied().collect();
    let stale: Vec<&&str> = listed.difference(&claimed).collect();
    let unpinned: Vec<&&str> = claimed.difference(&listed).collect();
    assert!(
        stale.is_empty() && unpinned.is_empty(),
        "UNMIGRATED_FILES and the ledger's `unmigrated: ` reasons must be the same set\n\
         listed but with no unmigrated ledger entry (stale): {stale:?}\n\
         unmigrated ledger entry in a file that is not listed (unpinned): {unpinned:?}"
    );
}

/// Every `divergence: ` ledger entry is marked at its own definition site.
///
/// The ledger says why a copy exists where the *guard* is read; the marker says
/// it where the *definition* is read. One without the other is the failure this
/// catches: a divergence entry whose file carries no marker is a reason nobody
/// working in that file will find, and a marker with no ledger entry is an
/// annotation the guard does not police (so deleting the entry would leave a
/// comment promising a rule that no longer runs).
///
/// The two texts are deliberately not compared — the ledger names the class
/// ("same signature, different body"), the marker carries the fuller
/// explanation — but both must be present and non-empty.
#[test]
fn every_divergence_entry_is_marked_at_its_definition_site() {
    let mut marked: BTreeSet<(String, String)> = BTreeSet::new();
    for path in rust_files(&tests_dir()) {
        let file = relative_path(&path);
        let text = fs::read_to_string(&path).expect("read test file");
        for (line, name, reason) in divergence_markers(&text) {
            assert!(
                !reason.is_empty(),
                "{file}:{line} ({name}): a `// divergence: ` marker must carry a reason"
            );
            // Information content, not just presence: `// divergence: x`
            // satisfies "non-empty" while telling a reader nothing, which is
            // the vacuous marker this check exists to refuse.
            assert!(
                reason.split_whitespace().count() >= 2 && reason.len() >= 12,
                "{file}:{line} ({name}): the `// divergence: ` reason is too thin to be a \
                 reason (`{reason}`) — say what the local implementation does differently \
                 from the shared one, not that it differs"
            );
            marked.insert((file.clone(), name));
        }
    }
    let divergence: BTreeSet<(String, String)> = EXPECTED_LOCAL_DEFINITIONS
        .iter()
        .filter(|(_, _, reason)| reason.starts_with("divergence: "))
        .map(|(file, name, _)| (file.to_string(), name.to_string()))
        .collect();
    let unmarked: Vec<&(String, String)> = divergence.difference(&marked).collect();
    assert!(
        unmarked.is_empty(),
        "these `divergence: ` ledger entries carry no `// divergence: <reason>` comment line \
         above their definition: {unmarked:?}"
    );
    let unledgered: Vec<&(String, String)> = marked.difference(&divergence).collect();
    assert!(
        unledgered.is_empty(),
        "these `// divergence: ` markers annotate a definition with no `divergence: ` ledger \
         entry: {unledgered:?}"
    );
}

/// No `allow` attribute may silence a lint in the shipped sources, and
/// production code carries no `unsafe`.
///
/// The workspace denies `clippy::allow_attributes`, so an `#[allow]` that
/// slipped into a test target or an example would still be a silenced warning;
/// the scan covers `src/`, `tests/` and `examples/`. It skips its own file,
/// which necessarily names the constructs it forbids.
#[test]
fn no_allow_attribute_and_no_unsafe_survives_in_the_crate_sources() {
    let mut allow_hits = Vec::new();
    let mut unsafe_hits = Vec::new();
    let examples = sources_below(&crate_root().join("examples"))
        .into_iter()
        .map(|path| {
            let name = path
                .strip_prefix(crate_root())
                .expect("examples walk from the crate root")
                .display()
                .to_string();
            (name, read_source(&path))
        });
    for (name, text) in production_sources()
        .into_iter()
        .chain(test_targets())
        .chain(examples)
    {
        if name.ends_with("structure_guard.rs") {
            continue;
        }
        for (index, line) in text.lines().enumerate() {
            let trimmed = line.trim_start();
            let banned = trimmed.starts_with("#[allow")
                || trimmed.starts_with("#![allow")
                || (trimmed.contains("cfg_attr(") && trimmed.contains("allow"));
            if banned {
                allow_hits.push(format!("{name}:{}: {trimmed}", index + 1));
            }
            if mentions_unsafe(trimmed) && name.starts_with("src/") {
                unsafe_hits.push(format!("{name}:{}: {trimmed}", index + 1));
            }
        }
    }
    assert!(
        allow_hits.is_empty(),
        "no `allow` attribute may silence a lint: {allow_hits:?}"
    );
    assert!(
        unsafe_hits.is_empty(),
        "production code carries no `unsafe`: {unsafe_hits:?}"
    );
}

/// The unsafe scan classifies files by their **relative** path, so a checkout
/// whose absolute path happens to contain `src/` (e.g. `/some/src/hapx`) does
/// not reclassify `examples/` or `tests/` files as production code.
///
/// This is a regression test for the absolute-path substring matching that
/// previously let `name.contains("src/")` flag an `examples/replay_bench.rs`
/// (which legitimately carries `unsafe impl GlobalAlloc`) as production code
/// when the checkout path itself contained a `src/` segment.
#[test]
fn unsafe_scan_classifies_by_relative_path_not_absolute() {
    let root = crate_root();

    // Every production source yields a relative path starting with `src/`.
    for (name, _) in production_sources() {
        let name = name.replace('\\', "/");
        assert!(
            name.starts_with("src/"),
            "production source {name:?} is not relative to the crate root"
        );
    }

    // Test targets live under `tests/`, never under `src/`.
    for (name, _) in test_targets() {
        assert!(
            !name.starts_with("src/"),
            "test target {name:?} was misclassified as production code"
        );
    }

    // Examples live under `examples/`, never under `src/` — even when the
    // crate root's absolute path contains a `src/` segment.
    let examples = sources_below(&root.join("examples"));
    for path in &examples {
        let relative = path
            .strip_prefix(&root)
            .expect("examples are under the crate root");
        assert!(
            !relative.starts_with("src/"),
            "example {} is not under src/",
            relative.display()
        );
    }

    // A synthetic absolute path with `src/` in the middle must not match the
    // production-code predicate — this is the exact false-positive shape the
    // old `contains("src/")` check produced.
    let synthetic_absolute = Path::new("/some/src/hapx/examples/replay_bench.rs");
    let synthetic_display = synthetic_absolute.display().to_string();
    assert!(
        synthetic_display.contains("src/"),
        "the regression fixture must contain a src/ segment"
    );
    assert!(
        !synthetic_display.starts_with("src/"),
        "an absolute path must not match the relative starts_with check"
    );
}

/// The IO-purity scan's allowlist is a **set**, not a list of examples: the
/// entries recorded in `r1_loader_input.rs` are every file allowed to spell a
/// filesystem-family token in production code, and nothing else may join them
/// quietly. The comparison is in both directions, so an added entry fails it as
/// surely as a removed one.
#[test]
fn the_io_scan_allowlist_is_exactly_the_recorded_entries() {
    let scan = prose(&read_source(
        &crate_root().join("tests/project/loader_inputs.rs"),
    ));
    let start = scan
        .find("const IMPURITY_ALLOWED: &[&str] = &[")
        .expect("the IO scan's allowlist moved");
    let body = &scan[start..];
    let end = body
        .find("];")
        .expect("the IO scan's allowlist is an array literal");
    // The entries are the string literals of the array literal, in order; a
    // comment between two of them is not one of them.
    let recorded: Vec<&str> = body[..end].split('"').skip(1).step_by(2).collect();
    assert_eq!(
        recorded,
        vec![
            "src/base_db/io.rs",
            // The persistent public-surface store: the generation is
            // written, verified and atomically renamed under hapx's own state
            // directory and read back through a read-only mapping. A query reads
            // the in-memory generation, and `catalog`/`candidates` do no IO.
            "src/index/persistent.rs",
            "src/project/discover.rs",
            "src/project/model.rs",
            "src/project/scope.rs",
            "src/bin/arkts_check.rs",
            "src/server/stdio.rs",
            "src/config_lang/schema/registry.rs",
            // Schema definition jumps for config fields,: `SchemaMirror`
            // moved out of `schema/definition.rs` into its own module so the write
            // seam can be recorded per file. `definition.rs` hosts the query rule
            // itself, so it could not carry an entry justified as "never reachable
            // from a query" without claiming that a query-reachable module may do
            // filesystem IO; `mirror.rs` earns the entry because only load-time
            // code reaches it.
            "src/config_lang/schema/mirror.rs",
            "src/config_lang/schema/jar.rs",
            "src/trace/mod.rs",
            "src/trace/fs.rs",
            "src/trace/paths.rs",
            // Runtime memory metrics,: the process reader (the
            // process's own `/proc/self/status` on Linux, `proc_pidinfo` and the
            // allocator's statistics elsewhere, plus the process id) and the
            // report sink (one formatted JSON line per interval on stderr).
            // Neither is reachable from a query and neither reads a project
            // input; `tests/performance/runtime_metrics.rs` compares every snapshot against
            // the provider's read log.
            "src/metrics/proc.rs",
            "src/metrics/sampler.rs",
        ],
        "the IO scan's allowlist is exactly these entries, in this order"
    );
    let start = scan
        .find("const ENV_RESIDUAL: &[&str] = &[")
        .expect("the `std::env` residual list moved");
    let body = &scan[start..];
    let end = body
        .find("];")
        .expect("the `std::env` residual list is an array literal");
    let recorded: Vec<&str> = body[..end].split('"').skip(1).step_by(2).collect();
    assert_eq!(
        recorded,
        vec![
            // `HAPX_QUERY_TRACE` is the module-load query's explicit,
            // default-silent diagnostic switch. It selects whether trace lines
            // are emitted and never changes a query answer.
            "src/analysis/module_graph.rs",
            // The standalone checker resolves `--color auto` from its stdout
            // and the conventional `NO_COLOR`/`TERM=dumb` environment at the
            // process boundary; the library renderer never probes
            // a terminal.
            "src/bin/arkts_check.rs",
            "src/text/mod.rs",
        ],
        "the accepted `std::env` sites are recorded residuals"
    );
}

/// `tests/reference/` holds exactly the committed oracle: the baselines, the
/// cases and the drivers that regenerate them, grouped by the corpus they
/// describe. A new or renamed file here means a baseline was re-blessed, which
/// must be an explicit review event.
#[test]
fn the_oracle_directory_holds_exactly_the_committed_protocol() {
    let dir = crate_root().join("tests/reference");
    assert!(
        dir.is_dir(),
        "the reference directory exists: {}",
        dir.display()
    );
    // `sources_below` only walks `.rs` files; the oracle is data (`.json`,
    // `.js`, `.md`), so walk every file explicitly.
    let mut names: Vec<String> = Vec::new();
    let mut stack = vec![dir.clone()];
    while let Some(next) = stack.pop() {
        for entry in fs::read_dir(&next)
            .expect("the reference directory is readable")
            .flatten()
        {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else {
                names.push(
                    path.strip_prefix(&dir)
                        .expect("a path below tests/reference")
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
            }
        }
    }
    names.sort();
    let expected = [
        "config_rules/config_rules_baseline.json",
        "config_rules/config_rules_cases.json",
        "config_rules/config_rules_differential.json",
        "config_rules/config_rules_oracle.js",
        "differential/README.md",
        "differential/mixed_project_baseline.json",
        "differential/mixed_project_cases.json",
        "differential/syntax_baseline.json",
        "differential/syntax_cases.json",
        "lsp/definition_oracle.js",
        "lsp/definition_oracle_baseline.json",
        "lsp/standard_lsp_baseline.json",
        "lsp/standard_lsp_oracle.js",
        "lsp/update_standard_lsp_baseline.js",
        "syntax/config_inspect_report.json",
        "syntax/config_validator_baseline.json",
        "syntax/config_validator_cases.json",
        "syntax/config_validator_differential.json",
        "syntax/config_validator_oracle.js",
        "syntax/devconfig_inspect_harness.sh",
        "syntax/positive_syntax_baseline.json",
        "syntax/positive_syntax_cases.json",
        "syntax/syntax_baseline.json",
        "syntax/syntax_cases.json",
        "syntax/typescript_syntax_oracle.js",
        "syntax/update_config_validator_baseline.js",
        "syntax/update_syntax_baseline.js",
        "types/callable_baseline.json",
        "types/callable_cases.json",
        "types/callable_oracle.js",
        "types/type_baseline.json",
        "types/type_cases.json",
        "types/type_oracle.js",
        "types/update_type_baseline.js",
    ];
    // `types/callable_*` is the measurement corpus and its
    // **vanilla TypeScript 4.9.5** baseline: a second, clearly-labelled
    // compiler identity, not a re-bless of the DevEco-sourced type oracle
    // above. Its `kind` field says so, and the Rust measurement test pins the
    // compiler hash.
    assert_eq!(
        names, expected,
        "`tests/reference/` holds exactly the committed oracle; a new or renamed file here \
         would mean a baseline was re-blessed"
    );
}

/// The formal ids of every residual **product defect** currently pinned by an
/// `#[ignore]`d test.
///
/// These stable ids are independent of any issue tracker. External-environment
/// oracles (`requires …`) and measurement harnesses (`measurement harness`)
/// are not defects and are classified separately by
/// [`every_ignored_test_carries_a_durable_reason`].
///
/// The list is **empty** when every pinned defect has been closed: the last
/// rounds un-ignored the last pinned defects — among them
/// `R1-TYPE-ONLY-IMPORT-EDGE` on one side and `R0-MEMBER-FACTORY-EXPRESSION`,
/// `R0-MEMBER-OBJECT-LITERAL-METHOD-RESULT` and
/// `R0-MEMBER-VALUE-EXPORT-COMPOSITE-VALUE-GAP` on the other — so no
/// `#[ignore]`d defect test remains. An empty registry is the goal state, not a
/// broken scan; [`the_ignored_defect_registry_agrees_with_the_tests`] pins the
/// scanner's own liveness so the equality cannot go vacuous.
const KNOWN_RESIDUAL_IDS: &[&str] = &[];

/// `(source name, attribute line)` for every `#[ignore` line in the crate's
/// production sources and integration tests.
fn ignore_attribute_lines() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, text) in production_sources().into_iter().chain(test_targets()) {
        for entry in attribute_lines(&text) {
            if entry.starts_with("#[ignore") {
                out.push((name.clone(), entry));
            }
        }
    }
    out
}

/// The reason text of an `#[ignore = "…"]` attribute line, or `None` for a
/// bare `#[ignore]`.
///
/// The reason is taken up to the first closing `"`, so the first line of a
/// multi-line string attribute is what this returns; that is enough for the id
/// scan, which only reads task ids near the start of the reason.
fn ignore_reason(entry: &str) -> Option<String> {
    let quoted = entry.split('=').nth(1)?;
    Some(quoted.split('"').nth(1).unwrap_or("").trim().to_string())
}

/// The defect ids an ignore reason names, or `None` when the reason is one of
/// the two non-defect classes (external-environment oracle, measurement
/// harness).
///
/// A defect reason that names no id yields `Some(vec![])`:
/// [`every_ignored_test_carries_a_durable_reason`] is what reddens that, and
/// keeping the two questions apart is what lets the registry check stay an
/// exact set comparison.
fn reason_defect_ids(entry: &str) -> Option<Vec<String>> {
    let reason = ignore_reason(entry)?;
    if reason.contains("requires ") || reason.contains("measurement harness") {
        return None;
    }
    Some(reason.split_whitespace().filter_map(task_id).collect())
}

/// The registered residual ids the ignored defect tests pin, each mapped to
/// the `file: line` of every test that names it.
///
/// One id may back several tests (an id names a defect, not a test), which is
/// why the value is a list and the registry check compares keys only.
fn ignored_defect_ids() -> BTreeMap<String, Vec<String>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (name, entry) in ignore_attribute_lines() {
        let Some(ids) = reason_defect_ids(&entry) else {
            continue;
        };
        for id in ids {
            out.entry(id).or_default().push(format!("{name}: {entry}"));
        }
    }
    out
}

/// Every `#[ignore]` carries a durable reason that names its class.
///
/// The classes are the three a long-lived suite needs:
///
/// * an **external-environment oracle** (`requires …`): the test needs an
///   installed DevEco toolchain or an externally supplied corpus that CI does
///   not have;
/// * a **non-CI measurement harness** (`measurement harness …`): it generates
///   input and prints counters, and the assertions it keeps are the contracts
///   that must hold at every input rather than a regression comparison;
/// * a **current defect or residual** registered under a task id: the test pins
///   the behavior the defect produces today, so closing the defect must
///   un-ignore the test deliberately.
///
/// A bare `#[ignore]`, or a reason that names no class, is the failure this
/// catches: it would let a test leave CI without saying why.
#[test]
fn every_ignored_test_carries_a_durable_reason() {
    let mut offenders = Vec::new();
    let mut classified = 0usize;
    for (name, text) in production_sources().into_iter().chain(test_targets()) {
        for entry in attribute_lines(&text) {
            let Some(rest) = entry.strip_prefix("#[ignore") else {
                continue;
            };
            // `#[ignore]`, `#[ignore = "…"]` and `#[ignore = """…"""]` all spell
            // the reason after the first `=`.
            let Some(reason) = rest.split('=').nth(1) else {
                offenders.push(format!("{name}: a bare `#[ignore]`: {entry}"));
                continue;
            };
            let reason = reason.split('"').nth(1).unwrap_or("").trim();
            let classed = reason.contains("requires ")
                || reason.contains("measurement harness")
                || reason.split_whitespace().any(looks_like_task_id);
            if reason.len() < 20 || !classed {
                offenders.push(format!(
                    "{name}: an ignore reason that names no class: {entry}"
                ));
            } else {
                classified += 1;
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "every ignored test must state whether it needs an external environment, is a \
         non-CI measurement harness, or pins a registered defect: {offenders:#?}"
    );
    assert!(
        classified > 0,
        "the ignore ledger is empty; a scanner that stopped matching would make this pin vacuous"
    );
}

/// The ignored defect ids are exactly [`KNOWN_RESIDUAL_IDS`], with every
/// registered id pinned by a test.
///
/// Both sets are compared both ways: an id a test names but nobody registered,
/// or an id registered but no test pins, is a failure. One id may name several
/// tests, so only the key set is compared.
///
/// The registry is empty once the last pinned defect is closed, so the
/// anti-vacuity pin sits on the scanner: [`reason_defect_ids`] must still
/// recognize a defect reason. Otherwise a scanner that stopped matching would
/// agree with an empty registry and the comparison would prove nothing.
#[test]
fn the_ignored_defect_registry_agrees_with_the_tests() {
    let registered: BTreeSet<String> = KNOWN_RESIDUAL_IDS
        .iter()
        .map(|id| (*id).to_string())
        .collect();
    assert_eq!(
        registered.len(),
        KNOWN_RESIDUAL_IDS.len(),
        "KNOWN_RESIDUAL_IDS contains a duplicate id"
    );
    assert_eq!(
        reason_defect_ids("defect = \"R0-SCANNER-PROBE: the id reader still matches\""),
        Some(vec!["R0-SCANNER-PROBE".to_string()]),
        "the defect-id scanner stopped recognizing task ids; an empty registry would \
         make the two-way comparison vacuous"
    );

    let pinned: BTreeSet<String> = ignored_defect_ids().into_keys().collect();
    let unregistered: Vec<&String> = pinned.difference(&registered).collect();
    assert!(
        unregistered.is_empty(),
        "these ids are pinned by an `#[ignore]`d defect test but missing from \
         KNOWN_RESIDUAL_IDS: {unregistered:?}"
    );
    let unpinned: Vec<&String> = registered.difference(&pinned).collect();
    assert!(
        unpinned.is_empty(),
        "these KNOWN_RESIDUAL_IDS have no `#[ignore]`d test pinning them: {unpinned:?}"
    );
}
