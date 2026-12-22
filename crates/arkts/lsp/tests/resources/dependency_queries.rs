//! the **protocol** queries answer over the declared dependency
//! graph.
//!
//! `resource_visibility.rs` proves the pure model merges the scopes; this file
//! drives the same fixture through the feature entry points —
//! [`arkts_lsp::features::resource`] for ETS `$r` and
//! [`arkts_lsp::features::config`] for `$type:name` values — so what is
//! asserted is what a client receives:
//!
//! * success — completion, definition, hover and diagnostics reach a declared
//!   HSP, an installed HAR/package and `AppScope`, and a visible dependency's
//!   name never earns a false `resource-missing`;
//! * shadowing — the protocol answer follows `ResourceVisibility`'s merge order
//!   and nothing else (the feature layer walks no graph and reads no disk:
//!   every query here runs at zero provider reads);
//! * failure — a dependency the load never observed degrades completion and
//!   **suppresses** `resource-missing`, on both the ETS and the config surface;
//! * cleanup — a watcher replacement and a project reload invalidate the old
//!   answer through the published revision while the snapshot taken before the
//!   change keeps its own;
//! * one source of truth — the config `$string:x` hover/definition and the ETS
//!   `$r('app.string.x')` hover/definition are produced by the same renderer
//!   over the same merged visibility, so they cannot disagree.

use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::{config, resource};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, uri_to_path};

const ROOT: &str = "/fixture-c";
const ENTRY_ETS: &str = "/fixture-c/entry/src/main/ets/Index.ets";
const LIBRARY_ETS: &str = "/fixture-c/library/src/main/ets/Lib.ets";
const ENTRY_URI: &str = "file:///fixture-c/entry/src/main/ets/Index.ets";
const LIBRARY_URI: &str = "file:///fixture-c/library/src/main/ets/Lib.ets";
const MANIFEST_URI: &str = "file:///fixture-c/entry/src/main/module.json5";
const PACKAGE_ELEMENT: &str =
    "/fixture-c/entry/oh_modules/@ohos/ui/src/main/resources/base/element/string.json";
const ENTRY_ELEMENT: &str = "/fixture-c/entry/src/main/resources/base/element/string.json";
const LIBRARY_ELEMENT: &str = "/fixture-c/library/src/main/resources/base/element/string.json";
const APP_ELEMENT: &str = "/fixture-c/AppScope/resources/base/element/string.json";
const LIBRARY_RESOURCES: &str = "/fixture-c/library/src/main/resources";
/// A media resource of the HSP dependency, and one of the installed package.
const LIBRARY_MEDIA: &str = "/fixture-c/library/src/main/resources/base/media/library_icon.png";
const PACKAGE_MEDIA: &str =
    "/fixture-c/entry/oh_modules/@ohos/ui/src/main/resources/base/media/package_icon.png";
/// A media resource only the entry module declares; the library dependency
/// neither owns it nor depends on entry, so its hover must not reach it.
const ENTRY_MEDIA: &str = "/fixture-c/entry/src/main/resources/base/media/entry_icon.png";
/// Valid 1x1 PNGs with distinct bytes: a preview test should carry real image
/// data, not an arbitrary byte string the renderer would still embed.
const ENTRY_MEDIA_BYTES: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0x60, 0x60, 0x60, 0xf8,
    0x0f, 0x00, 0x01, 0x04, 0x01, 0x00, 0x80, 0xbb, 0xd1, 0x5b, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];
const LIBRARY_MEDIA_BYTES: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0x60, 0x60, 0x60, 0xf8,
    0x0f, 0x00, 0x01, 0x04, 0x01, 0x00, 0x80, 0xbb, 0xd1, 0x5b, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];
const PACKAGE_MEDIA_BYTES: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0xda, 0x63, 0xf8, 0xcf, 0xc0, 0xf0,
    0x1f, 0x00, 0x05, 0x00, 0x01, 0xff, 0x56, 0xc7, 0x2f, 0x0d, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

const BUILD_PROFILE: &str = r#"{
  "modules": [
    { "name": "entry", "srcPath": "./entry",
      "dependencies": [ { "srcPath": "./library" } ] },
    { "name": "library", "srcPath": "./library" }
  ]
}
"#;

/// `entry` declares the HSP `library` (name spelling) and the package
/// `@ohos/ui`; its `description` is a config-side reference into the HSP.
const ENTRY_MODULE_MANIFEST: &str = r#"{
  "name": "entry",
  "srcEntry": "./ets/Index.ets",
  "description": "$string:from_library",
  "dependencies": [ { "moduleName": "library" } ]
}
"#;

