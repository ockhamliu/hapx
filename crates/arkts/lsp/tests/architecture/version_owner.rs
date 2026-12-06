//! Guard for the one model-version owner (task `R2-MODEL-VERSION`, issue
//!  slice 1).
//!
//! The crate used to carry six spellings of "which generation is this answer
//! valid for" (snapshot revision, load generation, structural epoch, module
//! config generation, parse key, inference key). [`ModelVersion`] is the one
//! value they fold into; a second construction, a second declaration or a new
//! ad-hoc `*_epoch`/`*_generation` field would put the sixth spelling back.
//!
//! Three invariants, each a set equality over code (comments and in-file
//! `#[cfg(test)]` modules are blanked first):
//!
//! 1. **One declaration and one construction family.** `pub struct
//!    ModelVersion` lives in `src/analysis/version.rs` alone; every
//!    `ModelVersion {` **construction** — the declaration, `impl` headers,
//!    `-> ModelVersion {` return-type braces and the pattern positions the
//!    classifier can identify (rest patterns, `let` patterns, match-arm
//!    patterns) are classified out — is that module's single constructor body;
//!    and only `src/analysis/snapshot.rs` calls `ModelVersion::new` (the
//!    snapshot's `model_version` is the single computation point). A second
//!    construction in the **scanned production `src/` code**, including a plain
//!    `let version = ModelVersion { … }` in the snapshot, reddens the same
//!    assertion.
//!
//!    The scan scope is this file's: comments, string bodies and in-file
//!    `#[cfg(test)]` items are blanked first, and `tests/**` is not read at
//!    all. The claim is therefore about the scanned production code, not about
//!    every `ModelVersion {` in the repository.
//! 2. **One computation point.** `fn model_version` is declared exactly once,
//!    in `src/analysis/snapshot.rs`.
//! 3. **Generation axes have recorded owners.** A struct field whose name ends
//!    in `_epoch`/`_generation` under `src/analysis/**` is a pinned `(file,
//!    count)` pair, and `src/features/**` declares none. Adding a new axis is
//!    an explicit edit of [`AXIS_FIELD_SITES`] and its reason, not a free
//!    field.
//!
//! [`ModelVersion`]: arkts_lsp::analysis::version::ModelVersion

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use arkts_lsp_test_support::source_scan::blank_tests_and_comments;

/// The module that owns the version type.
const VERSION_OWNER: &str = "src/analysis/version.rs";
/// The module that computes the version from its four axes.
const VERSION_COMPUTATION: &str = "src/analysis/snapshot.rs";

/// Every generation-axis struct field under `src/analysis/**`, as `(file,
/// count)`.
///
/// `snapshot.rs` owns the capture (the load generation it serves); the host's
/// build/load epochs (`host.rs`, `build.rs`) are the load-side facts the
/// snapshot folds in. `shared_inputs.rs` has its own slot epoch and its
/// process-owned SDK observation generation: they name cache generations for a
/// physical input/root, never a project/model version, so they are not folded
/// into `ModelVersion`. `version.rs` declares no such field — it holds the
/// folded axes — so it is not a row, and a new axis there must be added to both
/// the type and this pin. `applicability.rs` records the SDK device-map content
/// generation as part of a project applicability context id; it is a cache
/// dimension of that context, not a project/model version, and is deliberately
/// not folded into `ModelVersion`.
const AXIS_FIELD_SITES: &[(&str, usize)] = &[
    ("src/analysis/build.rs", 2),
    ("src/analysis/host.rs", 3),
    ("src/analysis/sdk_surface/applicability.rs", 1),
    ("src/analysis/snapshot.rs", 1),
    ("src/analysis/shared_inputs.rs", 2),
];

