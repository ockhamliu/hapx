//! Query projections over the shared fixture project and small in-memory
//! indexes: segment-exact completion, all-variant definition, hover, and
//! `resource-missing` diagnostics.
//!
//! Every query takes a [`ResourceVisibility`]; the visibility here is built
//! over an **empty** dependency graph, which is exactly the pre- scoped
//! answer — current module plus `AppScope` — so these tests keep proving the
//! per-module scoping while the dependency-merged shape is covered by
//! `resource_visibility.rs` and `resource_dependency_queries.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::config_lang::{ConfigDialect, ConfigDocument, ConfigRole};
use arkts_lsp::resources::{
    ResourceDependencies, ResourceIndex, ResourceInputs, ResourceLimits, ResourceRoot,
    ResourceScope, ResourceVisibility, build_index, config_diagnostics, r_calls_in, r_completion,
    r_definition, r_diagnostics, r_hover,
};
use arkts_lsp::syntax::parse;
use arkts_lsp::text::TextPosition;

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/resources")
}

fn walk(
    dir: &Path,
    root: &Path,
    files: &mut BTreeMap<PathBuf, Arc<str>>,
    directories: &mut BTreeSet<PathBuf>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Ok(relative) = path.strip_prefix(root) {
                directories.insert(relative.to_path_buf());
            }
            walk(&path, root, files, directories);
        } else {
            let text = std::fs::read(&path)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            files.insert(path, Arc::from(text.as_str()));
        }
    }
}

fn fixture_inputs() -> ResourceInputs {
    let project = fixture_dir();
    let roots = vec![
        ResourceRoot {
            dir: project.join("entry/src/main/resources"),
            scope: ResourceScope::Module("entry".to_string()),
        },
        ResourceRoot {
            dir: project.join("AppScope/resources"),
            scope: ResourceScope::AppScope,
        },
    ];
    let mut files = BTreeMap::new();
    let mut directories = BTreeSet::new();
    for root in &roots {
        walk(&root.dir, &root.dir, &mut files, &mut directories);
    }
    ResourceInputs {
        roots,
        files,
        directories,
        degraded: Vec::new(),
        sys: None,
    }
}

fn fixture_index() -> ResourceIndex {
    build_index(&fixture_inputs(), &ResourceLimits::default())
}

fn memory_index(files: &[(&str, &str)]) -> ResourceIndex {
    let inputs = ResourceInputs {
        roots: vec![ResourceRoot {
            dir: PathBuf::from("r"),
            scope: ResourceScope::Module("entry".to_string()),
        }],
        files: files
            .iter()
            .map(|(path, text)| (PathBuf::from(path), Arc::from(*text)))
            .collect(),
        directories: BTreeSet::from([PathBuf::from("base/element")]),
        degraded: Vec::new(),
        sys: None,
    };
    build_index(&inputs, &ResourceLimits::default())
}

fn calls(source: &str) -> Vec<arkts_lsp::resources::RCall> {
    r_calls_in(&parse(source).green, TextPosition::new(0))
}

fn caret_after(source: &str, needle: &str) -> TextPosition {
    TextPosition::new((source.find(needle).expect("needle") + needle.len()) as u32)
}

/// The scoped answer over an **empty** dependency graph: current module plus
/// `AppScope`, the exact pre-dependency visibility.
fn visibility<'a>(index: &'a ResourceIndex, module: Option<&str>) -> ResourceVisibility<'a> {
    ResourceVisibility::new(
        index,
        &ResourceDependencies::default(),
        module,
        &ResourceLimits::default(),
    )
}

#[test]
fn completion_is_segment_exact() {
    let index = fixture_index();
    let source = "const x = $r('app.string.ap');";
    let calls = calls(source);
    let outcome = r_completion(
        &visibility(&index, Some("entry")),
        &calls,
        caret_after(source, "app.string.ap"),
        &ResourceLimits::default(),
    );
    assert!(outcome.items.iter().any(|item| item.label == "app_name"));
    assert_eq!(&source[outcome.replace], "ap");
    assert!(!outcome.is_incomplete, "degraded: {:?}", outcome.degraded);
}

#[test]
fn completion_after_the_final_dot_replaces_an_empty_range() {
    let index = fixture_index();
    let source = "const x = $r('app.string.');";
    let calls = calls(source);
    let outcome = r_completion(
        &visibility(&index, Some("entry")),
        &calls,
        caret_after(source, "app.string."),
        &ResourceLimits::default(),
    );
    assert!(outcome.items.iter().any(|item| item.label == "app_name"));
    assert!(outcome.replace.is_empty());
    assert_eq!(outcome.replace.start(), caret_after(source, "app.string."));
}

