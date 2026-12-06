//! The configuration path-reference surfaces on the real protocol edge
//! completion, hover, definition and diagnostics over the
//! `srcEntry` / `srcPath` / `main` / `types` / local-`file:`-dependency fields.
//!
//! Every expectation here is driven through [`arkts_lsp::features::config`] on a
//! preloaded [`AnalysisHost`] over a hermetic [`MemLoaderIo`], so the tests
//! exercise the same load-time enumeration a session does — anchors included —
//! and prove that a *query* performs no provider read.

#[path = "../../support/configuration.rs"]
mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::{AnalysisHost, WatchedChange, WatchedChangeKind};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::config;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::protocol::path_uri;
use lsp_types::Position;

const ROOT: &str = "/c/routing";
const MODULE: &str = "/c/routing/entry";
const MODULE_MANIFEST: &str = "/c/routing/entry/src/main/module.json5";
const MODULE_PACKAGE: &str = "/c/routing/entry/oh-package.json5";
const PROJECT_PROFILE: &str = "/c/routing/build-profile.json5";
const PAGE: &str = "/c/routing/entry/src/main/ets/pages/Index.ets";
const ABILITY: &str = "/c/routing/entry/src/main/ets/entryability/EntryAbility.ets";
const CJK_DIR: &str = "/c/routing/entry/src/main/ets/我的 组件";
const CJK_PAGE: &str = "/c/routing/entry/src/main/ets/我的 组件/Index.ets";
const TYPES: &str = "/c/routing/entry/Index.d.ts";
const COMMON: &str = "/c/routing/common";
const COMMON_PACKAGE: &str = "/c/routing/common/oh-package.json5";
const LIBS_A: &str = "/c/routing/entry/libs/a";

/// The real Stage shape: everything sits under one `module` wrapper, exactly as
/// the repository's own fixture does
/// (`crates/arkts/lsp/tests/fixtures/config/entry/src/main/module.json5`).
const MANIFEST_TEXT: &str = "{\n  \"module\": {\n    \"name\": \"entry\",\n    \"srcEntry\": \"./ets/pages/Index.ets\"\n  }\n}\n";

/// A two-module project: `entry` and `common` are both real modules, which is
/// what makes `common` a path anchor and its `oh-package.json5` a published
/// file.
fn project() -> Arc<ProjectModel> {
    let module = |name: &str| {
        let root = PathBuf::from(ROOT).join(name);
        ModuleModel {
            name: name.to_string(),
            source_root: root.join("src/main/ets"),
            root,
            language: LanguageKind::ArkTs,
            dependencies: std::collections::BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }
    };
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![module("entry"), module("common")],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "config-lsp-paths".to_string(),
    })
}

/// The fixture's project tree: an `entry` module with an ArkTS tree, a package
/// manifest and a nested `libs/a` package, and a sibling `common` module.
fn io() -> Arc<MemLoaderIo> {
    let io = MemLoaderIo::new();
    io.add_dir(support::ETS_ROOT)
        .add_dir("/c/routing/common/src/main/ets")
        .add_file(PAGE, "export const index = 1;\n")
        .add_file(ABILITY, "export class EntryAbility {}\n")
        .add_dir(CJK_DIR)
        .add_file(CJK_PAGE, "export const cjk = 1;\n")
        .add_file(TYPES, "export declare const index: number;\n")
        .add_file("/c/routing/entry/Index.ets", "export const index = 1;\n")
        .add_file(
            "/c/routing/common/src/main/ets/index.ets",
            "export const c = 1;\n",
        )
        .add_file(
            PROJECT_PROFILE,
            "{\n  \"apiType\": \"stage\",\n  \"modules\": [\n    { \"name\": \"entry\", \"srcPath\": \"./entry\" }\n  ]\n}\n",
        )
        .add_file(
            MODULE_PACKAGE,
            "{\n  \"name\": \"entry\",\n  \"main\": \"Index.ets\",\n  \"types\": \"./Index.d.ts\",\n  \"dependencies\": { \"a\": \"file:./libs/a\" }\n}\n",
        )
        .add_file(COMMON_PACKAGE, "{\n  \"name\": \"common\"\n}\n")
        .add_file(
            format!("{LIBS_A}/oh-package.json5"),
            "{\n  \"name\": \"a\"\n}\n",
        );
    Arc::new(io)
}

