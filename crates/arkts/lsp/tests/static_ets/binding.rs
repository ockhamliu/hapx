//! Static ETS binding and cross-file resolution.
//!
//! A package header gives every module of one package one package-level scope,
//! and a folder import names the package its modules declare. These tests drive
//! the public feature entries (`definition`, `references`, `prepareRename`,
//! `rename`) over a hermetic project and assert exact UTF-16 URI/ranges.
//!
//! The package cases run in an explicit static project; the ordinary-mode
//! control asserts that a project without the explicit selection keeps
//! path/import-only resolution, so the package rule cannot be inferred from
//! the `.ets` extension.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::references::references;
use arkts_lsp::features::rename::{prepare_rename, rename};
use arkts_lsp::project::model::ProjectModel;
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri, uri_to_path};
use arkts_lsp_test_support::answers::apply_edits;
use arkts_lsp_test_support::coords::{position_of, range_of};
use arkts_lsp_test_support::sdk_fixture::{MODULE_MANIFEST, PAGE_REL, SDK_API_REL, SdkFixture};

// ---------------------------------------------------------------- fixtures

const BUILD_PROFILE_STATIC: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \
    \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ],\n  \
    \"products\": [{ \"name\": \"default\", \"modules\": [\"entry\"], \
    \"arkTSVersion\": \"1.2\" }]\n}\n";

const BUILD_PROFILE_ORDINARY: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \
    \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] }\n  ],\n  \
    \"products\": [{ \"name\": \"default\", \"modules\": [\"entry\"] }]\n}\n";

const BUILD_PROFILE_TWO_MODULES: &str = "{\n  \"modules\": [\n    { \"name\": \"entry\", \
    \"srcPath\": \"./entry\", \"targets\": [{ \"name\": \"default\" }] },\n    \
    { \"name\": \"feature\", \"srcPath\": \"./feature\", \"targets\": [{ \"name\": \
    \"default\" }] }\n  ],\n  \"products\": [{ \"name\": \"default\", \"modules\": \
    [\"entry\", \"feature\"], \"arkTSVersion\": \"1.2\" }]\n}\n";

struct Project {
    _temp: tempfile::TempDir,
    host: AnalysisHost,
    root: PathBuf,
    /// URI → the text the open document holds.
    texts: BTreeMap<String, String>,
}

impl Project {
    fn static_ets(files: &[(&str, &str)]) -> Project {
        Project::new(files, BUILD_PROFILE_STATIC)
    }

    fn ordinary(files: &[(&str, &str)]) -> Project {
        Project::new(files, BUILD_PROFILE_ORDINARY)
    }

    fn new(files: &[(&str, &str)], build_profile: &str) -> Project {
        let files: Vec<(&str, &str, &str)> = files
            .iter()
            .map(|(relative, text)| ("entry", *relative, *text))
            .collect();
        Project::with_modules(&files, build_profile, &["entry"])
    }

    fn with_modules(
        files: &[(&str, &str, &str)],
        build_profile: &str,
        modules: &[&str],
    ) -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("build-profile.json5"), build_profile).expect("build profile");
        for module in modules {
            std::fs::create_dir_all(root.join(module).join("src/main/ets")).expect("source root");
            std::fs::write(
                root.join(module).join("src/main/module.json5"),
                MODULE_MANIFEST,
            )
            .expect("module manifest");
        }
        let mut texts = BTreeMap::new();
        for (module, relative, text) in files {
            let path = root.join(module).join("src/main/ets").join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("fixture directory");
            }
            std::fs::write(&path, text).expect("fixture file");
            texts.insert(path_to_uri(&path), (*text).to_string());
        }
        let project = ProjectModel::discover_with_error(&root)
            .expect("the temporary tree is a HarmonyOS project");
        let mut host = AnalysisHost::new(Arc::new(project), Arc::new(SdkModel::empty()));
        host.preload_project();
        for (uri, text) in &texts {
            let path = uri_to_path(uri).expect("a file URI");
            let path = path.as_path();
            host.open(Document::from_path(uri.clone(), path, 1, text));
        }
        Project {
            _temp: temp,
            host,
            root,
            texts,
        }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }

    fn uri(&self, relative: &str) -> String {
        self.uri_in("entry", relative)
    }

    fn uri_in(&self, module: &str, relative: &str) -> String {
        path_to_uri(&self.root.join(module).join("src/main/ets").join(relative))
    }

    fn text(&self, relative: &str) -> &str {
        self.text_in("entry", relative)
    }

    fn text_in(&self, module: &str, relative: &str) -> &str {
        self.texts
            .get(&self.uri_in(module, relative))
            .map(String::as_str)
            .expect("fixture text")
    }

    fn position(&self, relative: &str, needle: &str, occurrence: usize) -> lsp_types::Position {
        position_of(self.text(relative), needle, occurrence)
    }

    fn position_in(
        &self,
        module: &str,
        relative: &str,
        needle: &str,
        occurrence: usize,
    ) -> lsp_types::Position {
        position_of(self.text_in(module, relative), needle, occurrence)
    }

    /// Apply a rename answer the way an editor would: descending in each
    /// document, then publish the new text as the open document's next
    /// version.
    fn apply(&mut self, edit: lsp_types::WorkspaceEdit) -> BTreeMap<String, String> {
        let mut changed = BTreeMap::new();
        for (uri, edits) in edit.changes.expect("a rename answer for one workspace") {
            let uri = uri.as_str().to_string();
            let path = uri_to_path(&uri).expect("a file URI");
            let path = path.as_path();
            let relative = path
                .strip_prefix(self.root.join("entry/src/main/ets"))
                .expect("a fixture source")
                .to_string_lossy()
                .into_owned();
            let old = self.text(&relative).to_string();
            let pairs: Vec<_> = edits
                .iter()
                .map(|edit| (edit.range, edit.new_text.clone()))
                .collect();
            let new = apply_edits(&old, &pairs);
            let version = self
                .host
                .document(&uri)
                .map(|state| state.doc.version() + 1)
                .unwrap_or(1);
            self.host
                .change(
                    &uri,
                    version,
                    &[lsp_types::TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: new.clone(),
                    }],
                )
                .expect("the renamed document is accepted");
            self.texts.insert(uri, new.clone());
            changed.insert(relative, new);
        }
        changed
    }
}

