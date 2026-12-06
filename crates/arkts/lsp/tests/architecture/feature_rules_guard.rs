//! Guards for the rules the feature layer must **consume**, not copy (issue
//! roadmap §5.4).
//!
//! The crate already pins several single-source invariants: `layer_guard` owns
//! the SDK ambient surface and the request context, `analysis_guard` owns the
//! lowering seam, `no_query_io` and `loader_inputs` own the query/boundary IO
//! rule, and `structure_guard` owns the shared test harness. This target adds
//! the missing half of the same architecture: the rules a feature or a command
//! adapter is most likely to re-implement while adding a capability.
//!
//! Four invariants, each pinned so that breaking it is an explicit edit:
//!
//! 1. **The query and feature layers hold no IO exemption.** The crate-wide IO
//!    scan (`tests/project/loader_inputs.rs`) owns the filesystem vocabulary and
//!    the allowlist. This guard reads that one vocabulary (it does not
//!    re-declare it), rejects any allowlist entry under `src/features/` or
//!    `src/analysis/`, and scans those two roots with **no** exemption. A
//!    feature that reaches the filesystem has to change the owner rule first,
//!    which is exactly the review event this pin exists for.
//! 2. **The SDK root layout and the resource layout have one owner each.** The
//!    SDK's `openharmony`/`hms`/`ets` roots live in `resolution/sdk.rs`; the
//!    project's `src`/`resources`/`AppScope` spelling lives in
//!    `hapx-project/src/layout.rs` and the resolver forwards to it. The
//!    resource group/kind vocabularies are pinned to their one classifier and
//!    one model. A second spelling or a second definition is a red test.
//! 3. **The overload, narrowing and import-ordering rules are owned by their
//!    analysis modules.** Each rule's public declarations and inherent impls
//!    are located once, in the module that owns the rule; a consumer may call
//!    them (through the layer's re-exports) but may not declare a second
//!    version. This is the dependency direction, not a word ban: the scan reads
//!    code after comments and in-file tests are blanked.
//! 4. **Command and editor adapters do not reach into analysis internals.**
//!    The adapters may name the analysis facade modules (`host`, `loader`,
//!    `check`, `diagnostics`) and the layer's root re-exports; any other public
//!    `analysis::<module>` path (including a group import) fails until it is
//!    added here with a reason or routed through the facade.
//!
//! Every guard has a synthetic counterexample beside it, kept in this target:
//! the fixture proves the scanner flags the forbidden shape and accepts the
//! legitimate owner usage, so a green run cannot mean "the scanner stopped
//! matching". The real-tree assertions then read the same helpers.
//!
//! The scan is lexical, and this is what it can honestly claim: no production
//! line of the scanned roots spells one of the registered shapes. It cannot see
//! a copy that renames every identifier, a macro that expands to a forbidden
//! call, or a dependency reached through a re-export of another crate. The
//! owners and the correction path for a false positive are documented in
//! `docs/arkts-lsp-design.md`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use arkts_lsp_test_support::source_scan::{blank_tests_and_comments, source_code};

/// The crate root (`crates/arkts/lsp`).
fn crate_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// The repository root, three levels above the crate root.
fn repo_root() -> PathBuf {
    crate_root()
        .ancestors()
        .nth(3)
        .expect("the crate lives three levels below the repository root")
        .to_path_buf()
}