/// A preloaded host over the fixture project with the support fixture's schemas.
fn host(io: Arc<MemLoaderIo>) -> AnalysisHost {
    let mut host = AnalysisHost::with_loader_io(project(), Arc::new(SdkModel::empty()), io)
        .with_deveco_root(Some(PathBuf::from(support::DEVECO)))
        .with_schema_reader(Arc::new(support::schema_reader(support::MODULE_SCHEMA)))
        .with_schema_plan(support::plan(support::MODULE_SCHEMA));
    host.preload_project();
    host
}

fn at(line: u32, character: u32) -> Position {
    Position { line, character }
}

/// The LSP position of one byte offset, counting UTF-16 code units by hand.
fn utf16_at(text: &str, byte: usize) -> Position {
    let mut line = 0u32;
    let mut character = 0u32;
    for (index, ch) in text.char_indices() {
        if index >= byte {
            break;
        }
        match ch {
            '\n' => {
                line += 1;
                character = 0;
            }
            '\r' => {}
            _ => character += ch.len_utf16() as u32,
        }
    }
    at(line, character)
}

/// The caret at the end of the first `needle`.
fn after(text: &str, needle: &str) -> Position {
    let byte = text.find(needle).expect("the needle is in the fixture") + needle.len();
    utf16_at(text, byte)
}

/// The four numbers of an LSP range.
fn numbers(range: lsp_types::Range) -> (u32, u32, u32, u32) {
    (
        range.start.line,
        range.start.character,
        range.end.line,
        range.end.character,
    )
}

/// The path diagnostics of a report, by code.
fn path_codes(report: &config::ConfigDiagnostics) -> Vec<&str> {
    report
        .items
        .iter()
        .filter_map(|item| match &item.code {
            Some(lsp_types::NumberOrString::String(code)) if code.starts_with("path-") => {
                Some(code.as_str())
            }
            _ => None,
        })
        .collect()
}

fn hover_markdown(hover: lsp_types::Hover) -> String {
    match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("markup hover expected: {other:?}"),
    }
}

#[test]
fn every_path_surface_reads_the_same_frozen_index_and_no_provider() {
    let io = io();
    let mut host = host(io.clone());
    host.open_document(Document::from_lsp(
        path_uri(MODULE_MANIFEST),
        "json5",
        1,
        MANIFEST_TEXT,
    ));
    let snapshot = host.snapshot();
    io.clear_log();

    let caret = after(MANIFEST_TEXT, "./ets/pages/");
    let completion = config::config_completion(&snapshot, &path_uri(MODULE_MANIFEST), caret)
        .expect("a configuration document");
    let hover =
        config::config_hover(&snapshot, &path_uri(MODULE_MANIFEST), caret).expect("a path hover");
    let definitions = config::config_definitions(&snapshot, &path_uri(MODULE_MANIFEST), caret);
    let report = config::config_pull_diagnostics(&snapshot, &path_uri(MODULE_MANIFEST))
        .expect("a diagnostics report");

    // Real answers, not fail-closed refusals.
    let labels: Vec<&str> = completion
        .items
        .iter()
        .map(|item| item.label.as_str())
        .collect();
    assert_eq!(labels, vec!["./ets/pages/Index.ets"]);
    assert!(hover_markdown(hover).contains("srcEntry"));
    assert_eq!(definitions.len(), 1);
    assert_eq!(definitions[0].uri.as_str(), &path_uri(PAGE));
    assert_eq!(report.result_id.len(), 64);
    assert!(path_codes(&report).is_empty(), "{:?}", report.items);

    assert_eq!(
        snapshot.provider_reads(),
        0,
        "a query reads no provider path"
    );
    assert_eq!(io.read_count(), 0, "the provider saw no read");
}