fn location(uri: &str, text: &str, needle: &str, occurrence: usize) -> lsp_types::Location {
    lsp_types::Location {
        uri: uri.parse().expect("a valid URI"),
        range: range_of(text, needle, occurrence),
    }
}

fn sorted(mut locations: Vec<lsp_types::Location>) -> Vec<lsp_types::Location> {
    locations.sort_by_key(|location| {
        (
            location.uri.as_str().to_string(),
            location.range.start.line,
            location.range.start.character,
        )
    });
    locations
}

fn assert_prepare(
    response: Option<lsp_types::PrepareRenameResponse>,
    text: &str,
    needle: &str,
    occurrence: usize,
) {
    match response.expect("the position advertises a rename") {
        lsp_types::PrepareRenameResponse::RangeWithPlaceholder { range, placeholder } => {
            assert_eq!(range, range_of(text, needle, occurrence));
            assert_eq!(placeholder, needle);
        }
        other => panic!("unexpected prepareRename answer: {other:?}"),
    }
}

// ---------------------------------------------------------------- package scope

const MODEL: &str = "\
package app.model;

export class Widget {
    value: int = 1;
}

function hidden(): int {
    return 1;
}
";

const PAGE: &str = "\
package app.model;

let widget: Widget = new Widget();
let count: int = hidden();
";

#[test]
fn package_scope_resolves_sibling_declarations_without_import() {
    let project = Project::static_ets(&[("model.ets", MODEL), ("page.ets", PAGE)]);
    let snapshot = project.snapshot();
    let model = project.uri("model.ets");
    let page = project.uri("page.ets");

    // The type use and the constructor both name the sibling's class; the
    // unimported function is the value-space half.
    for (needle, occurrence) in [("Widget", 0), ("Widget", 1)] {
        assert_eq!(
            definitions(
                &snapshot,
                &page,
                project.position("page.ets", needle, occurrence)
            ),
            vec![location(&model, MODEL, "Widget", 0)],
            "definition of {needle} #{occurrence}"
        );
    }
    assert_eq!(
        definitions(&snapshot, &page, project.position("page.ets", "hidden", 0)),
        vec![location(&model, MODEL, "hidden", 0)]
    );

    // References include the declaration and every bare use in both package
    // modules, not just the asking file.
    let references = sorted(references(
        &snapshot,
        &model,
        project.position("model.ets", "Widget", 0),
        true,
    ));
    assert_eq!(
        references,
        vec![
            location(&model, MODEL, "Widget", 0),
            location(&page, PAGE, "Widget", 0),
            location(&page, PAGE, "Widget", 1),
        ]
    );

    assert_prepare(
        prepare_rename(&snapshot, &page, project.position("page.ets", "hidden", 0)),
        PAGE,
        "hidden",
        0,
    );
}

#[test]
fn package_member_rename_rewrites_sibling_modules_and_re_resolves() {
    let mut project = Project::static_ets(&[("model.ets", MODEL), ("page.ets", PAGE)]);
    let snapshot = project.snapshot();
    let page = project.uri("page.ets");
    let edit = rename(
        &snapshot,
        &page,
        project.position("page.ets", "Widget", 1),
        "Gadget",
    )
    .expect("the rename request is valid")
    .expect("the package member renames");
    let changed = project.apply(edit);
    assert_eq!(changed.len(), 2, "the declaration and its sibling use");
    assert!(changed["model.ets"].contains("class Gadget"));
    assert!(changed["page.ets"].contains("let widget: Gadget = new Gadget();"));
    assert!(!changed["model.ets"].contains("Widget"));
    assert!(!changed["page.ets"].contains("Widget"));

    let snapshot = project.snapshot();
    let model = project.uri("model.ets");
    assert_eq!(
        definitions(&snapshot, &page, project.position("page.ets", "Gadget", 0)),
        vec![location(&model, &changed["model.ets"], "Gadget", 0)]
    );
}

#[test]
fn package_name_is_identity_not_a_renameable_symbol() {
    let project = Project::static_ets(&[("model.ets", MODEL), ("page.ets", PAGE)]);
    let snapshot = project.snapshot();
    let model = project.uri("model.ets");
    let position = project.position("model.ets", "app.model", 0);
    assert!(definitions(&snapshot, &model, position).is_empty());
    assert!(references(&snapshot, &model, position, true).is_empty());
    assert!(prepare_rename(&snapshot, &model, position).is_none());
}

const PACKAGE_SCOPE_DECL: &str = "\
package pkg.scope;

class C {
    value(): int {
        return 1;
    }
}
";

const PACKAGE_SCOPE_USE: &str = "\
package pkg.scope;

let instance: C = new C();
let value: int = instance.value();
";

