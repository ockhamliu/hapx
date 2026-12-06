//! Hermetic index tests over the shared `tests/fixtures/resources` project.
//!
//! The fixture is a two-root project: a module root and an `AppScope` root,
//! each with `base` and qualifier directories, every element kind, a media
//! file, and a profile payload. Nothing here reads outside the fixture tree —
//! `build_index` itself is pure, and the loader helper below is the only code
//! that touches the filesystem.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::resources::ResourceInputs;
use arkts_lsp::resources::{
    ResourceCompleteness, ResourceId, ResourceKind, ResourceLimits, ResourceRoot, ResourceScope,
    ResourceValueKind, build_index,
};

fn fixture_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/resources")
}

fn root(dir: &Path, module: Option<&str>) -> ResourceRoot {
    ResourceRoot {
        dir: dir.to_path_buf(),
        scope: match module {
            Some(name) => ResourceScope::Module(name.to_string()),
            None => ResourceScope::AppScope,
        },
    }
}

/// Walk `root.dir` into the IO-free input shape the loader publishes.
fn inputs_for(roots: &[ResourceRoot]) -> ResourceInputs {
    let mut files: BTreeMap<PathBuf, Arc<str>> = BTreeMap::new();
    let mut directories: BTreeSet<PathBuf> = BTreeSet::new();
    for resource_root in roots {
        walk(
            &resource_root.dir,
            &resource_root.dir,
            &mut files,
            &mut directories,
        );
    }
    ResourceInputs {
        roots: roots.to_vec(),
        files,
        directories,
        degraded: Vec::new(),
        sys: None,
    }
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

fn project_roots() -> Vec<ResourceRoot> {
    let project = fixture_dir();
    vec![
        root(&project.join("entry/src/main/resources"), Some("entry")),
        root(&project.join("AppScope/resources"), None),
    ]
}

fn fixture_index() -> arkts_lsp::resources::ResourceIndex {
    build_index(&inputs_for(&project_roots()), &ResourceLimits::default())
}

#[test]
fn every_element_kind_is_discovered() {
    let index = fixture_index();
    assert!(
        index.completeness().is_complete(),
        "fixture reasons: {:?}",
        index.completeness().reasons()
    );
    let expected = [
        (ResourceKind::String, "app_name"),
        (ResourceKind::Color, "accent"),
        (ResourceKind::Float, "ratio"),
        (ResourceKind::Integer, "count"),
        (ResourceKind::Boolean, "enabled"),
        (ResourceKind::IntArray, "sizes"),
        (ResourceKind::StrArray, "names"),
        (ResourceKind::Plural, "count_of"),
        (ResourceKind::Pattern, "phone"),
        (ResourceKind::Theme, "dark_theme"),
    ];
    for (kind, name) in expected {
        let declaration = index
            .resolve(&ResourceId::new(kind, name))
            .unwrap_or_else(|| panic!("{kind:?} {name} not indexed"));
        let path = declaration.file.to_string_lossy().replace('\\', "/");
        assert!(path.contains("/base/element/"), "unexpected file {path}");
    }
}

#[test]
fn declared_value_shapes_are_classified() {
    let index = fixture_index();
    let int = index
        .resolve(&ResourceId::new(ResourceKind::Integer, "count"))
        .expect("integer");
    assert_eq!(int.value_kind, ResourceValueKind::Integer);
    let float = index
        .resolve(&ResourceId::new(ResourceKind::Float, "ratio"))
        .expect("float");
    assert_eq!(float.value_kind, ResourceValueKind::Float);
    let boolean = index
        .resolve(&ResourceId::new(ResourceKind::Boolean, "enabled"))
        .expect("boolean");
    assert_eq!(boolean.value_kind, ResourceValueKind::Boolean);
    let array = index
        .resolve(&ResourceId::new(ResourceKind::IntArray, "sizes"))
        .expect("intarray");
    assert_eq!(array.value_kind, ResourceValueKind::Array);
    let object = index
        .resolve(&ResourceId::new(ResourceKind::Plural, "count_of"))
        .expect("plural");
    assert_eq!(object.value_kind, ResourceValueKind::Object);
    let reference = index
        .resolve(&ResourceId::new(ResourceKind::String, "color_ref"))
        .expect("reference");
    assert_eq!(reference.value_kind, ResourceValueKind::Reference);
}

#[test]
fn media_and_profile_files_are_declarations() {
    let index = fixture_index();
    let media = index.resolve_media("icon");
    assert_eq!(media.len(), 1);
    assert!(media[0].file.ends_with("base/media/icon.png"));
    assert_eq!(media[0].id.kind, ResourceKind::Media);

    let scope_media = index.resolve_media("app_icon");
    assert_eq!(scope_media.len(), 1);
    assert!(
        scope_media[0]
            .file
            .ends_with("AppScope/resources/base/media/app_icon.png")
    );

    let profile = index.resolve_profile("main_pages").expect("profile");
    assert!(profile.file.ends_with("base/profile/main_pages.json"));
    assert!(index.resolve_media("no_such_media").is_empty());
    assert!(index.resolve_profile("no_such_profile").is_none());
}

#[test]
fn base_and_qualifier_are_variants_not_conflicts() {
    let index = fixture_index();
    let id = ResourceId::new(ResourceKind::String, "app_name");
    let variants = index.variants(&id);
    assert_eq!(
        variants.len(),
        3,
        "module base, module en_US, AppScope base"
    );
    // Base variants sort before the qualifier.
    assert!(variants[0].is_base());
    assert!(variants[1].is_base());
    assert_eq!(variants[2].variant.as_deref(), Some("en_US"));
    assert_eq!(index.resolve(&id).map(|d| d.is_base()), Some(true));
    assert!(
        index.duplicate_declarations().is_empty(),
        "a base/qualifier/scope split is not a duplicate"
    );
}

#[test]
fn module_and_appscope_scopes_are_distinct() {
    let index = fixture_index();
    let app_scope_only = ResourceId::new(ResourceKind::String, "scope_only");
    assert_eq!(index.variants(&app_scope_only).len(), 1);
    assert_eq!(index.variants(&app_scope_only)[0].module(), None);
    let module_only = ResourceId::new(ResourceKind::String, "module_desc");
    assert_eq!(index.variants(&module_only).len(), 1);
    assert_eq!(index.variants(&module_only)[0].module(), Some("entry"));
}

#[test]
fn a_malformed_element_file_does_not_lose_the_others() {
    let temp = tempfile::tempdir().expect("tempdir");
    let resources = temp.path().join("resources");
    let element = resources.join("base/element");
    std::fs::create_dir_all(&element).expect("dirs");
    std::fs::write(
        element.join("string.json"),
        "{ \"string\": [ { \"name\": \"survivor\", \"value\": \"ok\" } ] }",
    )
    .expect("write good");
    std::fs::write(element.join("broken.json"), "{ \"string\": [ {").expect("write broken");

    let roots = vec![root(&resources, Some("entry"))];
    let index = build_index(&inputs_for(&roots), &ResourceLimits::default());
    assert!(
        !index.completeness().is_complete(),
        "the malformed file must be reported"
    );
    assert!(
        index
            .completeness()
            .reasons()
            .iter()
            .any(|reason| reason.contains("broken.json")),
        "reasons: {:?}",
        index.completeness().reasons()
    );
    assert!(
        index
            .resolve(&ResourceId::new(ResourceKind::String, "survivor"))
            .is_some(),
        "the other file's declaration must survive"
    );
}

#[test]
fn a_missing_directory_is_reported_not_panicked() {
    let temp = tempfile::tempdir().expect("tempdir");
    let missing = temp.path().join("does-not-exist");
    let roots = vec![root(&missing, None)];
    let index = build_index(&inputs_for(&roots), &ResourceLimits::default());
    assert!(!index.completeness().is_complete());
    assert!(!index.completeness().reasons().is_empty());
    assert!(index.is_empty());
}

#[test]
fn duplicate_declarations_are_detected_in_one_scope_and_variant() {
    let files: BTreeMap<PathBuf, Arc<str>> = [
        (
            PathBuf::from("r/base/element/a.json"),
            Arc::from("{ \"string\": [ { \"name\": \"dup\", \"value\": \"1\" } ] }"),
        ),
        (
            PathBuf::from("r/base/element/b.json"),
            Arc::from("{ \"string\": [ { \"name\": \"dup\", \"value\": \"2\" } ] }"),
        ),
    ]
    .into_iter()
    .collect();
    let inputs = ResourceInputs {
        roots: vec![root(Path::new("r"), Some("entry"))],
        files,
        directories: BTreeSet::from([PathBuf::from("base/element")]),
        degraded: Vec::new(),
        sys: None,
    };
    let index = build_index(&inputs, &ResourceLimits::default());
    assert!(index.completeness().is_complete());
    assert_eq!(index.duplicate_declarations().len(), 1);
    // The second file, in sorted order, is the duplicate.
    assert!(index.duplicate_declarations()[0].file.ends_with("b.json"));
}

/// Two roots of **one** scope declaring the same identity are a layered
/// override, not a duplicate: the nearer root wins and the farther
/// declaration is reported as shadowed, while only a same-root pair conflicts.
#[test]
fn a_second_root_of_one_scope_is_an_override_not_a_duplicate() {
    let files: BTreeMap<PathBuf, Arc<str>> = [
        (
            PathBuf::from("r/src/default/resources/base/element/a.json"),
            Arc::from("{ \"string\": [ { \"name\": \"dup\", \"value\": \"1\" } ] }"),
        ),
        (
            PathBuf::from("r/src/main/resources/base/element/a.json"),
            Arc::from("{ \"string\": [ { \"name\": \"dup\", \"value\": \"2\" } ] }"),
        ),
    ]
    .into_iter()
    .collect();
    let inputs = ResourceInputs {
        roots: vec![
            // The caller's root order is the layer order: the source set first.
            root(Path::new("r/src/default/resources"), Some("entry")),
            root(Path::new("r/src/main/resources"), Some("entry")),
        ],
        files,
        directories: BTreeSet::from([PathBuf::from("base/element")]),
        degraded: Vec::new(),
        sys: None,
    };
    let index = build_index(&inputs, &ResourceLimits::default());
    assert!(
        index.duplicate_declarations().is_empty(),
        "a layered override is not a conflict: {:?}",
        index.duplicate_declarations()
    );
    let id = ResourceId::new(ResourceKind::String, "dup");
    assert_eq!(index.variants(&id).len(), 2, "both layers are kept");
    assert!(
        index.variants(&id)[0]
            .file
            .ends_with("default/resources/base/element/a.json"),
        "the nearer root comes first"
    );
}

#[test]
fn a_declaration_budget_truncates_and_is_observable() {
    let temp = tempfile::tempdir().expect("tempdir");
    let resources = temp.path().join("resources");
    let element = resources.join("base/element");
    std::fs::create_dir_all(&element).expect("dirs");
    std::fs::write(
        element.join("many.json"),
        "{ \"string\": [ { \"name\": \"a\", \"value\": \"1\" }, { \"name\": \"b\", \"value\": \"2\" } ] }",
    )
    .expect("write");
    let roots = vec![root(&resources, Some("entry"))];
    let limits = ResourceLimits {
        max_declarations: 1,
        ..ResourceLimits::default()
    };
    let index = build_index(&inputs_for(&roots), &limits);
    assert!(!index.completeness().is_complete());
    assert!(
        matches!(index.completeness(), ResourceCompleteness::Partial { .. }),
        "a budget stop is partial, not silently complete"
    );
    assert_eq!(index.len(), 1);
}

#[test]
fn a_file_budget_truncates_and_is_observable() {
    let temp = tempfile::tempdir().expect("tempdir");
    let resources = temp.path().join("resources");
    let element = resources.join("base/element");
    std::fs::create_dir_all(&element).expect("dirs");
    std::fs::write(
        element.join("a.json"),
        "{ \"string\": [ { \"name\": \"a\", \"value\": \"1\" } ] }",
    )
    .expect("write a");
    std::fs::write(
        element.join("b.json"),
        "{ \"string\": [ { \"name\": \"b\", \"value\": \"2\" } ] }",
    )
    .expect("write b");
    let roots = vec![root(&resources, Some("entry"))];
    let limits = ResourceLimits {
        max_files: 1,
        ..ResourceLimits::default()
    };
    let index = build_index(&inputs_for(&roots), &limits);
    assert!(!index.completeness().is_complete());
    assert_eq!(index.len(), 1);
}