/// The same manifest with the HSP edge withdrawn, for the reload test.
const ENTRY_MODULE_MANIFEST_WITHOUT_THE_HSP: &str = r#"{
  "name": "entry",
  "srcEntry": "./ets/Index.ets",
  "description": "$string:from_library"
}
"#;

/// The replacement `build-profile.json5`: `entry` declares no HSP dependency.
const BUILD_PROFILE_WITHOUT_THE_HSP: &str = r#"{
  "modules": [
    { "name": "entry", "srcPath": "./entry" },
    { "name": "library", "srcPath": "./library" }
  ]
}
"#;

const ENTRY_OH_PACKAGE: &str = r#"{
  "name": "entry",
  "dependencies": { "@ohos/ui": "1.0.0" }
}
"#;

fn string_element(entries: &[(&str, &str)]) -> String {
    let array = entries
        .iter()
        .map(|(name, value)| format!("{{ \"name\": \"{name}\", \"value\": \"{value}\" }}"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{{ \"string\": [{array}] }}\n")
}

fn module(name: &str, packages: &[(&str, &str)]) -> ModuleModel {
    ModuleModel {
        name: name.to_string(),
        root: PathBuf::from(ROOT).join(name),
        source_root: PathBuf::from(ROOT).join(name).join("src/main/ets"),
        language: LanguageKind::ArkTs,
        dependencies: packages
            .iter()
            .map(|(name, constraint)| (name.to_string(), constraint.to_string()))
            .collect(),
        oh_modules_roots: vec![PathBuf::from(ROOT).join(name).join("oh_modules")],
        sdk: None,
    }
}

/// The fixture project: `entry` declares the HSP `library` and the installed
/// package `@ohos/ui`; `library` declares nothing. Both module lists are the
/// same in every variant — withdrawing the edge is a **manifest** change, not
/// a module-list one.
fn project(digest: &str) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: "file:///fixture-c".to_string(),
        modules: vec![
            module("entry", &[("@ohos/ui", "1.0.0")]),
            module("library", &[]),
        ],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: digest.to_string(),
    })
}

fn io() -> Arc<MemLoaderIo> {
    let io = MemLoaderIo::new();
    io.add_file("/fixture-c/build-profile.json5", BUILD_PROFILE)
        .add_file(
            "/fixture-c/entry/src/main/module.json5",
            ENTRY_MODULE_MANIFEST,
        )
        .add_file("/fixture-c/entry/oh-package.json5", ENTRY_OH_PACKAGE)
        .add_file(
            "/fixture-c/library/src/main/module.json5",
            "{\n  \"name\": \"library\",\n  \"srcEntry\": \"./ets/Lib.ets\"\n}\n",
        )
        .add_file(
            "/fixture-c/library/oh-package.json5",
            "{\n  \"name\": \"library\"\n}\n",
        )
        .add_file(ENTRY_ETS, "export const page = 1;\n")
        .add_file(LIBRARY_ETS, "export const lib = 1;\n")
        .add_file(
            ENTRY_ELEMENT,
            string_element(&[("title", "module"), ("only_entry", "e")]),
        )
        .add_file(
            LIBRARY_ELEMENT,
            string_element(&[("title", "library"), ("from_library", "l")]),
        )
        .add_file(
            APP_ELEMENT,
            string_element(&[("title", "app"), ("from_app", "a")]),
        )
        .add_file(PACKAGE_ELEMENT, string_element(&[("from_package", "p")]))
        .add_bytes(LIBRARY_MEDIA, LIBRARY_MEDIA_BYTES)
        .add_bytes(ENTRY_MEDIA, ENTRY_MEDIA_BYTES)
        .add_bytes(PACKAGE_MEDIA, PACKAGE_MEDIA_BYTES);
    Arc::new(io)
}

fn host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    AnalysisHost::with_loader_io(
        project("resource-protocol"),
        Arc::new(SdkModel::empty()),
        io,
    )
}

/// The line/character of a byte offset in an ASCII document.
fn at(text: &str, byte: usize) -> lsp_types::Position {
    let line_start = text[..byte].rfind('\n').map(|index| index + 1).unwrap_or(0);
    let line = text[..byte].matches('\n').count() as u32;
    lsp_types::Position {
        line,
        character: (byte - line_start) as u32,
    }
}