#[test]
fn a_package_scoped_class_resolves_without_import() {
    let project = Project::static_ets(&[
        ("pkg/decl.ets", PACKAGE_SCOPE_DECL),
        ("pkg/use.ets", PACKAGE_SCOPE_USE),
    ]);
    let snapshot = project.snapshot();
    let use_uri = project.uri("pkg/use.ets");
    let decl_uri = project.uri("pkg/decl.ets");
    assert_eq!(
        definitions(&snapshot, &use_uri, project.position("pkg/use.ets", "C", 0)),
        vec![location(&decl_uri, PACKAGE_SCOPE_DECL, "C", 0)],
        "a class that is not exported is visible to its package sibling"
    );
}

// ---------------------------------------------------------------- package folder

const LIB_A: &str = "\
package pkg.lib;

export let first: int = 1;
";

const LIB_B: &str = "\
package pkg.lib;

export let second: int = 2;
";

const FOLDER_PAGE: &str = "\
import { first, second } from './lib';

let total: int = first + second;
";

#[test]
fn a_folder_import_publishes_every_module_of_its_package() {
    let project = Project::static_ets(&[
        ("lib/a.ets", LIB_A),
        ("lib/b.ets", LIB_B),
        ("page.ets", FOLDER_PAGE),
    ]);
    let snapshot = project.snapshot();
    let page = project.uri("page.ets");
    let a = project.uri("lib/a.ets");
    let b = project.uri("lib/b.ets");
    for (needle, occurrence, expected) in [
        ("first", 0, location(&a, LIB_A, "first", 0)),
        ("first", 1, location(&a, LIB_A, "first", 0)),
        ("second", 0, location(&b, LIB_B, "second", 0)),
        ("second", 1, location(&b, LIB_B, "second", 0)),
    ] {
        assert_eq!(
            definitions(
                &snapshot,
                &page,
                project.position("page.ets", needle, occurrence)
            ),
            vec![expected],
            "{needle} #{occurrence}"
        );
    }

    let references = sorted(references(
        &snapshot,
        &a,
        project.position("lib/a.ets", "first", 0),
        true,
    ));
    assert_eq!(
        references,
        vec![
            location(&a, LIB_A, "first", 0),
            location(&page, FOLDER_PAGE, "first", 0),
            location(&page, FOLDER_PAGE, "first", 1),
        ]
    );
}

// ---------------------------------------------------------------- re-exports

const BARREL: &str = "\
package app.barrel;

export { Widget } from './model';
";

const BARREL_PAGE: &str = "\
package app.main;

import { Widget } from './barrel';

let widget: Widget = new Widget();
";

#[test]
fn a_static_ets_re_export_navigates_through_the_barrel() {
    let mut project = Project::static_ets(&[
        ("model.ets", MODEL),
        ("barrel.ets", BARREL),
        ("page.ets", BARREL_PAGE),
    ]);
    let snapshot = project.snapshot();
    let model = project.uri("model.ets");
    let barrel = project.uri("barrel.ets");
    assert_eq!(
        definitions(
            &snapshot,
            &barrel,
            project.position("barrel.ets", "Widget", 0)
        ),
        vec![location(&model, MODEL, "Widget", 0)]
    );

    // The re-export is one symbol: renaming the declaration rewrites the
    // barrel's clause and the page's import and use.
    let edit = rename(
        &snapshot,
        &model,
        project.position("model.ets", "Widget", 0),
        "Gadget",
    )
    .expect("the rename request is valid")
    .expect("the re-exported declaration renames");
    let changed = project.apply(edit);
    assert_eq!(changed.len(), 3, "declaration, barrel and importer");
    assert!(changed["model.ets"].contains("class Gadget"));
    assert!(changed["barrel.ets"].contains("export { Gadget } from './model';"));
    assert!(changed["page.ets"].contains("import { Gadget } from './barrel';"));
    assert!(changed["page.ets"].contains("let widget: Gadget = new Gadget();"));
}

// ---------------------------------------------------------------- modifiers

const DECLS: &str = "\
package app.main;

final class Engine {
    value: int = 1;
}

native function start(engine: Engine): int;
";

const DECL_PAGE: &str = "\
package app.main;

let engine: Engine = new Engine();
let started: int = start(engine);
";

#[test]
fn final_and_native_declarations_bind_like_ordinary_declarations() {
    let mut project = Project::static_ets(&[("decls.ets", DECLS), ("page.ets", DECL_PAGE)]);
    let snapshot = project.snapshot();
    let page = project.uri("page.ets");
    let decls = project.uri("decls.ets");
    assert_eq!(
        definitions(&snapshot, &page, project.position("page.ets", "Engine", 0)),
        vec![location(&decls, DECLS, "Engine", 0)]
    );
    assert_eq!(
        definitions(&snapshot, &page, project.position("page.ets", "start", 0)),
        vec![location(&decls, DECLS, "start", 0)]
    );
    assert_prepare(
        prepare_rename(&snapshot, &page, project.position("page.ets", "Engine", 0)),
        DECL_PAGE,
        "Engine",
        0,
    );
    assert_prepare(
        prepare_rename(&snapshot, &page, project.position("page.ets", "start", 0)),
        DECL_PAGE,
        "start",
        0,
    );

    let edit = rename(
        &snapshot,
        &page,
        project.position("page.ets", "start", 0),
        "begin",
    )
    .expect("the rename request is valid")
    .expect("the native function renames");
    let changed = project.apply(edit);
    assert!(changed["decls.ets"].contains("native function begin"));
    assert!(changed["page.ets"].contains("begin(engine)"));
    let snapshot = project.snapshot();
    assert_eq!(
        definitions(&snapshot, &page, project.position("page.ets", "begin", 0)),
        vec![location(&decls, &changed["decls.ets"], "begin", 0)]
    );
}