#[test]
fn a_closed_resource_literal_does_not_expand_a_segment_boundary() {
    let index = fixture_index();
    let source = "const x = $r('app.string.app_name');";
    for caret in [
        source.find("app.string").expect("the namespace"),
        source.find("app.string").expect("the namespace") + "app.".len(),
        source.find("app_name").expect("the key"),
    ] {
        let calls = calls(source);
        let outcome = r_completion(
            &visibility(&index, Some("entry")),
            &calls,
            TextPosition::new(caret as u32),
            &ResourceLimits::default(),
        );
        assert!(
            outcome.items.is_empty(),
            "a closed literal must not expand at a segment boundary: {outcome:?}"
        );
    }
}

#[test]
fn completion_insert_text_escapes_the_literal_quote() {
    let index = memory_index(&[(
        "r/base/element/string.json",
        "{ \"string\": [ { \"name\": \"it's\", \"value\": \"v\" } ] }",
    )]);
    let source = "const x = $r('app.string.it');";
    let calls = calls(source);
    let outcome = r_completion(
        &visibility(&index, Some("entry")),
        &calls,
        caret_after(source, "app.string.it"),
        &ResourceLimits::default(),
    );
    let item = outcome
        .items
        .iter()
        .find(|item| item.label == "it's")
        .expect("escaped candidate");
    assert_eq!(item.insert_text, "it\\'s");
}

#[test]
fn a_completion_budget_is_reported() {
    let index = memory_index(&[(
        "r/base/element/string.json",
        "{ \"string\": [ { \"name\": \"a1\", \"value\": \"v\" }, { \"name\": \"a2\", \"value\": \"v\" } ] }",
    )]);
    let source = "const x = $r('app.string.a');";
    let calls = calls(source);
    let limits = ResourceLimits {
        max_completions: 1,
        ..ResourceLimits::default()
    };
    let outcome = r_completion(
        &visibility(&index, Some("entry")),
        &calls,
        caret_after(source, "app.string.a"),
        &limits,
    );
    assert_eq!(outcome.items.len(), 1);
    assert!(outcome.is_incomplete);
    assert!(!outcome.degraded.is_empty());
}

#[test]
fn definition_returns_every_variant_with_exact_name_ranges() {
    let index = fixture_index();
    let source = "const x = $r('app.string.app_name');";
    let calls = calls(source);
    let outcome = r_definition(
        &visibility(&index, Some("entry")),
        &calls,
        caret_after(source, "app.string.app_name"),
    )
    .expect("definition");
    assert_eq!(outcome.targets.len(), 3);
    // Merge order: the **whole** current module first — `base`,
    // then its qualifier variants — and `AppScope` last. A nearer scope's
    // qualifier is never pushed behind a farther scope's `base`, which is what
    // makes "nearest scope wins" the rule for `resolve` as well as for listing.
    assert!(outcome.targets[0].variant.is_none());
    assert!(outcome.targets[0].file.to_string_lossy().contains("entry/"));
    assert_eq!(outcome.targets[1].variant.as_deref(), Some("en_US"));
    assert!(outcome.targets[1].file.to_string_lossy().contains("entry/"));
    assert!(outcome.targets[2].variant.is_none());
    assert!(
        outcome.targets[2]
            .file
            .to_string_lossy()
            .contains("AppScope/")
    );
    for target in &outcome.targets {
        let text = std::fs::read_to_string(&target.file).expect("declaration file");
        let start = usize::from(target.range.start());
        let end = usize::from(target.range.end());
        assert_eq!(
            &text[start..end],
            "app_name",
            "in {}",
            target.file.display()
        );
    }
}

#[test]
fn hover_describes_the_declaration() {
    let index = fixture_index();
    let source = "const x = $r('app.string.app_name');";
    let calls = calls(source);
    let outcome = r_hover(
        &visibility(&index, Some("entry")),
        &calls,
        caret_after(source, "app.string.app_name"),
    )
    .expect("hover");
    assert!(outcome.markdown.contains("app.string.app_name"));
    assert!(outcome.markdown.contains("kind: `string`"));
    assert!(outcome.markdown.contains("My App"));
    assert!(outcome.markdown.contains("variant: base"));
    assert!(outcome.markdown.contains("variants: 3"));
}