/// The caret at the end of the first `$r('...')` literal's content, whether
/// the literal is still being typed or already closed.
fn caret_in_literal(text: &str) -> lsp_types::Position {
    let content_start = text.find("$r('").expect("the resource call") + "$r('".len();
    let content_end = text[content_start..]
        .find('\'')
        .map_or(text.len(), |offset| content_start + offset);
    at(text, content_end)
}

/// The caret just after the first `reference` (a config `$type:name` value).
fn caret_after(text: &str, reference: &str) -> lsp_types::Position {
    at(
        text,
        text.find(reference).expect("the reference") + reference.len(),
    )
}

/// The config completion's labels and incompleteness verdict at `position`.
fn config_labels(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    position: lsp_types::Position,
) -> (Vec<String>, bool) {
    let list =
        config::config_completion(snapshot, uri, position).expect("a configuration document");
    (
        list.items.iter().map(|item| item.label.clone()).collect(),
        list.is_incomplete,
    )
}

fn open_source(host: &mut AnalysisHost, uri: &str, text: &str) {
    host.open_document(Document::from_lsp(uri, "ets", 1, text));
}

fn open_manifest(host: &mut AnalysisHost, text: &str) {
    host.open_document(Document::from_lsp(MANIFEST_URI, "json5", 1, text));
}

/// The completion labels the document (opened at `text`) offers at the end of
/// its `app.string.` literal — the caret on the closing quote, exactly as the
/// `resource_lsp_dollar_r` tests anchor it.
fn completion_labels(snapshot: &AnalysisSnapshot, uri: &str, text: &str) -> Vec<String> {
    let list = resource::resource_completion(snapshot, uri, caret_in_literal(text))
        .expect("a $r completion answer");
    list.items.iter().map(|item| item.label.clone()).collect()
}

fn diagnostic_codes(items: &[lsp_types::Diagnostic]) -> Vec<String> {
    items
        .iter()
        .map(|item| match &item.code {
            Some(lsp_types::NumberOrString::String(code)) => code.clone(),
            Some(lsp_types::NumberOrString::Number(code)) => code.to_string(),
            None => String::new(),
        })
        .collect()
}

// ------------------------------------------------------------------- success

/// From `entry`'s ETS document, completion offers every visible scope's names
/// — the module's own, the declared HSP's, the installed package's and
/// `AppScope` — and nothing else; definition and hover resolve into the
/// dependency's files; a visible name earns no `resource-missing`.
#[test]
fn the_ets_queries_reach_the_declared_dependencies() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    let prefix = "const t = $r('app.string.');\n";
    open_source(&mut host, ENTRY_URI, prefix);
    let snapshot = host.snapshot();
    io.clear_log();

    let list = resource::resource_completion(&snapshot, ENTRY_URI, caret_in_literal(prefix))
        .expect("$r answers");
    assert!(
        !list.is_incomplete,
        "a fully observed dependency graph completes the answer"
    );
    let mut labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    labels.sort_unstable();
    assert_eq!(
        labels,
        [
            "from_app",
            "from_library",
            "from_package",
            "only_entry",
            "title"
        ],
        "the merged visible set, no sibling scope"
    );

    // Definition into the HSP dependency.
    let text = "const t = $r('app.string.from_library');\n";
    open_source(&mut host, ENTRY_URI, text);
    let snapshot = host.snapshot();
    let position = at(text, text.find("from_library").expect("the reference"));
    let locations = resource::resource_definitions(&snapshot, ENTRY_URI, position);
    assert_eq!(locations.len(), 1, "{locations:?}");
    assert!(
        locations[0]
            .uri
            .as_str()
            .ends_with("/fixture-c/library/src/main/resources/base/element/string.json"),
        "{}",
        locations[0].uri.as_str()
    );

    // Definition and hover into the installed package.
    let text = "const t = $r('app.string.from_package');\n";
    open_source(&mut host, ENTRY_URI, text);
    let snapshot = host.snapshot();
    let position = at(text, text.find("from_package").expect("the reference"));
    let locations = resource::resource_definitions(&snapshot, ENTRY_URI, position);
    assert_eq!(locations.len(), 1, "{locations:?}");
    let location = uri_to_path(locations[0].uri.as_str()).expect("a file URI");
    assert!(
        location.ends_with(PACKAGE_ELEMENT.trim_start_matches('/')),
        "{}",
        locations[0].uri.as_str()
    );
    let hover = resource::resource_hover(&snapshot, ENTRY_URI, position).expect("a hover");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(markup.value.contains("base value: `p`"), "{}", markup.value);

    // Every visible name resolves: no false `resource-missing` anywhere in the
    // merged set, while a genuinely absent name is still a definite error.
    let text = "const a = $r('app.string.from_library');\n\
                const b = $r('app.string.from_package');\n\
                const c = $r('app.string.from_app');\n\
                const d = $r('app.string.title');\n\
                const e = $r('app.string.nowhere');\n";
    open_source(&mut host, ENTRY_URI, text);
    let snapshot = host.snapshot();
    let (items, _identity) = resource::resource_diagnostics(&snapshot, ENTRY_URI);
    assert_eq!(
        diagnostic_codes(&items),
        ["resource-missing"],
        "exactly the genuinely absent name: {items:?}"
    );
    assert_eq!(
        items[0].range.start.line, 4,
        "the diagnostic anchors the line that holds the missing reference"
    );

    // The whole test answered without touching the provider.
    assert_eq!(snapshot.provider_reads(), 0);
    assert!(io.text_reads().is_empty() && io.dir_reads().is_empty());
}