/// Every `.rs` file below `dir`, recursively, sorted by path.
fn rust_files(dir: &Path) -> Vec<PathBuf> {
    assert!(dir.is_dir(), "missing directory: {}", dir.display());
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut entries: Vec<PathBuf> = std::fs::read_dir(&dir)
            .expect("source directory")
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

/// Every production source under `root/<prefix>` for each prefix, as
/// `(root-relative path, normalized code)` pairs. Comments, string bodies and
/// in-file tests are blanked by the shared scanner.
fn production_sources(root: &Path, prefixes: &[&str]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for prefix in prefixes {
        for path in rust_files(&root.join(prefix)) {
            let relative = path
                .strip_prefix(root)
                .expect("a source below the scanned root")
                .to_string_lossy()
                .replace('\\', "/");
            let code = source_code(&path)
                .unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
                .code()
                .to_string();
            out.push((relative, code));
        }
    }
    out.sort_by(|left, right| left.0.cmp(&right.0));
    out
}

fn is_identifier_char(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

/// Whether `haystack` contains `needle` starting on a token boundary.
///
/// Only the **left** boundary is checked, like the IO scan this guard reads
/// from: the registered tokens end in punctuation (`std::fs::`, `fs::`) and
/// requiring a right-hand boundary would make `fs::read` miss its own token.
/// The left boundary is what keeps `Defs::default()` from matching `fs::`.
fn contains_prefix(haystack: &str, needle: &str) -> bool {
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(needle) {
        let at = from + offset;
        if haystack[..at]
            .chars()
            .next_back()
            .is_none_or(|previous| !is_identifier_char(previous))
        {
            return true;
        }
        from = at + needle.len();
    }
    false
}

/// Whether `haystack` contains the path `needle` and the character after it is
/// not an identifier, so `analysis::check` does not match `analysis::checker`.
fn contains_path(haystack: &str, needle: &str) -> bool {
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(needle) {
        let at = from + offset;
        let starts = haystack[..at]
            .chars()
            .next_back()
            .is_none_or(|previous| !is_identifier_char(previous));
        let ends = haystack[at + needle.len()..]
            .chars()
            .next()
            .is_none_or(|next| !is_identifier_char(next));
        if starts && ends {
            return true;
        }
        from = at + needle.len();
    }
    false
}

/// The string literals of the `const <name>: &[&str] = &[ … ];` array in
/// `source`, or `None` when the const moved or is no longer an array literal.
///
/// This reads the **owner's** declaration; the guard never keeps a second copy
/// of the IO vocabulary.
fn string_array(source: &str, name: &str) -> Option<Vec<String>> {
    let declaration = format!("const {name}: &[&str] = &[");
    let start = source.find(&declaration)?;
    let body = &source[start + declaration.len()..];
    let end = body.find("];")?;
    Some(
        body[..end]
            .split('"')
            .skip(1)
            .step_by(2)
            .map(str::to_string)
            .collect(),
    )
}

// ------------------------------------------------- query/feature-layer IO

/// The crate-wide IO scan: the one owner of the filesystem vocabulary and its
/// allowlist.
const IO_SCAN_OWNER: &str = "tests/project/loader_inputs.rs";

/// The tokens the query/feature scan must inherit from the owner, so deleting
/// a family from the owner cannot silently narrow this guard too.
const REQUIRED_IO_TOKENS: &[&str] = &[
    "std::fs::",
    "use std::fs",
    "fs::",
    "File::",
    "std::io",
    "std::process",
    "Command::new",
    "include_str!",
    "include_bytes!",
];

/// The two layers that may never be granted a filesystem exemption.
const QUERY_LAYERS: &[&str] = &["src/features", "src/analysis"];

/// Whether `path` (crate-relative) is one of the query/feature layers.
fn is_query_layer(path: &str) -> bool {
    QUERY_LAYERS
        .iter()
        .any(|layer| path == *layer || path.starts_with(&format!("{layer}/")))
}

#[test]
fn the_query_and_feature_layers_hold_no_io_exemption() {
    let owner = std::fs::read_to_string(crate_root().join(IO_SCAN_OWNER))
        .expect("the IO scan owner is readable");
    let tokens = string_array(&owner, "IMPURITY_TOKENS")
        .expect("the IO scan still declares `IMPURITY_TOKENS` as a string array");
    let allowed = string_array(&owner, "IMPURITY_ALLOWED")
        .expect("the IO scan still declares `IMPURITY_ALLOWED` as a string array");

    let missing: Vec<&str> = REQUIRED_IO_TOKENS
        .iter()
        .copied()
        .filter(|required| !tokens.iter().any(|token| token == required))
        .collect();
    assert!(
        missing.is_empty(),
        "the IO scan's token set lost a filesystem family: {missing:?}; the \
         query/feature projection would silently narrow with it"
    );

    let exempt: Vec<&String> = allowed.iter().filter(|path| is_query_layer(path)).collect();
    assert!(
        exempt.is_empty(),
        "`src/features/**` and `src/analysis/**` hold no direct-IO exemption: \
         a query answers from the snapshot's frozen inputs (R1-NO-QUERY-IO). \
         Remove these allowlist entries and route the read through the input \
         seam instead: {exempt:?}"
    );

    let mut violations = Vec::new();
    for (path, code) in production_sources(&crate_root(), QUERY_LAYERS) {
        for token in &tokens {
            if contains_prefix(&code, token) {
                violations.push(format!("{path}: `{token}`"));
            }
        }
    }
    assert!(
        violations.is_empty(),
        "the query/feature layers perform no direct IO (R1-NO-QUERY-IO); these \
         sites bypass the snapshot's input seam: {violations:?}"
    );
}

/// The IO guard's own contract: the vocabulary is read from one owner, the
/// left-boundary match distinguishes a module path from an identifier suffix,
/// and the two query layers are ineligible for an exemption.
#[test]
fn the_io_projection_reads_code_and_closes_the_query_exemption() {
    let owner = "const IMPURITY_TOKENS: &[&str] = &[\"std::fs::\", \"fs::\"];\n\
                 const IMPURITY_ALLOWED: &[&str] = &[\"src/base_db/io.rs\"];\n";
    assert_eq!(
        string_array(owner, "IMPURITY_TOKENS"),
        Some(vec!["std::fs::".to_string(), "fs::".to_string()])
    );
    assert_eq!(
        string_array(owner, "IMPURITY_ALLOWED"),
        Some(vec!["src/base_db/io.rs".to_string()])
    );

    let code = blank_tests_and_comments(
        "fn production() { let _ = std::fs::read(\"/x\"); }\n\
         // std::fs::remove_file(\"/x\") in a comment\n\
         /// `std::fs::read` in a doc link\n\
         const NOTE: &str = \"std::fs::read\";\n\
         #[cfg(test)]\n\
         mod tests { fn fixture() { let _ = std::fs::read(\"/x\"); } }\n",
    );
    assert!(
        contains_prefix(&code, "std::fs::"),
        "the production call is still visible after blanking"
    );
    assert!(
        !contains_prefix(
            &blank_tests_and_comments("/// `std::fs::read`\nfn f() {}"),
            "std::fs::"
        ),
        "prose is not a call"
    );
    assert!(
        !contains_prefix("let _ = Defs::default();", "fs::"),
        "a word ending in `fs` is not the fs module"
    );
    assert!(
        contains_prefix("use std::fs as handy;", "use std::fs"),
        "an aliased import is still an import"
    );

    assert!(is_query_layer("src/features/hover.rs"));
    assert!(is_query_layer("src/analysis/query.rs"));
    assert!(!is_query_layer("src/base_db/io.rs"));
    assert!(!is_query_layer("src/features_support/lib.rs"));
}

// ----------------------------------------------------- layout ownership

/// The one module that owns the SDK's **root** layout: the platform directory
/// names, the `ets` directory, the kit index names and the package marker.
const SDK_ROOT_LAYOUT_OWNER: &str = "src/resolution/sdk.rs";

/// The SDK root-layout constants. `layer_guard` already pins the ambient
/// surface's areas/suffixes; these are the root-discovery half of the same
/// layout, and a second spelling would make two answers about where an SDK tree
/// lives.
const SDK_ROOT_LAYOUT_CONSTANTS: &[&str] = &[
    "OPENHARMONY_DIR",
    "HMS_DIR",
    "ETS_DIR",
    "PLATFORM_DIRS",
    "KIT_INDEX_NAMES",
    "SDK_PKG_FILE",
];

/// The one module that owns the project's on-disk layout spelling
/// (`src`, `resources`, `AppScope`).
const PROJECT_LAYOUT_OWNER: &str = "crates/hapx-project/src/layout.rs";

/// The layout constants whose names may not be re-spelled by a consumer.
const PROJECT_LAYOUT_CONSTANTS: &[&str] = &["SOURCE_ROOT_DIR", "RESOURCES_DIR", "APP_SCOPE_DIR"];

/// The resource layer's forwarder: its root functions must delegate to
/// `hapx-project`'s layout rather than recompute a path.
const RESOURCE_LAYOUT_FORWARDER: &str = "src/resources/discover.rs";

/// The resource declarations that must be defined once in the whole crate: the
/// classifier's group type and entry. A copy in a feature is a second resource
/// classifier, not a use of the owner.
const RESOURCE_DECLARATIONS: &[(&str, &str, &str)] = &[
    (
        "pub enum ResourceGroup",
        "src/resources/discover.rs",
        "the one classification of `element`/`media`/`profile` directories",
    ),
    (
        "pub fn classify(",
        "src/resources/discover.rs",
        "the one entry that classifies a path relative to a resource root",
    ),
];

/// The complete `pub enum ResourceKind` ledger for the whole crate.
///
/// The resource layer's identity kinds are owned by `resources/model.rs`. The
/// configuration layer has an independent `$type:` token vocabulary with the
/// same type name in `config_lang/schema/overlay.rs`; it is a different model
/// (seven `$kind` tokens, not the twelve element kinds) and is deliberately
/// not merged. Both declarations are recorded here so a **third** one — in a
/// feature, for example — is a red test, and a renamed/removed owner reddens
/// from the other direction.
const RESOURCE_KIND_DECLARATIONS: &[(&str, &str)] = &[
    (
        "src/config_lang/schema/overlay.rs",
        "the configuration `$type:` token vocabulary; it shares the identifier \
         but not the resource identity model",
    ),
    (
        "src/resources/model.rs",
        "the one resource-identity kind vocabulary",
    ),
];

/// `src/features/**` and `src/analysis/**` plus the rest of `src` must agree
/// with [`RESOURCE_KIND_DECLARATIONS`]: one declaration per recorded owner and
/// no third copy.
fn resource_kind_violations(sources: &[(String, String)]) -> Vec<String> {
    let sites = declaration_sites(sources, "pub enum ResourceKind", true);
    let found: Vec<&str> = sites.iter().map(|(path, _)| path.as_str()).collect();
    let expected: Vec<&str> = RESOURCE_KIND_DECLARATIONS
        .iter()
        .map(|(path, _)| *path)
        .collect();
    if found == expected {
        return Vec::new();
    }
    vec![format!(
        "`pub enum ResourceKind` is declared by exactly {:?}; found {:?} (a third \
         declaration is a second resource-kind vocabulary)",
        expected, sites
    )]
}

/// Every `pub const ALL … [ResourceKind]` list in `sources`, with the file that
/// declares it. The shared scanner blanks the `&'static` lifetime, so the two
/// halves of the declaration are matched on the same line.
fn resource_kind_list_files(sources: &[(String, String)]) -> Vec<String> {
    sources
        .iter()
        .filter(|(_, code)| {
            code.lines()
                .any(|line| line.contains("pub const ALL:") && line.contains("[ResourceKind]"))
        })
        .map(|(path, _)| path.clone())
        .collect()
}

/// The resource-kind list has one owner. A copy in a feature reddens; the
/// expected set is a literal so a moved list reddens too.
fn resource_kind_list_violations(sources: &[(String, String)]) -> Vec<String> {
    let found = resource_kind_list_files(sources);
    if found == vec!["src/resources/model.rs".to_string()] {
        return Vec::new();
    }
    vec![format!(
        "the enumerable `[ResourceKind]` list is declared once, in \
         `src/resources/model.rs`; found {found:?}"
    )]
}

/// The files that name `token` in their production code.
fn files_naming(sources: &[(String, String)], token: &str) -> Vec<String> {
    sources
        .iter()
        .filter(|(_, code)| contains_prefix(code, token))
        .map(|(path, _)| path.clone())
        .collect()
}

/// `(file, line)` of every production site that spells `declaration`.
///
/// `top_level_only` matches an item that starts at column 0 (a free function,
/// an enum, an inherent impl) instead of a same-named method indented inside an
/// `impl`, which is how `pub fn classify` stays distinct from `Workspace::classify`.
fn declaration_sites(
    sources: &[(String, String)],
    declaration: &str,
    top_level_only: bool,
) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for (path, code) in sources {
        for (index, line) in code.lines().enumerate() {
            let matches = if top_level_only {
                line.starts_with(declaration)
            } else {
                line.contains(declaration)
            };
            if matches {
                out.push((path.clone(), index + 1));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn the_sdk_and_resource_layouts_have_one_owner_each() {
    let lsp = production_sources(&crate_root(), &["src"]);

    let sdk_spellings = files_naming(&lsp, "OPENHARMONY_DIR");
    let sdk_owners: Vec<String> = SDK_ROOT_LAYOUT_CONSTANTS
        .iter()
        .flat_map(|constant| files_naming(&lsp, constant))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(
        sdk_owners,
        vec![SDK_ROOT_LAYOUT_OWNER],
        "the SDK root layout is owned by `resolution/sdk.rs`: a second spelling \
         of a platform/ets/kit/package directory would make two answers about \
         where an SDK tree lives ({sdk_spellings:?})"
    );

    let repo = production_sources(
        &repo_root(),
        &[
            "crates/hapx-project/src",
            "crates/arkts/lsp/src",
            "crates/hapx/src",
        ],
    );
    let project_layout_spellings: Vec<String> = PROJECT_LAYOUT_CONSTANTS
        .iter()
        .flat_map(|constant| files_naming(&repo, constant))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    assert_eq!(
        project_layout_spellings,
        vec![PROJECT_LAYOUT_OWNER],
        "the project layout (`src`/`resources`/`AppScope`) is spelled once, in \
         `crates/hapx-project/src/layout.rs`; a consumer that joins those names \
         itself is a second owner of the project's on-disk shape"
    );

    let forwarder = lsp
        .iter()
        .find(|(path, _)| path == RESOURCE_LAYOUT_FORWARDER)
        .map(|(_, code)| code.as_str())
        .expect("the resource layer's forwarder exists");
    for call in [
        "crate::project::layout::module_resource_root",
        "crate::project::layout::app_scope_resource_root",
    ] {
        assert!(
            forwarder.contains(call),
            "`{RESOURCE_LAYOUT_FORWARDER}` must forward to `{call}` instead of \
             recomputing the resource root"
        );
    }

    // Both checks read the **whole** crates's `src`, not only `resources/`:
    // a feature-side copy is the bypass the first review found. The helpers
    // below are the same ones the regression test exercises.
    let kind_violations = resource_kind_violations(&lsp);
    assert!(
        kind_violations.is_empty(),
        "the resource-kind vocabulary is declared only by its recorded owners; \
         a feature copy is a second vocabulary: {kind_violations:#?}"
    );
    let list_violations = resource_kind_list_violations(&lsp);
    assert!(
        list_violations.is_empty(),
        "the enumerable resource-kind list has one owner: {list_violations:#?}"
    );
    for (declaration, owner, reason) in RESOURCE_DECLARATIONS {
        let sites = declaration_sites(&lsp, declaration, true);
        let files: Vec<&str> = sites.iter().map(|(path, _)| path.as_str()).collect();
        assert_eq!(
            files,
            vec![*owner],
            "`{declaration}` is defined once, in `{owner}` ({reason}); a second \
             definition is the duplication this guard forbids: {sites:?}"
        );
    }
}

/// The layout guard's own contract, exercised through the **same helpers the
/// real test uses**: the two recorded owners pass, and a feature copy of either
/// the kind enum or the kind list fails. This is the regression for the
/// first-review bypass where the real source set stopped at `resources/`.
#[test]
fn the_layout_guard_rejects_a_second_spelling() {
    let mut sources = vec![
        (
            "src/config_lang/schema/overlay.rs".to_string(),
            "pub enum ResourceKind { Media }\n".to_string(),
        ),
        (
            "src/resources/model.rs".to_string(),
            "pub enum ResourceKind { String }\npub const ALL: &'static [ResourceKind] = &[];\n"
                .to_string(),
        ),
    ];
    assert!(resource_kind_violations(&sources).is_empty());
    assert!(resource_kind_list_violations(&sources).is_empty());

    sources.push((
        "src/features/hover.rs".to_string(),
        "pub enum ResourceKind { Probe }\n".to_string(),
    ));
    let kind = resource_kind_violations(&sources);
    assert!(
        kind.iter()
            .any(|line| line.contains("src/features/hover.rs")),
        "a feature copy must be reported by the same helper the real guard calls: {kind:?}"
    );
    assert!(
        resource_kind_list_violations(&sources).is_empty(),
        "the enum copy alone does not create a second list"
    );

    sources.push((
        "src/features/resource.rs".to_string(),
        "pub const ALL: &'static [ResourceKind] = &[];\n".to_string(),
    ));
    let lists = resource_kind_list_violations(&sources);
    assert!(
        lists
            .iter()
            .any(|line| line.contains("src/features/resource.rs")),
        "a feature copy of the kind list must be reported too: {lists:?}"
    );
}

// -------------------------------------------------- semantic rule owners

/// One rule symbol: the declaration spelling, its one owning module, and why
/// the module owns it.
struct RuleSymbol {
    declaration: &'static str,
    owner: &'static str,
    reason: &'static str,
    /// Whether the declaration is a top-level item (column 0) rather than a
    /// member indented inside an inherent `impl`.
    top_level: bool,
}

/// The public declarations of the three rules a feature is most likely to
/// re-implement. Each is checked to exist exactly once, in [`owner`].
const RULE_DECLARATIONS: &[RuleSymbol] = &[
    RuleSymbol {
        declaration: "pub enum OverloadReason {",
        owner: "src/analysis/ty/overload.rs",
        reason: "the fail-closed reasons of the one overload selection",
        top_level: true,
    },
    RuleSymbol {
        declaration: "pub struct OverloadBudget {",
        owner: "src/analysis/ty/overload.rs",
        reason: "the one overload candidate/relation budget",
        top_level: true,
    },
    RuleSymbol {
        declaration: "pub fn select(",
        owner: "src/analysis/ty/overload.rs",
        reason: "the one overload candidate selection",
        top_level: true,
    },
    RuleSymbol {
        declaration: "pub fn rank_shapes(",
        owner: "src/analysis/ty/overload.rs",
        reason: "the one overload arity/shape ranking, shared with the SDK surface",
        top_level: true,
    },
    RuleSymbol {
        declaration: "pub enum NarrowReason {",
        owner: "src/analysis/ty/narrowing.rs",
        reason: "the fail-closed reasons of the one type narrowing",
        top_level: true,
    },
    RuleSymbol {
        declaration: "pub struct NarrowBudget {",
        owner: "src/analysis/ty/narrowing.rs",
        reason: "the one narrowing member budget",
        top_level: true,
    },
    RuleSymbol {
        declaration: "pub fn narrow(",
        owner: "src/analysis/ty/narrowing.rs",
        reason: "the one type narrowing entry",
        top_level: true,
    },
    RuleSymbol {
        declaration: "pub fn short_circuit_ty(",
        owner: "src/analysis/ty/narrowing.rs",
        reason: "the one short-circuit type rule beside narrowing",
        top_level: true,
    },
    RuleSymbol {
        declaration: "pub enum ImportTier {",
        owner: "src/analysis/imports/candidates.rs",
        reason: "the one import candidate tier vocabulary",
        top_level: true,
    },
    RuleSymbol {
        declaration: "pub const ORDER: [ImportTier; 7]",
        owner: "src/analysis/imports/candidates.rs",
        reason: "the one tier ordering the candidate pass and the client sort read",
        top_level: false,
    },
    RuleSymbol {
        declaration: "pub const fn rank(self) -> u8",
        owner: "src/analysis/imports/candidates.rs",
        reason: "the one numeric rank projected into the completion `sortText`",
        top_level: false,
    },
    RuleSymbol {
        declaration: "pub fn select_candidates(",
        owner: "src/analysis/imports/candidates.rs",
        reason: "the one filter/rank/dedup pass named-clause and auto-import both read",
        top_level: true,
    },
];

/// The inherent impls of the rule types: a consumer needs no second inherent
/// impl, and one would be a second place the rule's vocabulary can grow.
const RULE_IMPLS: &[RuleSymbol] = &[
    RuleSymbol {
        declaration: "impl OverloadReason {",
        owner: "src/analysis/ty/overload.rs",
        reason: "the rule's stable reason words",
        top_level: true,
    },
    RuleSymbol {
        declaration: "impl OverloadBudget {",
        owner: "src/analysis/ty/overload.rs",
        reason: "the budget's only spend/construct behaviour",
        top_level: true,
    },
    RuleSymbol {
        declaration: "impl NarrowReason {",
        owner: "src/analysis/ty/narrowing.rs",
        reason: "the rule's stable reason words",
        top_level: true,
    },
    RuleSymbol {
        declaration: "impl NarrowBudget {",
        owner: "src/analysis/ty/narrowing.rs",
        reason: "the budget's only spend/construct behaviour",
        top_level: true,
    },
    RuleSymbol {
        declaration: "impl ImportTier {",
        owner: "src/analysis/imports/candidates.rs",
        reason: "the tier order, rank and tier derivation",
        top_level: true,
    },
];

#[test]
fn the_overload_narrowing_and_import_rules_have_one_definition() {
    let sources = production_sources(&crate_root(), &["src"]);
    let mut violations = Vec::new();
    for symbol in RULE_DECLARATIONS.iter().chain(RULE_IMPLS) {
        let sites = declaration_sites(&sources, symbol.declaration, symbol.top_level);
        let files: Vec<&str> = sites.iter().map(|(path, _)| path.as_str()).collect();
        if files != vec![symbol.owner] {
            violations.push(format!(
                "`{}` must be defined once, in `{}` ({}); found {:?}",
                symbol.declaration, symbol.owner, symbol.reason, sites
            ));
        }
    }
    assert!(
        violations.is_empty(),
        "a consumer may not re-implement the overload/narrowing/import-ordering \
         rules; route the answer through the owning analysis module instead: \
         {violations:#?}"
    );

    // The owners stay reachable through their layer's re-export, so a consumer
    // has a public path to the one rule and no reason to spell a copy.
    for (layer, entries, names) in [
        (
            "src/analysis/ty/mod.rs",
            "pub use overload::",
            &["OverloadBudget", "OverloadReason", "rank_shapes", "select"][..],
        ),
        (
            "src/analysis/ty/mod.rs",
            "pub use narrowing::",
            &["NarrowBudget", "NarrowReason", "narrow"][..],
        ),
        (
            "src/analysis/imports/mod.rs",
            "pub use candidates::",
            &["ImportTier", "select_candidates"][..],
        ),
    ] {
        let code = sources
            .iter()
            .find(|(path, _)| path == layer)
            .map(|(_, code)| code.as_str())
            .unwrap_or_else(|| panic!("{layer} exists"));
        assert!(
            code.contains(entries),
            "`{layer}` must keep re-exporting the owning rule"
        );
        for name in names {
            assert!(
                code.contains(name),
                "`{layer}` must re-export `{name}`; a consumer that cannot reach \
                 the owner would be tempted to write a second copy"
            );
        }
    }
}

/// The rule guard's own contract: two declarations are two sites even when one
/// is in a consumer, and an inherent impl outside the owner is visible.
#[test]
fn the_rule_guard_sees_a_second_declaration_and_a_consumer_impl() {
    let sources = vec![
        (
            "src/analysis/ty/overload.rs".to_string(),
            "pub enum OverloadReason { NoMatch }\nimpl OverloadReason { fn reason() {} }\n"
                .to_string(),
        ),
        (
            "src/features/hover.rs".to_string(),
            "pub enum OverloadReason { Copy }\nimpl OverloadReason { fn reason() {} }\n"
                .to_string(),
        ),
    ];
    assert_eq!(
        declaration_sites(&sources, "pub enum OverloadReason {", true),
        vec![
            ("src/analysis/ty/overload.rs".to_string(), 1),
            ("src/features/hover.rs".to_string(), 1),
        ]
    );
    assert_eq!(
        declaration_sites(&sources, "impl OverloadReason {", true).len(),
        2,
        "a consumer impl is a second implementation, not a use"
    );
}

// ----------------------------------------------- adapter dependencies

/// The module that declares the analysis layer's public module tree.
const ANALYSIS_MODULES_OWNER: &str = "src/analysis/mod.rs";

/// The adapter roots: the command layer, the query adapter and the editor
/// adapter that links the analysis crate.
const ADAPTER_ROOTS: &[&str] = &[
    "crates/hapx/src/commands",
    "crates/hapx/src/code",
    "crates/hapx/src/lsp",
    "editors/zed-arkts/src",
];

/// The analysis modules an adapter may name, each with the reason it is part of
/// the facade rather than an internal implementation module.
const ADAPTER_ALLOWED_ANALYSIS_MODULES: &[(&str, &str)] = &[
    (
        "host",
        "the snapshot/host session API a command builds to load a project",
    ),
    ("loader", "the load-budget value the host constructor takes"),
    (
        "check",
        "the batch-check profile/stage vocabulary shared with `hapx check`",
    ),
    (
        "diagnostics",
        "the protocol-free diagnostic code/severity model the renderer projects",
    ),
];

/// The public module names declared by `analysis/mod.rs`.
fn analysis_public_modules(source: &str) -> BTreeSet<String> {
    source
        .lines()
        .filter_map(|line| {
            line.trim()
                .strip_prefix("pub mod ")
                .and_then(|rest| rest.strip_suffix(';'))
                .map(|name| name.trim().to_string())
        })
        .filter(|name| !name.is_empty())
        .collect()
}

/// Skip ASCII whitespace, newlines included, so `analysis::\n ty` is still one
/// path and `analysis` followed by `as` across a line break is still an alias.
fn skip_whitespace(code: &str, mut at: usize) -> usize {
    while at < code.len() && code.as_bytes()[at].is_ascii_whitespace() {
        at += 1;
    }
    at
}

/// The identifier starting at `at`, and the offset just past it.
fn identifier_at(code: &str, at: usize) -> (&str, usize) {
    let mut end = at;
    while end < code.len() {
        let character = code[end..].chars().next().expect("a char boundary");
        if !is_identifier_char(character) {
            break;
        }
        end += character.len_utf8();
    }
    (&code[at..end], end)
}

/// The 1-based line of `offset`.
fn line_at(code: &str, offset: usize) -> usize {
    code[..offset].bytes().filter(|byte| *byte == b'\n').count() + 1
}

/// The body of the brace group whose `{` is at `brace`, when it closes.
fn group_body(code: &str, brace: usize) -> Option<&str> {
    let mut depth = 1usize;
    let mut at = brace + 1;
    while at < code.len() {
        match code.as_bytes()[at] {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&code[brace + 1..at]);
                }
            }
            _ => {}
        }
        at += 1;
    }
    None
}

/// Collapse a group body's whitespace so `ty::\n TyId` is one path and a
/// newline cannot hide a module name.
fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The rules and the violation sink shared by the adapter scanner helpers.
struct AdapterRules<'a> {
    modules: &'a BTreeSet<String>,
    allowed: &'a [&'a str],
    violations: &'a mut Vec<String>,
}