#[test]
fn src_entry_completion_hover_and_definition_name_the_same_target() {
    let io = io();
    let mut host = host(io);
    let text = "{\n  \"module\": {\n    \"srcEntry\": \"./ets/\"\n  }\n}\n";
    host.open_document(Document::from_lsp(
        path_uri(MODULE_MANIFEST),
        "json5",
        1,
        text,
    ));
    let snapshot = host.snapshot();
    let list =
        config::config_completion(&snapshot, &path_uri(MODULE_MANIFEST), after(text, "./ets/"))
            .expect("a configuration document");
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(
        labels,
        vec!["./ets/entryability/", "./ets/pages/", "./ets/我的 组件/"],
        "the anchor listing the load published is what completion reads"
    );
    assert!(
        !list.is_incomplete,
        "the source tree's own listing is complete"
    );

    // A CJK directory name with a space is a candidate and resolves.
    let cjk = "{\n  \"module\": {\n    \"srcEntry\": \"./ets/我的 组件/Index.ets\"\n  }\n}\n";
    host.change(
        &path_uri(MODULE_MANIFEST),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: cjk.to_string(),
        }],
    )
    .expect("the change applies");
    let snapshot = host.snapshot();
    let list = config::config_completion(
        &snapshot,
        &path_uri(MODULE_MANIFEST),
        after(cjk, "./ets/我"),
    )
    .expect("a configuration document");
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(labels, vec!["./ets/我的 组件/"]);
    let hover = config::config_hover(
        &snapshot,
        &path_uri(MODULE_MANIFEST),
        after(cjk, "./ets/我"),
    )
    .expect("a path hover");
    let markdown = hover_markdown(hover);
    assert!(markdown.contains("我的 组件"), "{markdown}");
    assert!(markdown.contains("exists"), "{markdown}");

    // Definition of the whole value names the page file.
    host.change(
        &path_uri(MODULE_MANIFEST),
        3,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: MANIFEST_TEXT.to_string(),
        }],
    )
    .expect("the change applies");
    let snapshot = host.snapshot();
    let locations = config::config_definitions(
        &snapshot,
        &path_uri(MODULE_MANIFEST),
        after(MANIFEST_TEXT, "./ets/pages/Index.ets"),
    );
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].uri.as_str(), &path_uri(PAGE));
}

#[test]
fn a_missing_src_entry_is_reported_with_the_utf16_correct_range() {
    let io = io();
    let mut host = host(io);
    // A CJK value earlier on the same line and an emoji inside the path: the
    // UTF-16 character offsets differ from the byte offsets on both sides of
    // the reported range.
    let text = "{\n  \"module\": {\n    \"name\": \"中文模块\", \"srcEntry\": \"./ets/🦀missing.ets\"\n  }\n}\n";
    host.open_document(Document::from_lsp(
        path_uri(MODULE_MANIFEST),
        "json5",
        1,
        text,
    ));
    let snapshot = host.snapshot();
    let report = config::config_pull_diagnostics(&snapshot, &path_uri(MODULE_MANIFEST))
        .expect("a configuration report");
    let diagnostic = report
        .items
        .iter()
        .find(|item| {
            matches!(&item.code, Some(lsp_types::NumberOrString::String(code)) if code == "path-missing")
        })
        .unwrap_or_else(|| panic!("the path diagnostic: {:?}", report.items));
    let value = "./ets/🦀missing.ets";
    let start = text.find(value).expect("the value");
    let start_position = utf16_at(text, start);
    let end_position = utf16_at(text, start + value.len());
    assert_eq!(
        numbers(diagnostic.range),
        (
            start_position.line,
            start_position.character,
            end_position.line,
            end_position.character
        )
    );
    // The hand-computed numbers, independent of the helper above: on line 2 the
    // value starts after 33 UTF-16 units and is 19 units long (the emoji is two
    // units, the four CJK characters before it four).
    assert_eq!(numbers(diagnostic.range), (2, 33, 2, 52));
}