// ---------------------------------------------------------------- SDK

#[test]
fn a_static_ets_sdk_import_navigates_to_the_declaration_file() {
    let page = "\
package app.main;

import { probe } from '@ohos.probe';

let value: int = probe;
";
    let declaration = "export declare const probe: number;\n";
    let fixture = SdkFixture::new()
        .project_file("build-profile.json5", BUILD_PROFILE_STATIC)
        .project_file(PAGE_REL, page)
        .sdk_file(format!("{SDK_API_REL}/@ohos.probe.d.ets"), declaration);
    let materialized = fixture.materialize().expect("the fixture materializes");
    let io = materialized.mem_io();
    let project = Arc::new(
        ProjectModel::discover_with_error(&materialized.project_root)
            .expect("the fixture project discovers"),
    );
    let sdk = Arc::new(SdkModel::load(io.as_ref(), materialized.sdk_root.clone()));
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    host.preload_project();
    let page_path = materialized.project_root.join(PAGE_REL);
    let page_uri = path_to_uri(&page_path);
    let declaration_path = materialized
        .sdk_root
        .join(SDK_API_REL)
        .join("@ohos.probe.d.ets");
    let declaration_uri = path_to_uri(&declaration_path);
    host.open(Document::from_path(page_uri.clone(), &page_path, 1, page));
    let snapshot = host.snapshot();

    // Occurrence 0 is the import specifier; occurrence 1 is the `probe` inside
    // `@ohos.probe`; occurrence 2 is the initializer use.
    for occurrence in [0, 2] {
        assert_eq!(
            definitions(&snapshot, &page_uri, position_of(page, "probe", occurrence)),
            vec![location(&declaration_uri, declaration, "probe", 0)],
            "probe #{occurrence}"
        );
    }
    // The SDK declaration is read-only input: prepareRename must not advertise
    // an edit that rename would have to refuse.
    assert!(
        prepare_rename(&snapshot, &page_uri, position_of(page, "probe", 0)).is_none(),
        "an SDK-owned declaration is not renameable"
    );
}

// ---------------------------------------------------------------- negative

#[test]
fn same_name_and_unresolved_package_members_fail_closed() {
    let duplicate_a = "package app.p;\n\nclass Duplicate {}\n";
    let duplicate_b = "package app.p;\n\nclass Duplicate {}\n";
    let page = "\
package app.p;

let one: Duplicate = new Duplicate();
let missing: Missing = new Missing();
";
    let project = Project::static_ets(&[
        ("dup/a.ets", duplicate_a),
        ("dup/b.ets", duplicate_b),
        ("page.ets", page),
    ]);
    let snapshot = project.snapshot();
    let page_uri = project.uri("page.ets");
    for name in ["Duplicate", "Missing"] {
        let position = project.position("page.ets", name, 0);
        assert!(
            definitions(&snapshot, &page_uri, position).is_empty(),
            "{name} has no single declaration"
        );
        assert!(
            references(&snapshot, &page_uri, position, true).is_empty(),
            "{name} has no references"
        );
        assert!(
            prepare_rename(&snapshot, &page_uri, position).is_none(),
            "{name} is not renameable"
        );
    }

    let mixed_a = "package app.mixed;\n\nexport let value: int = 1;\n";
    let mixed_b = "let noHeader: int = 2;\n";
    let mixed_page = "\
package app.main;

import { value } from './mixed';

let use: int = value;
";
    let project = Project::static_ets(&[
        ("mixed/a.ets", mixed_a),
        ("mixed/b.ets", mixed_b),
        ("page.ets", mixed_page),
    ]);
    let snapshot = project.snapshot();
    let page_uri = project.uri("page.ets");
    let a_uri = project.uri("mixed/a.ets");
    let b_uri = project.uri("mixed/b.ets");
    let mixed = definitions(
        &snapshot,
        &page_uri,
        project.position("page.ets", "value", 0),
    );
    assert!(
        mixed
            .iter()
            .all(|location| location.uri.as_str() != a_uri && location.uri.as_str() != b_uri),
        "a folder that mixes a headerless module is not a package folder"
    );

    let duplicate_a = "package app.dup;\n\nexport let value: int = 1;\n";
    let duplicate_b = "package app.dup;\n\nexport let value: int = 2;\n";
    let duplicate_page = "\
package app.main;

import { value } from './dup';

let use: int = value;
";
    let project = Project::static_ets(&[
        ("dup/a.ets", duplicate_a),
        ("dup/b.ets", duplicate_b),
        ("page.ets", duplicate_page),
    ]);
    let snapshot = project.snapshot();
    let page_uri = project.uri("page.ets");
    let a_uri = project.uri("dup/a.ets");
    let b_uri = project.uri("dup/b.ets");
    let duplicate = definitions(
        &snapshot,
        &page_uri,
        project.position("page.ets", "value", 0),
    );
    assert!(
        duplicate
            .iter()
            .all(|location| location.uri.as_str() != a_uri && location.uri.as_str() != b_uri),
        "two package modules exporting one name are refused"
    );
}

// ---------------------------------------------------------------- collisions

const COLLISION: &str = "\
package app.model;

export class app {}

let value: app = new app();
";