/// The adapter sources that name an internal analysis module.
///
/// The scan is anchored at `arkts_lsp::analysis`, not at any identifier called
/// `analysis`: a local variable, a `crate::analysis` module and another
/// crate's `analysis` path are not dependencies on this crate's analysis layer.
/// From the anchor it follows the path itself — skipping whitespace, including
/// newlines — so `analysis::\n ty`, a group import, `self`/`self as alias`,
/// `*`, and `arkts_lsp::analysis as alias` are all seen. A group import under
/// `arkts_lsp::{…}` is walked at its top level, so `arkts_lsp::{analysis::ty}`
/// cannot hide the path either.
fn adapter_violations(
    sources: &[(String, String)],
    modules: &BTreeSet<String>,
    allowed: &[&str],
) -> Vec<String> {
    let mut violations = Vec::new();
    for (path, code) in sources {
        let mut rules = AdapterRules {
            modules,
            allowed,
            violations: &mut violations,
        };
        let mut from = 0;
        while let Some(found) = code[from..].find("arkts_lsp") {
            let at = from + found;
            from = at + "arkts_lsp".len();
            if code[..at]
                .chars()
                .next_back()
                .is_some_and(is_identifier_char)
            {
                continue;
            }
            if code[from..].chars().next().is_some_and(is_identifier_char) {
                continue;
            }
            let after = skip_whitespace(code, at + "arkts_lsp".len());
            // `arkts_lsp as l` is a legal crate alias: the alias declaration
            // itself names no analysis module. The alias is recorded below and
            // its `l::analysis::<module>` uses are checked like the direct path.
            if identifier_at(code, after).0 == "as" {
                continue;
            }
            if !code[after..].starts_with("::") {
                continue;
            }
            let item_at = skip_whitespace(code, after + 2);
            if code[item_at..].starts_with('{') {
                if let Some(body) = group_body(code, item_at) {
                    scan_arkts_lsp_group(path, code, item_at + 1, body, "arkts_lsp", &mut rules);
                }
                continue;
            }
            let (name, after_name) = identifier_at(code, item_at);
            if name != "analysis" {
                continue;
            }
            scan_analysis_at(path, code, at, after_name, "arkts_lsp", &mut rules);
        }
        for alias in crate_aliases(code) {
            scan_alias_usage(path, code, &alias, &mut rules);
        }
    }
    violations
}