#[test]
fn src_path_completion_hover_and_diagnostic_use_the_project_root_listing() {
    let io = io();
    let mut host = host(io);
    let text = "{\n  \"apiType\": \"stage\",\n  \"modules\": [\n    { \"name\": \"common\", \"srcPath\": \"./nope\" }\n  ]\n}\n";
    host.open_document(Document::from_lsp(
        path_uri(PROJECT_PROFILE),
        "json5",
        1,
        text,
    ));
    let snapshot = host.snapshot();

    // The project root anchor is what makes `./nope` provably absent.
    let report = config::config_pull_diagnostics(&snapshot, &path_uri(PROJECT_PROFILE))
        .expect("a configuration report");
    let diagnostic = report
        .items
        .iter()
        .find(|item| {
            matches!(&item.code, Some(lsp_types::NumberOrString::String(code)) if code == "path-missing")
        })
        .unwrap_or_else(|| panic!("the srcPath diagnostic: {:?}", report.items));
    assert!(
        diagnostic
            .message
            .replace('\\', "/")
            .contains("/c/routing/nope"),
        "{}",
        diagnostic.message
    );

    // The typed segment filters the project root's directories, and the answer
    // is complete because the root was enumerated.
    let list =
        config::config_completion(&snapshot, &path_uri(PROJECT_PROFILE), after(text, "./nope"))
            .expect("a configuration document");
    assert!(list.items.is_empty());
    assert!(!list.is_incomplete);

    let text =
        "{\n  \"modules\": [\n    { \"name\": \"common\", \"srcPath\": \"./common\" }\n  ]\n}\n";
    host.change(
        &path_uri(PROJECT_PROFILE),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: text.to_string(),
        }],
    )
    .expect("the change applies");
    let snapshot = host.snapshot();
    let list = config::config_completion(&snapshot, &path_uri(PROJECT_PROFILE), after(text, "./"))
        .expect("a configuration document");
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert_eq!(labels, vec!["./common/", "./entry/"]);
    assert!(
        list.items
            .iter()
            .any(|item| item.detail.as_deref() == Some("module common")),
        "{:?}",
        list.items
    );

    // A directory target jumps to the package manifest the inputs prove.
    let locations = config::config_definitions(
        &snapshot,
        &path_uri(PROJECT_PROFILE),
        after(text, "./common"),
    );
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].uri.as_str(), &path_uri(COMMON_PACKAGE));
    let hover = config::config_hover(
        &snapshot,
        &path_uri(PROJECT_PROFILE),
        after(text, "./common"),
    )
    .expect("a path hover");
    assert!(hover_markdown(hover).contains("module `common`"));
}

#[test]
fn a_closed_module_package_resolves_main_and_types_against_the_module_root() {
    let io = io();
    let host = host(io.clone());
    let snapshot = host.snapshot();
    io.clear_log();
    let package_uri = path_uri(MODULE_PACKAGE);
    assert!(
        !snapshot.is_open(&package_uri),
        "the fixture never opened the package manifest"
    );

    // The manifest the load published is what the query reads.
    let list = config::config_completion(&snapshot, &package_uri, at(2, 17))
        .expect("a closed configuration file answers");
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert!(labels.contains(&"Index.ets"), "{labels:?}");

    let locations = config::config_definitions(&snapshot, &package_uri, at(3, 16));
    assert_eq!(locations.len(), 1, "types resolves to the declaration file");
    assert_eq!(locations[0].uri.as_str(), &path_uri(TYPES));

    let report =
        config::config_pull_diagnostics(&snapshot, &package_uri).expect("a configuration report");
    assert!(path_codes(&report).is_empty(), "{:?}", report.items);
    assert_eq!(snapshot.provider_reads(), 0);
    assert_eq!(io.read_count(), 0);
}

#[test]
fn a_local_file_dependency_resolves_only_where_the_inputs_prove_it() {
    let io = io();
    let mut host = host(io);
    let text = "{\n  \"dependencies\": {\n    \"common\": \"file:../common\",\n    \"a\": \"file:./libs/a\",\n    \"@ohos/x\": \"1.0.0\"\n  }\n}\n";
    host.open_document(Document::from_lsp(
        path_uri(MODULE_PACKAGE),
        "json5",
        1,
        text,
    ));
    let snapshot = host.snapshot();

    // A sibling package under the project root is proven and jumps to its
    // manifest.
    let locations = config::config_definitions(
        &snapshot,
        &path_uri(MODULE_PACKAGE),
        after(text, "file:../common"),
    );
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].uri.as_str(), &path_uri(COMMON_PACKAGE));

    // One level below an anchor nobody enumerated stays unprovable: the
    // diagnostic is silent and the definition answers nothing rather than
    // guessing at `libs/a`.
    let report =
        config::config_pull_diagnostics(&snapshot, &path_uri(MODULE_PACKAGE)).expect("a report");
    assert!(path_codes(&report).is_empty(), "{:?}", report.items);
    assert!(
        config::config_definitions(
            &snapshot,
            &path_uri(MODULE_PACKAGE),
            after(text, "file:./libs/a")
        )
        .is_empty()
    );
    let hover = config::config_hover(
        &snapshot,
        &path_uri(MODULE_PACKAGE),
        after(text, "file:./libs/a"),
    )
    .expect("a path hover");
    let markdown = hover_markdown(hover);
    assert!(
        markdown.contains("parent directory not enumerated"),
        "{markdown}"
    );

    // A constraint-only dependency is not a path value at all.
    assert!(
        config::config_hover(&snapshot, &path_uri(MODULE_PACKAGE), after(text, "1.0.0")).is_none()
    );
    assert!(
        config::config_definitions(&snapshot, &path_uri(MODULE_PACKAGE), after(text, "1.0.0"))
            .is_empty()
    );
}