/// A module that declares nothing sees only itself and `AppScope`: the
/// sibling's private resource is a **correct** missing over the complete
/// merged answer, never a leak.
#[test]
fn a_sibling_module_stays_invisible_and_says_so_correctly() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    let prefix = "const t = $r('app.string.');\n";
    open_source(&mut host, LIBRARY_URI, prefix);
    let snapshot = host.snapshot();
    io.clear_log();

    let mut labels = completion_labels(&snapshot, LIBRARY_URI, prefix);
    labels.sort_unstable();
    assert_eq!(
        labels,
        ["from_app", "from_library", "title"],
        "library sees its own scope and AppScope only"
    );

    let text = "const t = $r('app.string.only_entry');\n";
    open_source(&mut host, LIBRARY_URI, text);
    let snapshot = host.snapshot();
    let (items, _identity) = resource::resource_diagnostics(&snapshot, LIBRARY_URI);
    assert_eq!(
        diagnostic_codes(&items),
        ["resource-missing"],
        "invisible here means genuinely unreachable: {items:?}"
    );
    assert_eq!(snapshot.provider_reads(), 0);
    assert!(io.text_reads().is_empty() && io.dir_reads().is_empty());
}

// ---------------------------------------------------------------- shadowing

/// `title` is declared by the module, the HSP dependency and `AppScope`: the
/// protocol answer is the merge order, nearest first — the feature layer adds
/// no ordering of its own.
#[test]
fn shadowing_at_the_protocol_layer_is_the_merge_order() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    let text = "const t = $r('app.string.title');\n";
    open_source(&mut host, ENTRY_URI, text);
    let snapshot = host.snapshot();
    io.clear_log();

    let position = at(text, text.find("app.string.title").expect("the reference"));
    let locations = resource::resource_definitions(&snapshot, ENTRY_URI, position);
    let paths: Vec<&str> = locations
        .iter()
        .map(|location| location.uri.as_str())
        .collect();
    assert_eq!(paths.len(), 3, "{paths:?}");
    assert!(
        paths[0].ends_with(ENTRY_ELEMENT.trim_start_matches('/')),
        "entry first: {paths:?}"
    );
    assert!(
        paths[1].ends_with(LIBRARY_ELEMENT.trim_start_matches('/')),
        "then the HSP: {paths:?}"
    );
    assert!(
        paths[2].ends_with(APP_ELEMENT.trim_start_matches('/')),
        "then AppScope: {paths:?}"
    );

    // The hover renders the **resolved** declaration: the entry file's value.
    let hover = resource::resource_hover(&snapshot, ENTRY_URI, position).expect("a hover");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(
        markup.value.contains("base value: `module`"),
        "the nearest scope's value: {}",
        markup.value
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

// ------------------------------------------------------------------- failure

/// A dependency whose root the load never observed: completion marks itself
/// incomplete, and **neither** the ETS diagnostics nor the config diagnostics
/// claim a definite `resource-missing` for a name that may be hiding in that
/// scope.
#[test]
fn an_unobserved_dependency_degrades_without_fabricating_missing() {
    let io = io();
    for path in [
        LIBRARY_ELEMENT,
        "/fixture-c/library/src/main/resources/base/element",
        "/fixture-c/library/src/main/resources/base",
        LIBRARY_RESOURCES,
    ] {
        assert!(io.remove(path), "{path} is part of the fixture");
    }
    let mut host = host(io.clone());
    host.preload_project();
    let prefix = "const t = $r('app.string.');\n";
    open_source(&mut host, ENTRY_URI, prefix);
    open_manifest(&mut host, ENTRY_MODULE_MANIFEST);
    let snapshot = host.snapshot();
    io.clear_log();

    // `from_library` is not in the index at all, so completion cannot offer
    // it — but it says the list is incomplete instead of presenting the short
    // set as the truth.
    let list = resource::resource_completion(&snapshot, ENTRY_URI, caret_in_literal(prefix))
        .expect("$r answers");
    assert!(
        list.is_incomplete,
        "the unobserved dependency is observable: {:?}",
        list.items
    );
    let mut labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    labels.sort_unstable();
    assert_eq!(
        labels,
        ["from_app", "from_package", "only_entry", "title"],
        "the observed scopes still answer; the gap is what marks the list"
    );

    let text = "const t = $r('app.string.from_library');\n";
    open_source(&mut host, ENTRY_URI, text);
    let snapshot = host.snapshot();
    let (items, _identity) = resource::resource_diagnostics(&snapshot, ENTRY_URI);
    assert!(
        items.is_empty(),
        "an incomplete merged answer never produces a definite missing: {items:?}"
    );

    // The config surface over the same visibility: the `$string:from_library`
    // reference in module.json5 is suppressed too — same fact, same shape.
    let report = config::config_pull_diagnostics(&snapshot, MANIFEST_URI).expect("a report");
    assert!(
        !diagnostic_codes(&report.items).contains(&"resource-missing".to_string()),
        "no config-side false missing either: {:?}",
        report.items
    );

    // The scopes that *were* observed still answer: the degradation is a gap
    // marker, not a collapse.
    let text = "const t = $r('app.string.from_app');\n";
    open_source(&mut host, ENTRY_URI, text);
    let snapshot = host.snapshot();
    let position = at(text, text.find("from_app").expect("the reference"));
    assert_eq!(
        resource::resource_definitions(&snapshot, ENTRY_URI, position).len(),
        1,
        "the observed scopes keep resolving"
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

// ------------------------------------------------------- atomic invalidation

/// A watcher batch that renames the dependency's declaration invalidates the
/// protocol answers through the published revision — the new snapshot offers
/// the new name and diagnoses the old one as a definite missing (the graph is
/// complete again), while the snapshot taken before the batch keeps answering
/// from its own generation.
#[test]
fn a_watched_replacement_invalidates_the_protocol_answers_atomically() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    let text = "const t = $r('app.string.from_library');\n";
    open_source(&mut host, ENTRY_URI, text);
    let before = host.snapshot();
    assert_eq!(
        completion_labels(&before, ENTRY_URI, text),
        ["from_library".to_string()],
        "the caret completes the segment `from_library`, nothing else"
    );
    let (items, identity_before) = resource::resource_diagnostics(&before, ENTRY_URI);
    assert!(items.is_empty(), "{items:?}");

    io.set_text(
        LIBRARY_ELEMENT,
        string_element(&[("title", "library"), ("from_library_v2", "l")]),
    );
    io.clear_log();
    host.apply_watched_changes(&[WatchedChange::new(
        PathBuf::from(LIBRARY_ELEMENT),
        WatchedChangeKind::Changed,
    )]);
    let after = host.snapshot();

    let labels = completion_labels(&after, ENTRY_URI, text);
    assert_eq!(
        labels,
        ["from_library_v2".to_string()],
        "the replacement is offered and no stale candidate survives"
    );
    let (items, identity_after) = resource::resource_diagnostics(&after, ENTRY_URI);
    assert_eq!(
        diagnostic_codes(&items),
        ["resource-missing"],
        "the withdrawn name is now a definite missing"
    );
    assert_ne!(
        identity_before, identity_after,
        "the result-id input moves with the published surface"
    );

    // The pre-batch snapshot keeps its own answer (immutable generations),
    // and the batch read only the file it was told about.
    assert_eq!(
        completion_labels(&before, ENTRY_URI, text),
        ["from_library".to_string()],
        "the old snapshot still answers from the old index"
    );
    assert_eq!(
        io.text_reads(),
        vec![PathBuf::from(LIBRARY_ELEMENT)],
        "the batch read only what it was told about"
    );
}

/// Withdrawing the HSP edge at reload removes the dependency's names from the
/// new snapshot's completion **and** turns its reference into a definite
/// missing — while the package dependency keeps answering. The old snapshot is
/// untouched.
#[test]
fn reloading_without_the_edge_withdraws_the_dependency_atomically() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    let text = "const t = $r('app.string.from_library');\n\
                const p = $r('app.string.from_package');\n";
    open_source(&mut host, ENTRY_URI, text);
    let before = host.snapshot();
    let (items, _identity) = resource::resource_diagnostics(&before, ENTRY_URI);
    assert!(items.is_empty(), "{items:?}");

    assert!(io.set_text(
        "/fixture-c/build-profile.json5",
        BUILD_PROFILE_WITHOUT_THE_HSP,
    ));
    assert!(io.set_text(
        "/fixture-c/entry/src/main/module.json5",
        ENTRY_MODULE_MANIFEST_WITHOUT_THE_HSP,
    ));
    host.reload_project(project("replaced"), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    open_source(&mut host, ENTRY_URI, text);
    let after = host.snapshot();

    let (items, _identity) = resource::resource_diagnostics(&after, ENTRY_URI);
    assert_eq!(
        diagnostic_codes(&items),
        ["resource-missing"],
        "the withdrawn dependency's name is now genuinely missing: {items:?}"
    );
    let prefix = "const t = $r('app.string.from');\n";
    open_source(&mut host, ENTRY_URI, prefix);
    let after = host.snapshot();
    let mut labels = completion_labels(&after, ENTRY_URI, prefix);
    labels.sort_unstable();
    assert_eq!(
        labels,
        ["from_app", "from_package"],
        "the withdrawn dependency's names are gone and the package still answers"
    );
    // The old snapshot keeps its own answer.
    let (items, _identity) = resource::resource_diagnostics(&before, ENTRY_URI);
    assert!(
        items.is_empty(),
        "the pre-reload snapshot never sees the withdrawal: {items:?}"
    );
}

// ------------------------------------------------- one source of truth: config

/// The config surface — `$string:name` hover, definition and diagnostics in
/// `module.json5` — answers from the same merged visibility as ETS `$r`: the
/// HSP's name resolves and navigates, the app-scope shadow resolves to the
/// module's own declaration, and only a truly absent name is missing.
#[test]
fn the_config_surface_answers_with_the_same_facts_as_ets() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    let manifest = "{\n  \"name\": \"entry\",\n  \"srcEntry\": \"./ets/Index.ets\",\n  \
                    \"description\": \"$string:from_library\",\n  \"label\": \"$string:title\",\n  \
                    \"reason\": \"$string:nowhere\",\n  \
                    \"dependencies\": [ { \"moduleName\": \"library\" } ]\n}\n";
    open_manifest(&mut host, manifest);
    let snapshot = host.snapshot();
    io.clear_log();

    // Hover on `$string:from_library`: the same renderer, the dependency's
    // declaration.
    let position = at(
        manifest,
        manifest
            .find("$string:from_library")
            .expect("the reference"),
    );
    let hover = config::config_hover(&snapshot, MANIFEST_URI, position).expect("a hover");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(
        markup.value.contains("app.string.from_library"),
        "{}",
        markup.value
    );
    assert!(markup.value.contains("base value: `l`"), "{}", markup.value);

    // Hover on `$string:title`: the nearest scope wins — the entry value,
    // exactly what the ETS `$r('app.string.title')` hover renders.
    let position = at(manifest, manifest.find("$string:title").expect("title ref"));
    let hover = config::config_hover(&snapshot, MANIFEST_URI, position).expect("a hover");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("markdown hover");
    };
    assert!(
        markup.value.contains("base value: `module`"),
        "{}",
        markup.value
    );

    // Definition on `$string:from_library` navigates into the dependency.
    let from_library = at(
        manifest,
        manifest.find("$string:from_library").expect("ref"),
    );
    let locations = config::config_definitions(&snapshot, MANIFEST_URI, from_library);
    assert_eq!(locations.len(), 1, "{locations:?}");
    assert!(
        locations[0]
            .uri
            .as_str()
            .ends_with(LIBRARY_ELEMENT.trim_start_matches('/')),
        "{}",
        locations[0].uri.as_str()
    );

    // Diagnostics: the dependency's name and the shadowed name resolve; only
    // `nowhere` is a definite missing.
    let report = config::config_pull_diagnostics(&snapshot, MANIFEST_URI).expect("a report");
    assert_eq!(
        diagnostic_codes(&report.items),
        ["resource-missing"],
        "the whole merged set resolves on this surface too: {:?}",
        report.items
    );

    assert_eq!(snapshot.provider_reads(), 0);
    assert!(io.text_reads().is_empty() && io.dir_reads().is_empty());
}