/// The aliases bound by `use arkts_lsp as <alias>;` or
/// `use arkts_lsp::{self as <alias>, …};` in this source.
///
/// The alias is legal; only its `alias::analysis::<module>` uses carry the
/// dependency the guard forbids.
fn crate_aliases(code: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let mut from = 0;
    while let Some(found) = code[from..].find("arkts_lsp") {
        let at = from + found;
        from = at + "arkts_lsp".len();
        if code[..at]
            .chars()
            .next_back()
            .is_some_and(is_identifier_char)
            || code[from..].chars().next().is_some_and(is_identifier_char)
        {
            continue;
        }
        let after = skip_whitespace(code, at + "arkts_lsp".len());
        if identifier_at(code, after).0 == "as" {
            let alias_at = skip_whitespace(code, after + "as".len());
            let (alias, end) = identifier_at(code, alias_at);
            if !alias.is_empty() {
                out.insert(alias.to_string());
                from = end;
            }
            continue;
        }
        if !code[after..].starts_with("::") {
            continue;
        }
        let item_at = skip_whitespace(code, after + 2);
        if code[item_at..].starts_with('{')
            && let Some(body) = group_body(code, item_at)
        {
            collect_group_self_aliases(body, &mut out);
        }
    }
    out
}

/// Record the top-level `self as <alias>` entries of an
/// `arkts_lsp::{ … }` group. A nested `analysis::{self as a}` is not a crate
/// alias (and is rejected where it appears).
fn collect_group_self_aliases(body: &str, out: &mut BTreeSet<String>) {
    let mut index = 0;
    let mut depth = 0usize;
    while index < body.len() {
        let character = body[index..].chars().next().expect("a char boundary");
        match character {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            character if depth == 0 && is_identifier_char(character) => {
                let (word, end) = identifier_at(body, index);
                if word == "self" {
                    let as_at = skip_whitespace(body, end);
                    if identifier_at(body, as_at).0 == "as" {
                        let alias_at = skip_whitespace(body, as_at + "as".len());
                        let (alias, alias_end) = identifier_at(body, alias_at);
                        if !alias.is_empty() {
                            out.insert(alias.to_string());
                            index = alias_end;
                            continue;
                        }
                    }
                }
                index = end;
                continue;
            }
            _ => {}
        }
        index += character.len_utf8();
    }
}