#[test]
fn package_header_tokens_never_name_a_member() {
    let mut project = Project::static_ets(&[("collision.ets", COLLISION)]);
    let snapshot = project.snapshot();
    let uri = project.uri("collision.ets");
    let header = project.position("collision.ets", "app", 0);

    assert!(
        definitions(&snapshot, &uri, header).is_empty(),
        "the package header's `app` is identity, not the same-named class"
    );
    assert!(
        references(&snapshot, &uri, header, true).is_empty(),
        "the package header contributes no occurrence"
    );
    assert!(
        prepare_rename(&snapshot, &uri, header).is_none(),
        "the package header is not renameable"
    );

    // The member still owns its own declaration and uses, and a member rename
    // leaves the header byte-for-byte alone.
    assert_eq!(
        definitions(&snapshot, &uri, project.position("collision.ets", "app", 2)),
        vec![location(&uri, COLLISION, "app", 1)]
    );
    let references = sorted(references(
        &snapshot,
        &uri,
        project.position("collision.ets", "app", 1),
        true,
    ));
    assert_eq!(
        references,
        vec![
            location(&uri, COLLISION, "app", 1),
            location(&uri, COLLISION, "app", 2),
            location(&uri, COLLISION, "app", 3),
        ],
        "only the class declaration, type use and constructor"
    );
    let edit = rename(
        &snapshot,
        &uri,
        project.position("collision.ets", "app", 2),
        "thing",
    )
    .expect("the rename request is valid")
    .expect("the class renames");
    let changed = project.apply(edit);
    assert_eq!(changed.len(), 1);
    assert!(changed["collision.ets"].starts_with("package app.model;"));
    assert!(changed["collision.ets"].contains("class thing"));
    assert!(changed["collision.ets"].contains("let value: thing = new thing();"));
}

const MEMBER_COLLISION: &str = "\
package app.model;

class Holder {
    app: int = 1;
}

let holder: Holder = new Holder();
let member: int = holder.app;
";

#[test]
fn package_header_never_joins_a_member_occurrence_set() {
    let project = Project::static_ets(&[("member.ets", MEMBER_COLLISION)]);
    let snapshot = project.snapshot();
    let uri = project.uri("member.ets");
    let references = sorted(references(
        &snapshot,
        &uri,
        project.position("member.ets", "app", 1),
        true,
    ));
    assert_eq!(
        references,
        vec![
            location(&uri, MEMBER_COLLISION, "app", 1),
            location(&uri, MEMBER_COLLISION, "app", 2),
        ],
        "the member's declaration and access, never the package header"
    );
    assert_eq!(
        definitions(&snapshot, &uri, project.position("member.ets", "app", 2)),
        vec![location(&uri, MEMBER_COLLISION, "app", 1)]
    );
}

const STATIC_HEADER_COLLISION: &str = "\
package app.model;

class app {
    static model: int = 1;
}
";

#[test]
fn a_static_member_collision_never_captures_a_package_header() {
    let project = Project::static_ets(&[("static.ets", STATIC_HEADER_COLLISION)]);
    let snapshot = project.snapshot();
    let uri = project.uri("static.ets");
    for needle in ["app", "model"] {
        let header = project.position("static.ets", needle, 0);
        assert!(
            definitions(&snapshot, &uri, header).is_empty(),
            "header `{needle}` has no declaration"
        );
        assert!(
            references(&snapshot, &uri, header, true).is_empty(),
            "header `{needle}` has no occurrences"
        );
        assert!(
            prepare_rename(&snapshot, &uri, header).is_none(),
            "header `{needle}` is not renameable"
        );
        assert!(
            rename(&snapshot, &uri, header, "renamed")
                .expect("the rename request is valid")
                .is_none(),
            "header `{needle}` refuses rename"
        );
    }
}

const NAMESPACE_HEADER_COLLISION: &str = "\
package app.model;

namespace app {
    export class model {}
}
";

#[test]
fn a_namespace_member_collision_never_captures_a_package_header() {
    let project = Project::static_ets(&[("namespace.ets", NAMESPACE_HEADER_COLLISION)]);
    let snapshot = project.snapshot();
    let uri = project.uri("namespace.ets");
    let header = project.position("namespace.ets", "model", 0);
    assert!(definitions(&snapshot, &uri, header).is_empty());
    assert!(references(&snapshot, &uri, header, true).is_empty());
    assert!(prepare_rename(&snapshot, &uri, header).is_none());
    assert!(
        rename(&snapshot, &uri, header, "renamed")
            .expect("the rename request is valid")
            .is_none()
    );
}

const QUALIFIED_HEADER_COLLISION: &str = "\
package app.model;

namespace app {
    export class model {}
}

let value = app.model;
";

#[test]
fn a_qualified_member_rename_ignores_the_package_header() {
    let mut project = Project::static_ets(&[("qualified.ets", QUALIFIED_HEADER_COLLISION)]);
    let snapshot = project.snapshot();
    let uri = project.uri("qualified.ets");
    let references = sorted(references(
        &snapshot,
        &uri,
        project.position("qualified.ets", "model", 1),
        true,
    ));
    assert_eq!(
        references,
        vec![
            location(&uri, QUALIFIED_HEADER_COLLISION, "model", 1),
            location(&uri, QUALIFIED_HEADER_COLLISION, "model", 2),
        ],
        "the qualified member set excludes the header's dotted segment"
    );
    let edit = rename(
        &snapshot,
        &uri,
        project.position("qualified.ets", "model", 1),
        "renamed",
    )
    .expect("the rename request is valid")
    .expect("the qualified member renames");
    let changed = project.apply(edit);
    assert_eq!(changed.len(), 1);
    assert!(changed["qualified.ets"].starts_with("package app.model;"));
    assert!(changed["qualified.ets"].contains("class renamed"));
    assert!(changed["qualified.ets"].contains("app.renamed;"));
}

const OBJECT_HEADER: &str = "\
package o.model;