#[test]
fn an_unterminated_path_value_answers_without_a_panic() {
    let io = io();
    let mut host = host(io);
    let text = "{\n  \"module\": {\n    \"srcEntry\": \"./ets/pages/Index.ets";
    host.open_document(Document::from_lsp(
        path_uri(MODULE_MANIFEST),
        "json5",
        1,
        text,
    ));
    let snapshot = host.snapshot();
    let report = config::config_pull_diagnostics(&snapshot, &path_uri(MODULE_MANIFEST))
        .expect("a half-written document still answers");
    for item in &report.items {
        assert!(
            text.lines().count() as u32 >= item.range.end.line,
            "a range past the text: {item:?}"
        );
    }
    // The unterminated string still names a real target, so nothing is claimed
    // missing about a value the user has not finished.
    assert!(path_codes(&report).is_empty(), "{:?}", report.items);
}

#[test]
fn a_watcher_delete_withdraws_the_target_and_a_recreate_restores_it() {
    let io = io();
    let mut host = host(io.clone());
    let text = MANIFEST_TEXT;
    host.open_document(Document::from_lsp(
        path_uri(MODULE_MANIFEST),
        "json5",
        1,
        text,
    ));
    let snapshot = host.snapshot();
    let report =
        config::config_pull_diagnostics(&snapshot, &path_uri(MODULE_MANIFEST)).expect("a report");
    assert!(path_codes(&report).is_empty(), "{:?}", report.items);
    let before = report.result_id;

    // The file disappears on disk: the watcher withdraws it, and the same
    // unchanged document now reports a missing target.
    assert!(io.remove(PAGE));
    host.apply_watched_changes(&[WatchedChange::new(PAGE, WatchedChangeKind::Deleted)]);
    let snapshot = host.snapshot();
    let report =
        config::config_pull_diagnostics(&snapshot, &path_uri(MODULE_MANIFEST)).expect("a report");
    assert_eq!(path_codes(&report), vec!["path-missing"]);
    let caret = after(text, "./ets/pages/Index.ets");
    assert_eq!(
        config::config_definitions(&snapshot, &path_uri(MODULE_MANIFEST), caret),
        Vec::<lsp_types::Location>::new()
    );
    assert_ne!(
        before, report.result_id,
        "the path index revision is part of the result id"
    );

    // It comes back: the target resolves again and the diagnostic clears.
    io.add_file(PAGE, "export const index = 1;\n");
    host.apply_watched_changes(&[WatchedChange::new(PAGE, WatchedChangeKind::Created)]);
    let snapshot = host.snapshot();
    let report =
        config::config_pull_diagnostics(&snapshot, &path_uri(MODULE_MANIFEST)).expect("a report");
    assert!(path_codes(&report).is_empty(), "{:?}", report.items);
    assert_eq!(
        config::config_definitions(&snapshot, &path_uri(MODULE_MANIFEST), caret).len(),
        1
    );
}

#[test]
fn the_project_root_and_module_anchors_are_the_loads_own_reads() {
    // The anchor listing is a *load* read: planned by the loader, counted by
    // its report, and published as an input the query then reads for free.
    let io = io();
    let mut host = host(io.clone());
    let dirs: Vec<PathBuf> = host.snapshot().inputs().dir_paths().cloned().collect();
    for anchor in [ROOT, MODULE, COMMON, &format!("{MODULE}/src/main")] {
        assert!(
            dirs.contains(&PathBuf::from(anchor)),
            "{anchor} is published: {dirs:?}"
        );
    }
    let files: Vec<PathBuf> = host.snapshot().inputs().file_paths().cloned().collect();
    for file in [PAGE, ABILITY, COMMON_PACKAGE] {
        assert!(
            files.contains(&PathBuf::from(file)),
            "{file} is published: {files:?}"
        );
    }

    // A name is absent only because the root's own listing is frozen: the very
    // same value is silent when the root was never enumerated, so this assert
    // is what makes the anchor a *load-time* fact instead of a guess.
    let text =
        "{\n  \"modules\": [\n    { \"name\": \"common\", \"srcPath\": \"./nope\" }\n  ]\n}\n";
    host.open_document(Document::from_lsp(
        path_uri(PROJECT_PROFILE),
        "json5",
        1,
        text,
    ));
    let report = config::config_pull_diagnostics(&host.snapshot(), &path_uri(PROJECT_PROFILE))
        .expect("a report");
    assert_eq!(path_codes(&report), vec!["path-missing"]);
}