#[test]
fn a_missing_r_reference_is_diagnosed_with_its_literal_range() {
    let index = fixture_index();
    let source = "const x = $r('app.string.gone');";
    let calls = calls(source);
    let diagnostics = r_diagnostics(
        &visibility(&index, Some("entry")),
        &calls,
        &ResourceLimits::default(),
    );
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code, "resource-missing");
    assert_eq!(diagnostics[0].source, "resource");
    assert_eq!(&source[diagnostics[0].range], "'app.string.gone'");
}

#[test]
fn a_duplicate_declaration_is_diagnosed_on_the_second() {
    let index = memory_index(&[(
        "r/base/element/string.json",
        "{ \"string\": [ { \"name\": \"dup\", \"value\": \"1\" }, { \"name\": \"dup\", \"value\": \"2\" } ] }",
    )]);
    let diagnostics = r_diagnostics(
        &visibility(&index, Some("entry")),
        &[],
        &ResourceLimits::default(),
    );
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(diagnostics[0].code, "resource-duplicate");
}

#[test]
fn a_config_reference_missing_target_has_the_exact_source_range() {
    let index = fixture_index();
    let text = std::fs::read_to_string(
        fixture_dir().join("entry/src/main/resources/base/element/string.json"),
    )
    .expect("string.json");
    let document = ConfigDocument::parse(&text, ConfigDialect::Json);
    let diagnostics = config_diagnostics(
        &visibility(&index, Some("entry")),
        &document,
        ConfigRole::ElementResource,
    );
    assert_eq!(
        diagnostics.len(),
        1,
        "only `$string:not_declared` is missing"
    );
    assert_eq!(diagnostics[0].code, "resource-missing");
    let start = usize::from(diagnostics[0].range.start());
    let end = usize::from(diagnostics[0].range.end());
    assert_eq!(&text[start..end], "$string:not_declared");
}

#[test]
fn a_config_reference_that_resolves_reports_nothing() {
    let index = fixture_index();
    let text = "{ \"color\": [ { \"name\": \"linked\", \"value\": \"$color:accent\" } ] }";
    let document = ConfigDocument::parse(text, ConfigDialect::Json);
    assert!(
        config_diagnostics(
            &visibility(&index, Some("entry")),
            &document,
            ConfigRole::ElementResource,
        )
        .is_empty()
    );
}

fn module_root(dir: &str, module: Option<&str>) -> ResourceRoot {
    ResourceRoot {
        dir: PathBuf::from(dir),
        scope: match module {
            Some(name) => ResourceScope::Module(name.to_string()),
            None => ResourceScope::AppScope,
        },
    }
}

/// `entry`, `share` and `static` module roots plus an `AppScope` root, with
/// `share`/`static` declaring the same element and profile names as `entry`.
fn multi_module_index() -> ResourceIndex {
    let files: BTreeMap<PathBuf, Arc<str>> = [
        (
            "entry/base/element/string.json",
            "{ \"string\": [ { \"name\": \"entry_only\", \"value\": \"e\" } ] }",
        ),
        (
            "share/base/element/string.json",
            "{ \"string\": [ { \"name\": \"share_only\", \"value\": \"s\" } ] }",
        ),
        (
            "static/base/element/string.json",
            "{ \"string\": [ { \"name\": \"share_only\", \"value\": \"st\" } ] }",
        ),
        (
            "app/base/element/string.json",
            "{ \"string\": [ { \"name\": \"scope_only\", \"value\": \"a\" } ] }",
        ),
        (
            "entry/base/profile/main_pages.json",
            "{ \"src\": [\"pages/Entry\"] }",
        ),
        (
            "share/base/profile/main_pages.json",
            "{ \"src\": [\"pages/Share\"] }",
        ),
        (
            "static/base/profile/main_pages.json",
            "{ \"src\": [\"pages/Static\"] }",
        ),
        (
            "app/base/profile/main_pages.json",
            "{ \"src\": [\"pages/Scope\"] }",
        ),
    ]
    .into_iter()
    .map(|(path, text)| (PathBuf::from(path), Arc::from(text)))
    .collect();
    let roots = vec![
        module_root("entry", Some("entry")),
        module_root("share", Some("share")),
        module_root("static", Some("static")),
        module_root("app", None),
    ];
    let directories: BTreeSet<PathBuf> = roots
        .iter()
        .flat_map(|root| [root.dir.join("base/element"), root.dir.join("base/profile")])
        .collect();
    build_index(
        &ResourceInputs {
            roots,
            files,
            directories,
            degraded: Vec::new(),
            sys: None,
        },
        &ResourceLimits::default(),
    )
}