function f() {
    const object = { model: 1 };
    const read = object.model;
}
";

const NESTED_OBJECT_HEADER: &str = "\
namespace outer {
    package o.model;
}

const object = { model: 1 };
const read = object.model;
";

#[test]
fn object_property_renames_ignore_top_level_and_nested_headers() {
    for (file, text) in [
        ("object.ets", OBJECT_HEADER),
        ("nested_object.ets", NESTED_OBJECT_HEADER),
    ] {
        let mut project = Project::static_ets(&[(file, text)]);
        let snapshot = project.snapshot();
        let uri = project.uri(file);
        let key = project.position(file, "model", 1);
        assert!(
            prepare_rename(&snapshot, &uri, key).is_some(),
            "{file}: the object key is renameable"
        );
        let edit = rename(&snapshot, &uri, key, "renamed")
            .expect("the rename request is valid")
            .expect("the object property renames despite the header collision");
        let changed = project.apply(edit);
        assert_eq!(changed.len(), 1);
        assert!(
            changed[file].starts_with("package o.model;")
                || changed[file].starts_with("namespace outer {")
        );
        assert!(changed[file].contains("{ renamed: 1 }"));
        assert!(changed[file].contains("object.renamed"));
        assert!(!changed[file].contains("package o.renamed"));
    }
}

#[test]
fn a_function_local_object_property_is_not_a_package_member() {
    let source = "\
package app.local;

function f() {
    const object = { model: 1 };
    const read = object.model;
}
";
    let mut project = Project::static_ets(&[("local.ets", source)]);
    let snapshot = project.snapshot();
    let uri = project.uri("local.ets");
    let key = project.position("local.ets", "model", 0);
    assert!(prepare_rename(&snapshot, &uri, key).is_some());
    let edit = rename(&snapshot, &uri, key, "renamed")
        .expect("the rename request is valid")
        .expect("a function-local object property is not package-reachable");
    let changed = project.apply(edit);
    assert_eq!(changed.len(), 1);
    assert!(changed["local.ets"].contains("{ renamed: 1 }"));
    assert!(changed["local.ets"].contains("object.renamed"));
}

#[test]
fn a_package_visible_object_value_still_refuses_a_property_rename() {
    let source = "\
package app.visible;

const object = { model: 1 };
const read = object.model;
";
    let project = Project::static_ets(&[("visible.ets", source)]);
    let snapshot = project.snapshot();
    let uri = project.uri("visible.ets");
    let key = project.position("visible.ets", "model", 0);
    assert!(
        prepare_rename(&snapshot, &uri, key).is_none(),
        "a package-visible object value escapes the declaring file"
    );
    let error = rename(&snapshot, &uri, key, "renamed")
        .expect_err("the value-export route refuses the package-visible object");
    assert!(
        format!("{error:?}").contains("object value"),
        "the refusal names the escaping object value: {error:?}"
    );
}

#[test]
fn duplicate_and_namespace_nested_package_headers_are_inert() {
    let duplicate = "package app.model;\npackage app.other;\n\nexport class other {}\n";
    let nested = "namespace outer {\n    package app.model;\n    export class model {}\n}\n";
    let project = Project::static_ets(&[("duplicate.ets", duplicate), ("nested.ets", nested)]);
    let snapshot = project.snapshot();
    for (file, needle, occurrence) in [("duplicate.ets", "other", 0), ("nested.ets", "model", 0)] {
        let uri = project.uri(file);
        let position = project.position(file, needle, occurrence);
        assert!(
            definitions(&snapshot, &uri, position).is_empty(),
            "{file} header `{needle}` has no declaration"
        );
        assert!(
            references(&snapshot, &uri, position, true).is_empty(),
            "{file} header `{needle}` has no occurrences"
        );
        assert!(
            prepare_rename(&snapshot, &uri, position).is_none(),
            "{file} header `{needle}` is not renameable"
        );
        assert!(
            rename(&snapshot, &uri, position, "renamed")
                .expect("the rename request is valid")
                .is_none(),
            "{file} header `{needle}` refuses rename"
        );
    }
}

const FOREIGN_HEADER: &str = "package other.app;\n";

#[test]
fn a_foreign_package_header_does_not_refuse_a_member_rename() {
    let mut project = Project::static_ets(&[
        ("member.ets", MEMBER_COLLISION),
        ("foreign.ets", FOREIGN_HEADER),
    ]);
    let snapshot = project.snapshot();
    let member = project.uri("member.ets");
    let edit = rename(
        &snapshot,
        &member,
        project.position("member.ets", "app", 1),
        "renamed",
    )
    .expect("the rename request is valid")
    .expect("a foreign package header is not an undecidable member spelling");
    let changed = project.apply(edit);
    assert_eq!(changed.len(), 1);
    assert!(changed["member.ets"].contains("renamed: int = 1;"));
    assert!(changed["member.ets"].contains("holder.renamed;"));
    assert_eq!(project.text("foreign.ets"), FOREIGN_HEADER);
}

// ---------------------------------------------------------------- folder scope

const SAME_STEM_FILE: &str = "\
package pkg.lib;

export let fileOnly: int = 0;
";

const SAME_STEM_FOLDER: &str = "\
package pkg.lib;

export let inFolder: int = 1;
";

const SAME_STEM_PAGE: &str = "\
import { inFolder, fileOnly } from './lib';

let use: int = inFolder + fileOnly;
";