/// The repository's own hermetic fixture is a real Stage `module.json5` (wrapped
/// in `module`, with `module.abilities[].srcEntry`). It is read from disk by
/// `include_str!`, so a change to the fixture's shape reddens this test rather
/// than silently moving the synthetic documents the other tests use.
const REAL_MODULE_MANIFEST: &str =
    include_str!("../../fixtures/config/entry/src/main/module.json5");

#[test]
fn the_repositorys_real_stage_module_manifest_is_covered() {
    let io = io();
    let mut host = host(io);
    // The real fixture's ability is `./ets/entryability/EntryAbility.ets`, which
    // resolves against `<module>/src/main` to the fixture's ability file.
    host.open_document(Document::from_lsp(
        path_uri(MODULE_MANIFEST),
        "json5",
        1,
        REAL_MODULE_MANIFEST,
    ));
    let snapshot = host.snapshot();
    let caret = after(REAL_MODULE_MANIFEST, "./ets/entryability/EntryAbility.ets");
    let hover = config::config_hover(&snapshot, &path_uri(MODULE_MANIFEST), caret)
        .expect("the real manifest's srcEntry hovers");
    let markdown = hover_markdown(hover);
    assert!(markdown.contains("ability srcEntry"), "{markdown}");
    assert!(markdown.contains("exists"), "{markdown}");
    let locations = config::config_definitions(&snapshot, &path_uri(MODULE_MANIFEST), caret);
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].uri.as_str(), &path_uri(ABILITY));
    assert!(
        path_codes(
            &config::config_pull_diagnostics(&snapshot, &path_uri(MODULE_MANIFEST))
                .expect("a report")
        )
        .is_empty()
    );

    // The same document with a path that is provably gone reports it: the real
    // shape is what the four surfaces consume, not a flat one.
    let broken = REAL_MODULE_MANIFEST.replace("EntryAbility.ets", "Gone.ets");
    host.change(
        &path_uri(MODULE_MANIFEST),
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: broken,
        }],
    )
    .expect("the change applies");
    let report = config::config_pull_diagnostics(&host.snapshot(), &path_uri(MODULE_MANIFEST))
        .expect("a report");
    assert_eq!(path_codes(&report), vec!["path-missing"]);
}

#[test]
fn an_unwrapped_module_manifest_claims_nothing() {
    let io = io();
    let mut host = host(io);
    // A flat document that merely looks like a Stage module manifest: the real
    // wrapper is missing, so no field matches and every path surface is silent.
    let text = "{\n  \"name\": \"entry\",\n  \"srcEntry\": \"./ets/nope.ets\"\n}\n";
    host.open_document(Document::from_lsp(
        path_uri(MODULE_MANIFEST),
        "json5",
        1,
        text,
    ));
    let snapshot = host.snapshot();
    let caret = after(text, "./ets/nope.ets");
    assert!(
        config::config_hover(&snapshot, &path_uri(MODULE_MANIFEST), caret).is_none(),
        "the path layer must not answer for an unwrapped document"
    );
    assert!(config::config_definitions(&snapshot, &path_uri(MODULE_MANIFEST), caret).is_empty());
    let report =
        config::config_pull_diagnostics(&snapshot, &path_uri(MODULE_MANIFEST)).expect("a report");
    assert!(path_codes(&report).is_empty(), "{:?}", report.items);
}

#[test]
fn an_unreadable_anchor_makes_targets_unprovable_not_missing() {
    // The project root's listing fails for a reason other than "not found": the
    // snapshot holds no membership for it, so a name that is not there is
    // unprovable — never a `path-missing` claim.
    let io = io();
    io.fail(ROOT, "permission denied (chmod 111 shape)");
    let mut host = host(io);
    let text =
        "{\n  \"modules\": [\n    { \"name\": \"common\", \"srcPath\": \"./nope\" }\n  ]\n}\n";
    host.open_document(Document::from_lsp(
        path_uri(PROJECT_PROFILE),
        "json5",
        1,
        text,
    ));
    let snapshot = host.snapshot();
    let caret = after(text, "./nope");
    let report =
        config::config_pull_diagnostics(&snapshot, &path_uri(PROJECT_PROFILE)).expect("a report");
    assert!(path_codes(&report).is_empty(), "{:?}", report.items);
    assert!(config::config_definitions(&snapshot, &path_uri(PROJECT_PROFILE), caret).is_empty());
    let hover =
        config::config_hover(&snapshot, &path_uri(PROJECT_PROFILE), caret).expect("a path hover");
    let markdown = hover_markdown(hover);
    assert!(
        markdown.contains("parent directory not enumerated"),
        "{markdown}"
    );
    // The load itself still answers: an unreadable directory is a failure fact,
    // not a refusal to serve the document.
    assert!(!snapshot.project_inputs_complete());
}