/// Check the `analysis` uses reached through a recorded crate alias.
fn scan_alias_usage(path: &str, code: &str, alias: &str, rules: &mut AdapterRules<'_>) {
    let mut from = 0;
    while let Some(found) = code[from..].find(alias) {
        let at = from + found;
        from = at + alias.len();
        if code[..at]
            .chars()
            .next_back()
            .is_some_and(is_identifier_char)
            || code[from..].chars().next().is_some_and(is_identifier_char)
        {
            continue;
        }
        let after = skip_whitespace(code, at + alias.len());
        if !code[after..].starts_with("::") {
            continue;
        }
        let item_at = skip_whitespace(code, after + 2);
        if code[item_at..].starts_with('{') {
            if let Some(body) = group_body(code, item_at) {
                scan_arkts_lsp_group(path, code, item_at + 1, body, alias, rules);
            }
            continue;
        }
        let (name, after_name) = identifier_at(code, item_at);
        if name != "analysis" {
            continue;
        }
        scan_analysis_at(path, code, at, after_name, alias, rules);
    }
}

/// Walk the top level of an `arkts_lsp::{ … }` group.
///
/// Nested braces are skipped so `arkts_lsp::{analysis::{self as a}}` is judged
/// by [`scan_analysis_at`] (which sees the nested `self`), while a top-level
/// `self`/`*` is a crate-root alias/glob.
fn scan_arkts_lsp_group(
    path: &str,
    code: &str,
    body_start: usize,
    body: &str,
    prefix: &str,
    rules: &mut AdapterRules<'_>,
) {
    let mut index = 0;
    let mut depth = 0usize;
    while index < body.len() {
        let character = body[index..].chars().next().expect("a char boundary");
        match character {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            '*' if depth == 0 => {
                rules.violations.push(format!(
                    "{path}:{}: `{prefix}::{{*}}` hides the dependency",
                    line_at(code, body_start)
                ));
                return;
            }
            character if depth == 0 && is_identifier_char(character) => {
                let (word, end) = identifier_at(body, index);
                if word == "self" {
                    // `self as <alias>` is a legal crate alias; record it and
                    // skip the alias name, not the rest of the group.
                    let as_at = skip_whitespace(body, end);
                    if identifier_at(body, as_at).0 == "as" {
                        let alias_at = skip_whitespace(body, as_at + "as".len());
                        let (_, alias_end) = identifier_at(body, alias_at);
                        index = alias_end;
                        continue;
                    }
                    index = end;
                    continue;
                }
                if word == "analysis" {
                    scan_analysis_at(
                        path,
                        code,
                        body_start + index,
                        body_start + end,
                        prefix,
                        rules,
                    );
                }
                index = end;
                continue;
            }
            _ => {}
        }
        index += character.len_utf8();
    }
}