// ---------------------------------------------------------- config visibility

/// The configuration `$type:name` **completion** channel answers over exactly
/// the scope set the config hover, definition and diagnostics read and the ETS
/// `$r` channel reads: the current module, the declared dependency graph and
/// `AppScope`, with shadowing following the one merge order.
#[test]
fn config_resource_visibility_consistency() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    let manifest = "{\n  \"name\": \"entry\",\n  \"description\": \"$string:\"\n}\n";
    let library_uri = "file:///fixture-c/library/src/main/module.json5";
    let library_manifest =
        "{\n  \"name\": \"library\",\n  \"description\": \"$string:only_entry\"\n}\n";
    let app_uri = "file:///fixture-c/AppScope/app.json5";
    let app_manifest = "{\n  \"app\": {\n    \"label\": \"$string:\"\n  }\n}\n";
    let page = "const t = $r('app.string.');\n";
    // Every document is opened before the queries run: opening is a read of its
    // own, and what this test measures is that the *queries* read nothing.
    open_manifest(&mut host, manifest);
    host.open_document(Document::from_lsp(
        library_uri,
        "json5",
        1,
        library_manifest,
    ));
    host.open_document(Document::from_lsp(app_uri, "json5", 1, app_manifest));
    open_source(&mut host, ENTRY_URI, page);
    let snapshot = host.snapshot();
    io.clear_log();

    // An empty name prefix offers every visible name, in name order — the same
    // set the ETS channel offers over the same snapshot, so the two spellings
    // cannot disagree about what `entry` sees.
    let (mut labels, is_incomplete) =
        config_labels(&snapshot, MANIFEST_URI, caret_after(manifest, "$string:"));
    labels.sort_unstable();
    assert_eq!(
        labels,
        [
            "from_app",
            "from_library",
            "from_package",
            "only_entry",
            "title"
        ],
        "the merged visible set, no sibling scope"
    );
    assert!(
        !is_incomplete,
        "a fully observed dependency graph completes the answer"
    );
    assert_eq!(
        labels.iter().filter(|label| *label == "title").count(),
        1,
        "`title` is declared by three scopes and is one candidate, not three"
    );

    let mut r_labels = completion_labels(&snapshot, ENTRY_URI, page);
    r_labels.sort_unstable();
    assert_eq!(
        r_labels, labels,
        "the config and ETS channels answer one scope set"
    );

    // A sibling module is a different referencing module: `library` sees its
    // own declarations and `AppScope`, and `entry`'s private name is neither
    // offered nor silently accepted — the completion is empty over a complete
    // set while the diagnostics still report the real missing.
    let (labels, is_incomplete) = config_labels(
        &snapshot,
        library_uri,
        caret_after(library_manifest, "$string:only_entry"),
    );
    assert!(
        labels.is_empty(),
        "an unreachable module's name is not offered: {labels:?}"
    );
    assert!(
        !is_incomplete,
        "the empty answer is exact over the complete merged set"
    );
    let report = config::config_pull_diagnostics(&snapshot, library_uri).expect("a report");
    assert_eq!(
        diagnostic_codes(&report.items),
        ["resource-missing"],
        "the same visibility decides the diagnostic: {:?}",
        report.items
    );

    // An `AppScope` document is owned by no module, so it sees `AppScope` alone.
    let (mut labels, is_incomplete) =
        config_labels(&snapshot, app_uri, caret_after(app_manifest, "$string:"));
    labels.sort_unstable();
    assert_eq!(
        labels,
        ["from_app", "title"],
        "no module context means AppScope only, never a module's private name"
    );
    assert!(!is_incomplete);

    assert_eq!(snapshot.provider_reads(), 0);
    assert!(io.text_reads().is_empty() && io.dir_reads().is_empty());
}