#[test]
fn a_package_folder_wins_over_a_same_stem_file() {
    let project = Project::static_ets(&[
        ("lib.ets", SAME_STEM_FILE),
        ("lib/a.ets", SAME_STEM_FOLDER),
        ("page.ets", SAME_STEM_PAGE),
    ]);
    let snapshot = project.snapshot();
    let page = project.uri("page.ets");
    let folder = project.uri("lib/a.ets");
    let file = project.uri("lib.ets");
    for occurrence in [0, 1] {
        assert_eq!(
            definitions(
                &snapshot,
                &page,
                project.position("page.ets", "inFolder", occurrence)
            ),
            vec![location(&folder, SAME_STEM_FOLDER, "inFolder", 0)],
            "the folder module owns `inFolder` #{occurrence}"
        );
    }
    assert!(
        definitions(
            &snapshot,
            &page,
            project.position("page.ets", "fileOnly", 0)
        )
        .iter()
        .all(|location| location.uri.as_str() != file),
        "the same-stem file is not part of the package-folder import"
    );
}

#[test]
fn a_folder_import_sees_only_that_folders_package_modules() {
    let left = "package pkg.lib;\n\nexport let left: int = 1;\n";
    let right = "package pkg.lib;\n\nexport let right: int = 2;\n";
    let page = "\
import { left, right } from './left';

let use: int = left + right;
";
    let project = Project::static_ets(&[
        ("left/a.ets", left),
        ("right/a.ets", right),
        ("page.ets", page),
    ]);
    let snapshot = project.snapshot();
    let page_uri = project.uri("page.ets");
    assert_eq!(
        definitions(
            &snapshot,
            &page_uri,
            project.position("page.ets", "left", 0)
        ),
        vec![location(&project.uri("left/a.ets"), left, "left", 0)]
    );
    let right_definitions = definitions(
        &snapshot,
        &page_uri,
        project.position("page.ets", "right", 0),
    );
    assert!(
        right_definitions
            .iter()
            .all(|location| location.uri.as_str() != project.uri("right/a.ets")),
        "a sibling folder of the same package is not imported"
    );
}

// ---------------------------------------------------------------- merges

const MERGED: &str = "\
package app.merge;

function pick(value: int): int;
function pick(value: String): int;
function pick(value: int | String): int {
    return 1;
}

class Item {}
interface Item {
    label: String;
}
";

const MERGED_PAGE: &str = "\
package app.merge;

let a: int = pick(1);
let b: Item = new Item();
";

#[test]
fn legal_package_overloads_and_class_interface_merges_resolve_as_one_group() {
    let mut project = Project::static_ets(&[("merged.ets", MERGED), ("page.ets", MERGED_PAGE)]);
    let snapshot = project.snapshot();
    let merged = project.uri("merged.ets");
    let page = project.uri("page.ets");

    assert_eq!(
        definitions(&snapshot, &page, project.position("page.ets", "pick", 0)),
        vec![
            location(&merged, MERGED, "pick", 0),
            location(&merged, MERGED, "pick", 1),
            location(&merged, MERGED, "pick", 2),
        ],
        "the overload group answers every signature"
    );
    assert_eq!(
        definitions(&snapshot, &page, project.position("page.ets", "Item", 0)),
        vec![
            location(&merged, MERGED, "Item", 0),
            location(&merged, MERGED, "Item", 1),
        ],
        "the class/interface merge answers both declaration tokens"
    );

    let pick_references = sorted(references(
        &snapshot,
        &merged,
        project.position("merged.ets", "pick", 0),
        true,
    ));
    assert_eq!(pick_references.len(), 4, "3 declarations + the page call");
    assert!(pick_references.iter().any(|location| {
        location.uri.as_str() == page && location.range == range_of(MERGED_PAGE, "pick", 0)
    }));
    let merged_references = sorted(references(
        &snapshot,
        &merged,
        project.position("merged.ets", "Item", 0),
        true,
    ));
    assert_eq!(
        merged_references.len(),
        4,
        "class + interface declarations and two page uses"
    );

    let edit = rename(
        &snapshot,
        &merged,
        project.position("merged.ets", "pick", 1),
        "choose",
    )
    .expect("the rename request is valid")
    .expect("the overload group renames");
    let changed = project.apply(edit);
    assert_eq!(changed.len(), 2);
    assert!(changed["merged.ets"].contains("function choose(value: int): int;"));
    assert!(changed["merged.ets"].contains("function choose(value: String): int;"));
    assert!(changed["merged.ets"].contains("function choose(value: int | String): int {"));
    assert!(changed["page.ets"].contains("let a: int = choose(1);"));

    let snapshot = project.snapshot();
    let edit = rename(
        &snapshot,
        &merged,
        project.position("merged.ets", "Item", 0),
        "Entry",
    )
    .expect("the rename request is valid")
    .expect("the class/interface merge renames");
    let changed = project.apply(edit);
    assert_eq!(changed.len(), 2);
    assert!(changed["merged.ets"].contains("class Entry {}"));
    assert!(changed["merged.ets"].contains("interface Entry {"));
    assert!(changed["page.ets"].contains("let b: Entry = new Entry();"));

    let snapshot = project.snapshot();
    assert_eq!(
        definitions(&snapshot, &page, project.position("page.ets", "choose", 0)),
        vec![
            location(&merged, &changed["merged.ets"], "choose", 0),
            location(&merged, &changed["merged.ets"], "choose", 1),
            location(&merged, &changed["merged.ets"], "choose", 2),
        ]
    );
}

// ---------------------------------------------------------------- shadowing