/// Judge one `analysis` token that is already anchored to `arkts_lsp`.
fn scan_analysis_at(
    path: &str,
    code: &str,
    analysis_at: usize,
    after_name: usize,
    prefix: &str,
    rules: &mut AdapterRules<'_>,
) {
    let line = line_at(code, analysis_at);
    let after = skip_whitespace(code, after_name);
    if code[after..].starts_with("::") {
        let item_at = skip_whitespace(code, after + 2);
        if code[item_at..].starts_with('*') {
            rules.violations.push(format!(
                "{path}:{line}: `{prefix}::analysis::*` hides the dependency"
            ));
            return;
        }
        if code[item_at..].starts_with('{') {
            let Some(body) = group_body(code, item_at) else {
                return;
            };
            let body = collapse_whitespace(body);
            if contains_path(&body, "self") {
                rules.violations.push(format!(
                    "{path}:{line}: `{prefix}::analysis::{{self …}}` binds the module root"
                ));
                return;
            }
            if body.contains('*') {
                rules.violations.push(format!(
                    "{path}:{line}: `{prefix}::analysis::{{*}}` hides the dependency"
                ));
                return;
            }
            for module in rules.modules {
                if rules.allowed.contains(&module.as_str()) {
                    continue;
                }
                if contains_path(&body, module) {
                    rules.violations.push(format!(
                        "{path}:{line}: `{prefix}::analysis::{{{module}, …}}`"
                    ));
                }
            }
            return;
        }
        let (name, _) = identifier_at(code, item_at);
        if rules.modules.contains(name) && !rules.allowed.contains(&name) {
            rules
                .violations
                .push(format!("{path}:{line}: `{prefix}::analysis::{name}`"));
        }
        return;
    }
    if identifier_at(code, after).0 == "as" {
        rules.violations.push(format!(
            "{path}:{line}: `{prefix}::analysis as` binds the module root"
        ));
        return;
    }
    rules.violations.push(format!(
        "{path}:{line}: `{prefix}::analysis` is imported as a module; name a \
         facade module or a root re-export"
    ));
}