#[test]
fn the_model_version_has_one_declaration_and_one_construction_family() {
    let sources = production_sources(&crate_root().join("src"));
    let mut declarations: Vec<(String, usize)> = Vec::new();
    let mut implementations: Vec<(String, usize)> = Vec::new();
    let mut constructions: Vec<(String, usize)> = Vec::new();
    let mut constructors: Vec<(String, usize)> = Vec::new();
    for (relative, code) in &sources {
        let mut declared = 0usize;
        let mut implemented = 0usize;
        let mut constructed = 0usize;
        for site in version_sites(code) {
            match site {
                VersionSite::Declaration => declared += 1,
                VersionSite::Implementation => implemented += 1,
                VersionSite::Construction => constructed += 1,
                VersionSite::ReturnType | VersionSite::Pattern => {}
            }
        }
        if declared > 0 {
            declarations.push((relative.clone(), declared));
        }
        if implemented > 0 {
            implementations.push((relative.clone(), implemented));
        }
        if constructed > 0 {
            constructions.push((relative.clone(), constructed));
        }
        let constructor = code.matches("ModelVersion::new(").count();
        if constructor > 0 {
            constructors.push((relative.clone(), constructor));
        }
    }
    assert_eq!(
        declarations,
        vec![(VERSION_OWNER.to_string(), 1)],
        "the version type has one declaration and it is the version module's"
    );
    assert_eq!(
        implementations,
        vec![(VERSION_OWNER.to_string(), 2)],
        "the version module's inherent and `Debug` impl are the only impl headers"
    );
    assert_eq!(
        constructions,
        vec![(VERSION_OWNER.to_string(), 1)],
        "a `ModelVersion {{` construction outside the version module's one constructor body is \
         a second construction site; declaration, `impl` and return-type braces are classified \
         out, so a `let version = ModelVersion {{ … }}` anywhere in production `src/` code \
         reddens here"
    );
    assert_eq!(
        constructors,
        vec![(VERSION_COMPUTATION.to_string(), 1)],
        "the snapshot's `model_version` is the one computation point; every other reader holds \
         or compares the value"
    );
}

/// The scanner's own negative control: a construction the reviewer's shape
/// injects must be classified as a construction even when it is not a whole
/// line, and the three non-construction brace positions must not be.
#[test]
fn the_version_site_scanner_classifies_every_brace_position() {
    let injected = "fn f() {\n    let version = ModelVersion {\n        snapshot: 0,\n        load: LoadState::NotAttempted,\n        structural: 0,\n        inputs: 0,\n    };\n}\n";
    assert_eq!(
        version_sites(injected),
        vec![VersionSite::Construction],
        "a plain struct literal is a construction, whatever the line's shape"
    );
    let split = "let version = ModelVersion\n{\n    snapshot: 0,\n};\n";
    assert_eq!(
        version_sites(split),
        vec![VersionSite::Construction],
        "the brace may sit on the next line"
    );
    // A line that starts with `impl` but is a call, not an impl header.
    let call = "implementation(ModelVersion {\n    snapshot: 0,\n    load: LoadState::NotAttempted,\n    structural: 0,\n    inputs: 0,\n});\n";
    assert_eq!(
        version_sites(call),
        vec![VersionSite::Construction],
        "`impl` is matched at a token boundary, so an `implementation(` call is a construction"
    );
    // Pattern positions: a rest pattern, a `let` pattern and a match arm.
    let patterns = concat!(
        "let ModelVersion { .. } = value;\n",
        "let ModelVersion { snapshot } = value;\n",
        "match value { ModelVersion { .. } => 1, _ => 0 }\n",
    );
    assert_eq!(
        version_sites(patterns),
        vec![
            VersionSite::Pattern,
            VersionSite::Pattern,
            VersionSite::Pattern,
        ],
        "rest, `let` and match-arm pattern positions are classified out of the construction set"
    );
    // A struct-update literal is still a construction: the rest is followed by
    // a base expression, not by the pattern's `}`/`,`.
    let update = "let version = ModelVersion {\n    snapshot: 0,\n    ..base\n};\n";
    assert_eq!(
        version_sites(update),
        vec![VersionSite::Construction],
        "`..base` is a struct-update construction, not a rest pattern"
    );
    let shapes = concat!(
        "pub struct ModelVersion {\n    pub snapshot: u64,\n}\n",
        "impl ModelVersion {\n    fn f() {}\n}\n",
        "impl core::fmt::Debug for ModelVersion {\n    fn fmt(&self) {}\n}\n",
        "pub fn model_version(&self) -> ModelVersion {\n    todo!()\n}\n",
    );
    assert_eq!(
        version_sites(shapes),
        vec![
            VersionSite::Declaration,
            VersionSite::Implementation,
            VersionSite::Implementation,
            VersionSite::ReturnType,
        ],
        "declaration, impl headers and return-type braces are not constructions"
    );
    // Whole-word only: the configuration schema's `ModelVersionWindow` is a
    // different type and must not be read as this one.
    assert!(version_sites("pub struct ModelVersionWindow {\n}\n").is_empty());
}