#[test]
fn definition_is_scoped_to_the_current_module_and_appscope() {
    let index = multi_module_index();
    let source = "const x = $r('app.profile.main_pages');";
    let calls = calls(source);
    let offset = caret_after(source, "app.profile.main_pages");

    let from_entry =
        r_definition(&visibility(&index, Some("entry")), &calls, offset).expect("entry definition");
    let paths: Vec<String> = from_entry
        .targets
        .iter()
        .map(|target| target.file.to_string_lossy().into_owned())
        .collect();
    assert_eq!(from_entry.targets.len(), 2, "{paths:?}");
    assert!(paths[0].contains("entry/"), "entry base first: {paths:?}");
    assert!(paths[1].contains("app/"), "then AppScope: {paths:?}");
    assert!(
        !paths
            .iter()
            .any(|path| path.contains("share/") || path.contains("static/")),
        "sibling modules must not leak: {paths:?}"
    );

    let from_share =
        r_definition(&visibility(&index, Some("share")), &calls, offset).expect("share definition");
    let share_paths: Vec<String> = from_share
        .targets
        .iter()
        .map(|target| target.file.to_string_lossy().into_owned())
        .collect();
    assert!(
        share_paths.iter().all(|path| !path.contains("entry/")),
        "entry must not leak into share: {share_paths:?}"
    );
    assert!(share_paths.iter().any(|path| path.contains("share/")));

    let from_none =
        r_definition(&visibility(&index, None), &calls, offset).expect("appscope definition");
    assert_eq!(from_none.targets.len(), 1);
    assert!(from_none.targets[0].module.is_none());
    assert!(from_none.targets[0].file.to_string_lossy().contains("app/"));
}

#[test]
fn completion_from_entry_does_not_offer_a_name_only_share_declares() {
    let index = multi_module_index();
    let source = "const x = $r('app.string.sha');";
    let calls = calls(source);
    let offset = caret_after(source, "app.string.sha");

    let from_entry = r_completion(
        &visibility(&index, Some("entry")),
        &calls,
        offset,
        &ResourceLimits::default(),
    );
    assert!(
        from_entry.items.is_empty(),
        "`share_only` is invisible from entry: {:?}",
        from_entry.items
    );

    let from_share = r_completion(
        &visibility(&index, Some("share")),
        &calls,
        offset,
        &ResourceLimits::default(),
    );
    assert!(
        from_share
            .items
            .iter()
            .any(|item| item.label == "share_only"),
        "{:?}",
        from_share.items
    );

    let from_none = r_completion(
        &visibility(&index, None),
        &calls,
        offset,
        &ResourceLimits::default(),
    );
    assert!(from_none.items.is_empty(), "{:?}", from_none.items);
}

#[test]
fn a_reference_only_another_module_declares_is_missing() {
    let index = multi_module_index();
    let source = "const x = $r('app.string.share_only');";
    let calls = calls(source);

    let from_entry = r_diagnostics(
        &visibility(&index, Some("entry")),
        &calls,
        &ResourceLimits::default(),
    );
    assert_eq!(from_entry.len(), 1, "{from_entry:?}");
    assert_eq!(from_entry[0].code, "resource-missing");

    let from_share = r_diagnostics(
        &visibility(&index, Some("share")),
        &calls,
        &ResourceLimits::default(),
    );
    assert!(from_share.is_empty(), "{from_share:?}");

    let from_none = r_diagnostics(
        &visibility(&index, None),
        &calls,
        &ResourceLimits::default(),
    );
    assert_eq!(from_none.len(), 1);
}

#[test]
fn scoped_accessors_keep_the_unscoped_view() {
    let index = multi_module_index();
    let id = arkts_lsp::resources::ResourceId::new(
        arkts_lsp::resources::ResourceKind::Profile,
        "main_pages",
    );
    assert_eq!(index.variants(&id).len(), 4);
    assert_eq!(index.variants_in(&id, Some("entry")).len(), 2);
    assert_eq!(index.variants_in(&id, None).len(), 1);
    assert_eq!(
        index
            .resolve_profile_in("main_pages", Some("entry"))
            .map(|declaration| declaration.file.to_string_lossy().contains("entry/")),
        Some(true)
    );
    // `entry_only` (entry) + `scope_only` (AppScope); `share_only` is invisible.
    assert_eq!(
        index
            .names_of_in(arkts_lsp::resources::ResourceKind::String, Some("entry"))
            .len(),
        2
    );
    // `AppScope` only.
    assert_eq!(
        index
            .names_of_in(arkts_lsp::resources::ResourceKind::String, None)
            .len(),
        1
    );
}