#[test]
fn command_and_editor_adapters_do_not_reach_into_analysis_internals() {
    let module_code = source_code(&crate_root().join(ANALYSIS_MODULES_OWNER))
        .expect("the analysis module tree is readable")
        .code()
        .to_string();
    let modules = analysis_public_modules(&module_code);
    assert!(
        modules.contains("ty") && modules.contains("imports") && modules.contains("body"),
        "the analysis module scan must still see the internal module tree: {modules:?}"
    );

    let allowed: Vec<&str> = ADAPTER_ALLOWED_ANALYSIS_MODULES
        .iter()
        .map(|(module, _)| *module)
        .collect();
    let stale: Vec<&str> = allowed
        .iter()
        .copied()
        .filter(|module| !modules.contains(*module))
        .collect();
    assert!(
        stale.is_empty(),
        "the adapter allowlist names an analysis module that no longer exists; \
         delete the stale entry: {stale:?}"
    );

    let adapters = production_sources(&repo_root(), ADAPTER_ROOTS);
    let violations = adapter_violations(&adapters, &modules, &allowed);
    assert!(
        violations.is_empty(),
        "command/editor adapters consume the analysis facade (`host`, `loader`, \
         `check`, `diagnostics` and the layer's root re-exports), not its \
         internal modules; route the read through a facade entry instead of \
         widening this allowlist: {violations:#?}"
    );
}