#[test]
fn the_model_version_is_computed_in_one_function() {
    let sources = production_sources(&crate_root().join("src"));
    let mut sites: Vec<(String, usize)> = Vec::new();
    for (relative, code) in &sources {
        let count = code.matches("fn model_version(").count();
        if count > 0 {
            sites.push((relative.clone(), count));
        }
    }
    assert_eq!(
        sites,
        vec![(VERSION_COMPUTATION.to_string(), 1)],
        "`AnalysisSnapshot::model_version` is the single computation point"
    );
}

#[test]
fn generation_axes_have_recorded_owners() {
    let root = crate_root();
    let analysis = struct_axis_fields(&production_sources(&root.join("src/analysis")));
    let expected: BTreeMap<String, usize> = AXIS_FIELD_SITES
        .iter()
        .map(|(file, count)| ((*file).to_string(), *count))
        .collect();
    assert_eq!(
        analysis, expected,
        "an `*_epoch`/`*_generation` struct field changed owner: fold the new axis into \
         `ModelVersion` or record the owner in AXIS_FIELD_SITES with its reason"
    );

    let features = struct_axis_fields(&production_sources(&root.join("src/features")));
    assert!(
        features.is_empty(),
        "the feature layer may not declare a generation axis of its own: {features:?} — ask the \
         snapshot's model version"
    );
}

/// `(file, count)` of struct fields whose name ends in `_epoch` or
/// `_generation`, per file.
fn struct_axis_fields(sources: &[(String, String)]) -> BTreeMap<String, usize> {
    let mut sites = BTreeMap::new();
    for (relative, code) in sources {
        let count = axis_field_lines(code);
        if count > 0 {
            sites.insert(relative.clone(), count);
        }
    }
    sites
}

/// Count field declarations inside `struct` bodies whose name matches the axis
/// rule.
///
/// A struct's body is the brace region opened by its header line; an
/// initializer (`name: value` in a struct literal) sits outside every struct
/// body, so the brace tracking is what distinguishes a declaration from an
/// assignment — the same reason the API ledger tracks depth for public fields.
fn axis_field_lines(code: &str) -> usize {
    let mut depth = 0i32;
    let mut bodies: Vec<i32> = Vec::new();
    let mut count = 0usize;
    for line in code.lines() {
        let opens = line.matches('{').count() as i32;
        let closes = line.matches('}').count() as i32;
        let trimmed = line.trim_start();
        let header = trimmed
            .strip_prefix("pub(crate) ")
            .or_else(|| trimmed.strip_prefix("pub "))
            .unwrap_or(trimmed);
        if header.starts_with("struct ") && header.ends_with('{') {
            bodies.push(depth + opens);
        } else if let Some(open) = bodies.last()
            && depth >= *open
            && let Some((field, _)) = header.split_once(':')
            && let Some(name) = field.split_whitespace().next()
            && (name.ends_with("_epoch") || name.ends_with("_generation"))
        {
            count += 1;
        }
        depth += opens - closes;
        while bodies.last().is_some_and(|open| depth < *open) {
            bodies.pop();
        }
    }
    count
}

/// The syntactic position of one `ModelVersion {` brace.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VersionSite {
    /// `pub struct ModelVersion {` — the type declaration.
    Declaration,
    /// `impl ModelVersion {` / `impl Debug for ModelVersion {`.
    Implementation,
    /// `-> ModelVersion {` — a function or method body brace, not a value.
    ReturnType,
    /// A pattern position (a rest pattern, a `let` pattern, a match arm): a
    /// brace site that neither constructs nor declares.
    Pattern,
    /// A struct literal: the only shape that constructs a value.
    Construction,
}