#[test]
fn closing_an_overlay_leaves_no_residue() {
    let io = io();
    let mut host = host(io);
    let package_uri = path_uri(MODULE_PACKAGE);
    // The overlay names a missing entry, which is a real path diagnostic.
    let text =
        "{\n  \"name\": \"entry\",\n  \"main\": \"Gone.ets\",\n  \"types\": \"./Index.d.ts\"\n}\n";
    host.open_document(Document::from_lsp(package_uri.clone(), "json5", 1, text));
    let report = config::config_pull_diagnostics(&host.snapshot(), &package_uri).expect("a report");
    assert_eq!(path_codes(&report), vec!["path-missing"]);
    assert_eq!(
        config::config_definitions(&host.snapshot(), &package_uri, after(text, "Gone.ets")),
        Vec::<lsp_types::Location>::new()
    );

    // Closing falls back to the text the load published: the diagnostic and the
    // answer both come from the published document, with nothing left over.
    assert!(host.close(&package_uri));
    let snapshot = host.snapshot();
    let report = config::config_pull_diagnostics(&snapshot, &package_uri).expect("a report");
    assert!(path_codes(&report).is_empty(), "{:?}", report.items);
    let published = "{\n  \"name\": \"entry\",\n  \"main\": \"Index.ets\",\n  \"types\": \"./Index.d.ts\",\n  \"dependencies\": { \"a\": \"file:./libs/a\" }\n}\n";
    let locations =
        config::config_definitions(&snapshot, &package_uri, after(published, "Index.ets"));
    assert_eq!(locations.len(), 1);
    assert_eq!(
        locations[0].uri.as_str(),
        &path_uri("/c/routing/entry/Index.ets")
    );
}