// ----------------------------------------------------------------- the fixture

/// The fixture's own surface check, in the style of `resource_visibility.rs`:
/// every constant here is reachable from a test above, so a constant that
/// stops being used has to be deleted rather than left to warn.
#[expect(
    dead_code,
    reason = "the fixture's surface check: reading each constant keeps it live in every compile, and it is never called"
)]
fn fixture_surface() {
    let _ = (
        ROOT,
        ENTRY_ETS,
        LIBRARY_ETS,
        ENTRY_URI,
        LIBRARY_URI,
        MANIFEST_URI,
        PACKAGE_ELEMENT,
        ENTRY_ELEMENT,
        LIBRARY_ELEMENT,
        APP_ELEMENT,
        LIBRARY_RESOURCES,
        BUILD_PROFILE,
        ENTRY_MODULE_MANIFEST,
        ENTRY_MODULE_MANIFEST_WITHOUT_THE_HSP,
        BUILD_PROFILE_WITHOUT_THE_HSP,
        ENTRY_OH_PACKAGE,
        string_element as fn(&[(&str, &str)]) -> String,
        module as fn(&str, &[(&str, &str)]) -> ModuleModel,
        project as fn(&str) -> Arc<ProjectModel>,
        io as fn() -> Arc<MemLoaderIo>,
        host as fn(Arc<MemLoaderIo>) -> AnalysisHost,
    );
}