/// The adapter guard's own contract: only paths anchored at
/// `arkts_lsp::analysis` are dependencies. A local variable named `analysis`,
/// `crate::analysis` and another crate's `analysis` path pass; a direct
/// internal path, group import, alias, glob and newline-split path fail.
#[test]
fn the_adapter_guard_reads_code_and_sees_group_imports() {
    let modules: BTreeSet<String> = ["host", "loader", "check", "ty", "body", "imports"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let allowed = ["host", "loader", "check", "diagnostics"];

    let allowed_usage = vec![
        (
            "crates/hapx/src/code/native.rs".to_string(),
            blank_tests_and_comments(
                "use arkts_lsp::analysis::{AnalysisHost, loader::LoadBudget};\n\
                 // analysis::ty is mentioned here, but prose is not a dependency\n\
                 fn f() { let _ = arkts_lsp::analysis::host::WatchedChange; }\n",
            ),
        ),
        (
            "crates/hapx/src/commands/check.rs".to_string(),
            "fn local() { let analysis = 1u32; let _ = analysis as u64; }\n".to_string(),
        ),
        (
            "crates/hapx/src/commands/check.rs".to_string(),
            "use crate::analysis::ty::TyId;\n".to_string(),
        ),
        (
            "crates/hapx/src/commands/check.rs".to_string(),
            "use other::analysis as a;\n".to_string(),
        ),
        (
            "crates/hapx/src/commands/check.rs".to_string(),
            "use arkts_lsp as l;\n".to_string(),
        ),
        (
            "crates/hapx/src/commands/check.rs".to_string(),
            "use arkts_lsp as l;\nuse l::analysis::host::AnalysisHost;\n".to_string(),
        ),
        (
            "crates/hapx/src/commands/check.rs".to_string(),
            "use arkts_lsp::{self as l};\nuse l::analysis::host::AnalysisHost;\n".to_string(),
        ),
    ];
    assert!(
        adapter_violations(&allowed_usage, &modules, &allowed).is_empty(),
        "a local variable/`as` cast, `crate::analysis` and another crate's \
         `analysis` path are not dependencies on `arkts_lsp::analysis`"
    );

    let direct = vec![(
        "crates/hapx/src/commands/check.rs".to_string(),
        "use arkts_lsp::analysis::ty::TyId;\n".to_string(),
    )];
    assert_eq!(
        adapter_violations(&direct, &modules, &allowed),
        vec!["crates/hapx/src/commands/check.rs:1: `arkts_lsp::analysis::ty`".to_string()]
    );

    let grouped = vec![(
        "crates/hapx/src/code/native.rs".to_string(),
        "use arkts_lsp::analysis::{host::AnalysisHost, imports::ImportTier};\n".to_string(),
    )];
    let found = adapter_violations(&grouped, &modules, &allowed);
    assert!(
        found.iter().any(|line| line.contains("analysis::{imports")),
        "a group import must not smuggle an internal module past the path scan: {found:?}"
    );

    let self_alias = vec![(
        "crates/hapx/src/commands/check.rs".to_string(),
        "use arkts_lsp::analysis::{self as a};\nuse a::ty::TyId;\n".to_string(),
    )];
    let found = adapter_violations(&self_alias, &modules, &allowed);
    assert!(
        found
            .iter()
            .any(|line| line.contains("analysis::{self") && line.contains("binds")),
        "`analysis::{{self as a}}` must be rejected, not resolved later: {found:?}"
    );

    let glob = vec![(
        "crates/hapx/src/commands/check.rs".to_string(),
        "use arkts_lsp::analysis::{*};\n".to_string(),
    )];
    let found = adapter_violations(&glob, &modules, &allowed);
    assert!(
        found.iter().any(|line| line.contains("analysis::{*}")),
        "`analysis::{{*}}` must be rejected: {found:?}"
    );

    let split = vec![(
        "crates/hapx/src/commands/check.rs".to_string(),
        "use arkts_lsp::analysis::\n    ty::TyId;\n".to_string(),
    )];
    let found = adapter_violations(&split, &modules, &allowed);
    assert!(
        found.iter().any(|line| line.contains("analysis::ty")),
        "a newline between `analysis::` and the module must not hide the path: {found:?}"
    );

    let root_alias = vec![(
        "crates/hapx/src/commands/check.rs".to_string(),
        "use arkts_lsp::analysis as a;\nuse a::ty::TyId;\n".to_string(),
    )];
    let found = adapter_violations(&root_alias, &modules, &allowed);
    assert!(
        found
            .iter()
            .any(|line| line.contains("arkts_lsp::analysis as")),
        "aliasing the analysis root must be rejected: {found:?}"
    );

    let outer_group = vec![(
        "crates/hapx/src/commands/check.rs".to_string(),
        "use arkts_lsp::{base_db, analysis::ty::TyId};\n".to_string(),
    )];
    let found = adapter_violations(&outer_group, &modules, &allowed);
    assert!(
        found
            .iter()
            .any(|line| line.contains("arkts_lsp::analysis::ty")),
        "a nested `analysis` entry inside `arkts_lsp::{{…}}` must be seen: {found:?}"
    );

    let crate_alias = vec![(
        "crates/hapx/src/commands/check.rs".to_string(),
        "use arkts_lsp as l;\nuse l::analysis::ty::TyId;\n".to_string(),
    )];
    let found = adapter_violations(&crate_alias, &modules, &allowed);
    assert!(
        found.iter().any(|line| line.contains("l::analysis::ty")),
        "an internal module reached through a legal crate alias must be rejected: {found:?}"
    );

    let crate_alias_group = vec![(
        "crates/hapx/src/commands/check.rs".to_string(),
        "use arkts_lsp as l;\nuse l::{analysis::ty::TyId};\n".to_string(),
    )];
    let found = adapter_violations(&crate_alias_group, &modules, &allowed);
    assert!(
        found.iter().any(|line| line.contains("l::analysis::ty")),
        "a nested group through a legal crate alias must be seen: {found:?}"
    );

    let crate_alias_self = vec![(
        "crates/hapx/src/commands/check.rs".to_string(),
        "use arkts_lsp::{self as l};\nuse l::analysis::ty::TyId;\n".to_string(),
    )];
    let found = adapter_violations(&crate_alias_self, &modules, &allowed);
    assert!(
        found.iter().any(|line| line.contains("l::analysis::ty")),
        "a crate alias declared through `{{self as l}}` must still be checked: {found:?}"
    );
}