/// Classify every whole-word `ModelVersion` that opens a brace, including a
/// brace on the next line.
///
/// A line-equality scan misses `let version = ModelVersion { … }`, which is the
/// construction this guard exists to reject; classifying from the preceding
/// tokens is what closes that hole. The declaration, `impl` header,
/// return-type and pattern positions are brace sites too, so they are
/// classified out rather than skipped.
///
/// The classifier is textual and therefore conservative about patterns: it
/// recognizes a rest pattern (`{ .. }` with nothing after the rest), a `let`
/// pattern, and a `match` arm (the token after the matching `}` is `=>`). A
/// pattern in another position (e.g. a function parameter) would be classified
/// as a construction; that is the documented boundary of the textual contract,
/// and the pattern-control test pins the three recognized shapes.
fn version_sites(code: &str) -> Vec<VersionSite> {
    let mut sites = Vec::new();
    let mut from = 0;
    while let Some(offset) = code[from..].find("ModelVersion") {
        let at = from + offset;
        let end = at + "ModelVersion".len();
        from = end;
        let before_is_ident = code[..at].chars().next_back().is_some_and(is_ident_char);
        let after_is_ident = code[end..].chars().next().is_some_and(is_ident_char);
        if before_is_ident || after_is_ident {
            continue;
        }
        let Some(open) = brace_after(code, end) else {
            continue;
        };
        let before = code[..at].trim_end();
        let line = code[..at]
            .rsplit_once('\n')
            .map_or(&code[..at], |(_, line)| line);
        let prefix = line.trim();
        let site = if before.ends_with("->") {
            VersionSite::ReturnType
        } else if prefix == "pub struct" || prefix == "struct" || prefix.ends_with(" struct") {
            VersionSite::Declaration
        } else if is_impl_header(prefix) {
            VersionSite::Implementation
        } else if is_pattern_site(code, before, open) {
            VersionSite::Pattern
        } else {
            VersionSite::Construction
        };
        sites.push(site);
    }
    sites
}

/// The byte index of the first non-whitespace `{` at or after `from`.
fn brace_after(code: &str, from: usize) -> Option<usize> {
    let rest = code[from..].trim_start();
    rest.starts_with('{')
        .then_some(from + (code[from..].len() - rest.len()))
}

/// Whether `prefix` (the current line up to the name) is an `impl` header.
///
/// `impl` must be a token of its own: `implementation(ModelVersion { … })` is a
/// call whose line starts with the same letters, not an impl header.
fn is_impl_header(prefix: &str) -> bool {
    prefix.strip_prefix("impl").is_some_and(|rest| {
        rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with('<')
    })
}

/// Whether the brace at `open` is a pattern position this textual classifier
/// can identify.
fn is_pattern_site(code: &str, before: &str, open: usize) -> bool {
    // A rest pattern: `{ .. }` — the rest is not followed by a base expression.
    let body = code[open + 1..].trim_start();
    if let Some(rest) = body.strip_prefix("..") {
        let rest = rest.trim_start();
        if rest.starts_with('}') || rest.starts_with(',') {
            return true;
        }
    }
    // A `let`/`if let`/`while let` pattern: the token before the name is `let`.
    if before.ends_with("let")
        && before[..before.len() - "let".len()]
            .chars()
            .next_back()
            .is_none_or(|c| !is_ident_char(c))
    {
        return true;
    }
    // A match arm: the token after the matching brace is `=>`.
    matching_brace_end(code, open).is_some_and(|close| code[close..].trim_start().starts_with("=>"))
}

/// The index just past the brace matching the one at `open`.
fn matching_brace_end(code: &str, open: usize) -> Option<usize> {
    let mut depth = 0i32;
    for (offset, ch) in code[open..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + offset + 1);
                }
            }
            _ => {}
        }
    }
    None
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Every `*.rs` under `root`, as `(crate-relative path, blanked code)`.
fn production_sources(root: &Path) -> Vec<(String, String)> {
    let crate_root = crate_root();
    let mut paths = Vec::new();
    collect_rust_files(root, &mut paths);
    paths.sort();
    paths
        .iter()
        .map(|path| {
            let relative = path
                .strip_prefix(&crate_root)
                .expect("a path under the crate root")
                .to_string_lossy()
                .replace('\\', "/");
            let text = fs::read_to_string(path).expect("a readable source file");
            (relative, blank_tests_and_comments(&text))
        })
        .collect()
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .expect("a readable directory")
        .map(|entry| entry.expect("a readable entry").path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            out.push(path);
        }
    }
}

fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}