/// A media identity the declared dependency graph reaches previews through the
/// same visibility merge the string tests pin: the HSP's image and the
/// installed package's image each resolve to their own file (never a sibling
/// fallback), and the preview decodes to that file's bytes.
#[test]
fn media_previews_reach_the_declared_hsp_and_the_installed_package() {
    use base64::Engine as _;

    let io = io();
    let mut host = host(io.clone());
    host.preload_project();
    for (name, expected_path, expected_bytes) in [
        ("library_icon", LIBRARY_MEDIA, LIBRARY_MEDIA_BYTES),
        ("package_icon", PACKAGE_MEDIA, PACKAGE_MEDIA_BYTES),
    ] {
        let text = format!("const t = $r('app.media.{name}');\n");
        open_source(&mut host, ENTRY_URI, &text);
        let snapshot = host.snapshot();
        io.clear_log();
        let position = at(
            &text,
            text.find(&format!("app.media.{name}"))
                .expect("the reference"),
        );
        let hover = resource::resource_hover(&snapshot, ENTRY_URI, position)
            .unwrap_or_else(|| panic!("a hover for {name}"));
        let lsp_types::HoverContents::Markup(markup) = hover.contents else {
            panic!("a markup hover");
        };
        let encoded = arkts_lsp::text::path_to_uri(std::path::Path::new(expected_path));
        assert!(
            markup
                .value
                .contains(&format!("[{}](<{encoded}>)", path_file_name(expected_path))),
            "the preview links the dependency's own file: {}",
            markup.value
        );
        let payload = markup
            .value
            .split("data:image/png;base64,")
            .nth(1)
            .and_then(|rest| rest.split(')').next())
            .unwrap_or_else(|| panic!("an image data URL in {}", markup.value));
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(payload)
                .expect("base64"),
            expected_bytes,
            "the preview embeds the dependency file's bytes"
        );
        assert!(
            markup
                .value
                .contains(&format!("- declared in: `{expected_path}`")),
            "the metadata names the dependency's declaration: {}",
            markup.value
        );
        assert_eq!(snapshot.provider_reads(), 0);
        assert_eq!(io.read_count(), 0, "the hover reads no provider input");
    }
}