#[test]
fn local_and_imported_bindings_shadow_the_package_scope() {
    let local_page = "\
package app.model;

class Widget {}

let widget: Widget = new Widget();
";
    let imported_page = "\
package app.model;

import { Widget } from './other';

let widget: Widget = new Widget();
";
    let other = "package app.other;\n\nexport class Widget {}\n";
    let project = Project::static_ets(&[
        ("model.ets", MODEL),
        ("local.ets", local_page),
        ("imported.ets", imported_page),
        ("other.ets", other),
    ]);
    let snapshot = project.snapshot();
    let local_uri = project.uri("local.ets");
    let imported_uri = project.uri("imported.ets");
    let other_uri = project.uri("other.ets");
    let model_uri = project.uri("model.ets");

    assert_eq!(
        definitions(
            &snapshot,
            &local_uri,
            project.position("local.ets", "Widget", 0)
        ),
        vec![location(&local_uri, local_page, "Widget", 0)],
        "the local declaration shadows the package member"
    );
    let local_references = references(
        &snapshot,
        &local_uri,
        project.position("local.ets", "Widget", 0),
        true,
    );
    assert!(
        local_references
            .iter()
            .all(|location| location.uri.as_str() != model_uri),
        "the shadowed package member is outside the local occurrence set"
    );

    assert_eq!(
        definitions(
            &snapshot,
            &imported_uri,
            project.position("imported.ets", "Widget", 1)
        ),
        vec![location(&other_uri, other, "Widget", 0)],
        "the import binding shadows the package member"
    );
}

#[test]
fn package_identity_is_scoped_to_one_compilation_unit() {
    let entry_decl = "package app.model;\n\nclass EntryOnly {}\n";
    let entry_page = "\
package app.model;

let own: EntryOnly = new EntryOnly();
let foreign: FeatureOnly = new FeatureOnly();
";
    let feature_decl = "package app.model;\n\nclass FeatureOnly {}\n";
    let feature_page = "\
package app.model;

let own: FeatureOnly = new FeatureOnly();
";
    let project = Project::with_modules(
        &[
            ("entry", "decl.ets", entry_decl),
            ("entry", "page.ets", entry_page),
            ("feature", "decl.ets", feature_decl),
            ("feature", "page.ets", feature_page),
        ],
        BUILD_PROFILE_TWO_MODULES,
        &["entry", "feature"],
    );
    let snapshot = project.snapshot();
    let entry_page = project.uri_in("entry", "page.ets");
    let entry_decl_uri = project.uri_in("entry", "decl.ets");
    let feature_page = project.uri_in("feature", "page.ets");
    let feature_decl_uri = project.uri_in("feature", "decl.ets");

    assert_eq!(
        definitions(
            &snapshot,
            &entry_page,
            project.position_in("entry", "page.ets", "EntryOnly", 0)
        ),
        vec![location(&entry_decl_uri, entry_decl, "EntryOnly", 0)],
        "the entry module sees its own package declaration"
    );
    assert!(
        definitions(
            &snapshot,
            &entry_page,
            project.position_in("entry", "page.ets", "FeatureOnly", 0)
        )
        .is_empty(),
        "a same-named package in another module is a different compilation unit"
    );
    assert_eq!(
        definitions(
            &snapshot,
            &feature_page,
            project.position_in("feature", "page.ets", "FeatureOnly", 0)
        ),
        vec![location(&feature_decl_uri, feature_decl, "FeatureOnly", 0)]
    );
}

// ---------------------------------------------------------------- re-export folder

const FOLDER_BARREL: &str = "\
package app.barrel;

export { Widget } from './widgets';
";

const FOLDER_BARREL_PAGE: &str = "\
package app.main;

import { Widget } from './barrel';

let widget: Widget = new Widget();
";

#[test]
fn a_named_re_export_aggregates_a_package_folder() {
    let mut project = Project::static_ets(&[
        ("widgets/a.ets", MODEL),
        ("barrel.ets", FOLDER_BARREL),
        ("page.ets", FOLDER_BARREL_PAGE),
    ]);
    let snapshot = project.snapshot();
    let model = project.uri("widgets/a.ets");
    let barrel = project.uri("barrel.ets");
    let page = project.uri("page.ets");
    assert_eq!(
        definitions(
            &snapshot,
            &barrel,
            project.position("barrel.ets", "Widget", 0)
        ),
        vec![location(&model, MODEL, "Widget", 0)],
        "the barrel clause forwards through the folder"
    );
    assert_eq!(
        definitions(&snapshot, &page, project.position("page.ets", "Widget", 0)),
        vec![location(&model, MODEL, "Widget", 0)]
    );

    let edit = rename(
        &snapshot,
        &model,
        project.position("widgets/a.ets", "Widget", 0),
        "Gadget",
    )
    .expect("the rename request is valid")
    .expect("the folder re-export renames");
    let changed = project.apply(edit);
    assert_eq!(changed.len(), 3);
    assert!(changed["barrel.ets"].contains("export { Gadget } from './widgets';"));
    assert!(changed["page.ets"].contains("import { Gadget } from './barrel';"));
}

#[test]
fn ordinary_mode_keeps_path_and_import_resolution() {
    let model = "export class Widget {}\n";
    let page = "let widget: Widget = new Widget();\n";
    let project = Project::ordinary(&[("model.ets", model), ("page.ets", page)]);
    let snapshot = project.snapshot();
    let page_uri = project.uri("page.ets");
    assert!(
        definitions(
            &snapshot,
            &page_uri,
            project.position("page.ets", "Widget", 0)
        )
        .is_empty(),
        "an unimported sibling is not visible without a package header"
    );
    assert!(
        prepare_rename(
            &snapshot,
            &page_uri,
            project.position("page.ets", "Widget", 0)
        )
        .is_none()
    );
}