#[test]
fn a_reload_publishes_a_new_target_without_residue() {
    let io = io();
    let mut host = host(io.clone());
    // The overlay names an entry the project does not have yet: the parent
    // directory is enumerated, so it is a proven miss.
    let text = "{\n  \"module\": {\n    \"srcEntry\": \"./ets/fresh/New.ets\"\n  }\n}\n";
    host.open_document(Document::from_lsp(
        path_uri(MODULE_MANIFEST),
        "json5",
        1,
        text,
    ));
    let caret = after(text, "./ets/fresh/New.ets");
    let manifest_uri = path_uri(MODULE_MANIFEST);
    let report =
        config::config_pull_diagnostics(&host.snapshot(), &manifest_uri).expect("a report");
    assert_eq!(path_codes(&report), vec!["path-missing"]);

    // The file appears and the project is reloaded: the fresh inputs prove it,
    // and nothing keeps the previous "missing" claim. (The deletion direction is
    // `a_deleted_file_is_withdrawn_by_a_plain_reload`.)
    io.add_file(
        "/c/routing/entry/src/main/ets/fresh/New.ets",
        "export const fresh = 1;\n",
    );
    host.reload_project(project(), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    let snapshot = host.snapshot();
    let report = config::config_pull_diagnostics(&snapshot, &manifest_uri).expect("a report");
    assert!(path_codes(&report).is_empty(), "{:?}", report.items);
    let locations = config::config_definitions(&snapshot, &manifest_uri, caret);
    assert_eq!(locations.len(), 1);
    assert_eq!(
        locations[0].uri.as_str(),
        path_uri("/c/routing/entry/src/main/ets/fresh/New.ets")
    );
}

#[test]
fn a_duplicated_key_answers_once_per_occurrence() {
    let io = io();
    let mut host = host(io);
    // JSON5 accepts a repeated key; the tolerant tree keeps both occurrences and
    // the semantic parse keeps the last. Every path answer follows the raw
    // occurrence it is asked about, so nothing is double-reported or lost.
    let text = "{\n  \"module\": {\n    \"srcEntry\": \"./ets/pages/Index.ets\",\n    \"srcEntry\": \"./ets/gone.ets\"\n  }\n}\n";
    host.open_document(Document::from_lsp(
        path_uri(MODULE_MANIFEST),
        "json5",
        1,
        text,
    ));
    let snapshot = host.snapshot();
    let report =
        config::config_pull_diagnostics(&snapshot, &path_uri(MODULE_MANIFEST)).expect("a report");
    let diagnostics: Vec<&lsp_types::Diagnostic> = report
        .items
        .iter()
        .filter(|item| {
            matches!(&item.code, Some(lsp_types::NumberOrString::String(code)) if code.starts_with("path-"))
        })
        .collect();
    assert_eq!(diagnostics.len(), 1, "{:?}", report.items);
    // The one diagnostic is on the second occurrence, the one that is missing.
    assert_eq!(
        numbers(diagnostics[0].range),
        numbers(lsp_types::Range {
            start: utf16_at(
                text,
                text.rfind("./ets/gone.ets").expect("the second value")
            ),
            end: utf16_at(
                text,
                text.rfind("./ets/gone.ets").expect("the second value") + "./ets/gone.ets".len()
            ),
        })
    );
    // Both occurrences still resolve for the first one's target.
    let locations = config::config_definitions(
        &snapshot,
        &path_uri(MODULE_MANIFEST),
        after(text, "Index.ets"),
    );
    assert_eq!(locations.len(), 1);
    assert_eq!(locations[0].uri.as_str(), &path_uri(PAGE));
}

#[test]
fn a_deleted_file_is_withdrawn_by_a_plain_reload() {
    let io = io();
    let mut host = host(io.clone());
    // The manifest overlay names an existing page; the published listing proves
    // it, so nothing is reported and the definition finds it.
    let text = "{\n  \"module\": {\n    \"srcEntry\": \"./ets/pages/Index.ets\"\n  }\n}\n";
    host.open_document(Document::from_lsp(
        path_uri(MODULE_MANIFEST),
        "json5",
        1,
        text,
    ));
    let manifest_uri = path_uri(MODULE_MANIFEST);
    let caret = after(text, "./ets/pages/Index.ets");
    let report =
        config::config_pull_diagnostics(&host.snapshot(), &manifest_uri).expect("a report");
    assert!(path_codes(&report).is_empty(), "{:?}", report.items);
    assert_eq!(
        config::config_definitions(&host.snapshot(), &manifest_uri, caret).len(),
        1
    );

    // The page disappears and the project is reloaded with **no watcher event**:
    // the reload re-reads `pages/`, whose fresh listing no longer names it, and
    // that frozen listing outranks the sticky file input the previous generation
    // published. No stale target may survive.
    assert!(io.remove(PAGE));
    host.reload_project(project(), Arc::new(SdkModel::empty()))
        .expect("the reload publishes");
    let snapshot = host.snapshot();
    let report = config::config_pull_diagnostics(&snapshot, &manifest_uri).expect("a report");
    assert_eq!(
        path_codes(&report),
        vec!["path-missing"],
        "{:?}",
        report.items
    );
    assert_eq!(
        config::config_definitions(&snapshot, &manifest_uri, caret),
        Vec::<lsp_types::Location>::new()
    );
    // The published *input* stays: withdrawing a file input the loader did not
    // probe is `Inputs`' own semantics and deliberately out of this fix's scope
    // (option A). What must not survive is the *target*: the fresh, untruncated
    // listing of `pages/` is the newer observation and outranks the sticky
    // input, which is exactly what the three assertions above pin.
    assert!(
        snapshot
            .inputs()
            .file_paths()
            .any(|path| path == Path::new(PAGE)),
        "the sticky input is the loader's semantics; the frozen listing outranks it"
    );

    // Completion no longer offers the deleted candidate either.
    let directory = "{\n  \"module\": {\n    \"srcEntry\": \"./ets/pages/\"\n  }\n}\n";
    host.change(
        &manifest_uri,
        2,
        &[lsp_types::TextDocumentContentChangeEvent {
            range: None,
            range_length: None,
            text: directory.to_string(),
        }],
    )
    .expect("the change applies");
    let list = config::config_completion(
        &host.snapshot(),
        &manifest_uri,
        after(directory, "./ets/pages/"),
    )
    .expect("a configuration document");
    let labels: Vec<&str> = list.items.iter().map(|item| item.label.as_str()).collect();
    assert!(
        !labels.iter().any(|label| label.ends_with("Index.ets")),
        "{labels:?}"
    );
}