fn path_file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// The preview follows visibility, not the index: the library dependency
/// cannot see a media resource only entry declares. (Entry sees it, and the
/// same test proves so before asserting the negative.)
#[test]
fn a_media_resource_outside_the_visible_scopes_never_previews() {
    let io = io();
    let mut host = host(io.clone());
    host.preload_project();

    let text = "const t = $r('app.media.entry_icon');\n";
    open_source(&mut host, LIBRARY_URI, text);
    let snapshot = host.snapshot();
    let position = at(
        text,
        text.find("app.media.entry_icon").expect("the reference"),
    );
    assert!(
        resource::resource_hover(&snapshot, LIBRARY_URI, position).is_none(),
        "the library dependency must not see entry's private media resource"
    );

    open_source(&mut host, ENTRY_URI, text);
    let snapshot = host.snapshot();
    let position = at(
        text,
        text.find("app.media.entry_icon").expect("the reference"),
    );
    let hover = resource::resource_hover(&snapshot, ENTRY_URI, position)
        .expect("entry sees its own media resource");
    let lsp_types::HoverContents::Markup(markup) = hover.contents else {
        panic!("a markup hover");
    };
    assert!(
        markup.value.contains("data:image/png;base64,"),
        "{}",
        markup.value
    );
    assert_eq!(snapshot.provider_reads(), 0);
}
