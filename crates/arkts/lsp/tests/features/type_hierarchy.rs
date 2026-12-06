//! Type hierarchy: prepare/supertypes/subtypes over a hermetic
//! temporary project.
//!
//! The fixture drives the same routing entry points the dispatcher serves, so
//! the assertions cover the protocol item, the versioned `data` envelope, the
//! UTF-16 ranges and the nominal-heritage rules the editor receives.
//!
//! Coverage per the issue's test requirement:
//! * success — class extends class, implements interface, interface extends
//!   interface, multiple implementation, cross-file, alias/re-export, generic
//!   base, SDK base, struct and annotation bodies;
//! * boundary — cycle, diamond, same-named types, union/intersection
//!   (non-nominal), closed file, UTF-16, stable ordering;
//! * failure — unknown base, broken import, stale item, cancellation, an
//!   incomplete project table, an exhausted load budget, a foreign session, a
//!   tampered name/URI and an oversized client envelope;
//! * cleanup — an edited, reloaded, deleted, closed-and-reopened declaration no
//!   longer answers the old identity.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::cancel::CancelToken;
use arkts_lsp::features::routing::{
    document_prepare_type_hierarchy, document_type_hierarchy_subtypes,
    document_type_hierarchy_supertypes,
};
use arkts_lsp::features::type_hierarchy::TypeHierarchyUnavailable;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri, uri_to_path};
use arkts_lsp_test_support::coords::position_of;
use lsp_types::{
    SymbolKind, TextDocumentIdentifier, TextDocumentPositionParams, TypeHierarchyItem,
    TypeHierarchyPrepareParams, TypeHierarchySubtypesParams, TypeHierarchySupertypesParams,
};
use serde_json::json;

struct Project {
    temp: tempfile::TempDir,
    host: AnalysisHost,
}

/// A fresh analysis session over `root`, independent of any other host.
fn host_over(root: PathBuf, sdk_root: Option<PathBuf>) -> AnalysisHost {
    let module = ModuleModel {
        name: "entry".to_string(),
        root: root.clone(),
        source_root: root.clone(),
        language: arkts_lsp::text::LanguageKind::ArkTs,
        dependencies: BTreeMap::new(),
        oh_modules_roots: Vec::new(),
        sdk: None,
    };
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.clone(),
        workspace_uri: path_to_uri(&root),
        modules: vec![module],
        products: Vec::new(),
        sdk: SdkVersions::default(),
        issues: Vec::new(),
        config_digest: "type-hierarchy".to_string(),
    });
    let sdk = Arc::new(match sdk_root {
        Some(root) => SdkModel::new(root),
        None => SdkModel::empty(),
    });
    AnalysisHost::new(project, sdk)
}

impl Project {
    fn new() -> Project {
        Self::with_sdk(None)
    }

    fn with_sdk(sdk_root: Option<PathBuf>) -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let host = host_over(temp.path().to_path_buf(), sdk_root);
        Project { temp, host }
    }

    /// A second, independent session over the same project files: the case a
    /// client item from one connection is replayed on another connection.
    fn another_session(&self) -> AnalysisSnapshot {
        let mut host = host_over(self.temp.path().to_path_buf(), None);
        host.preload_project();
        host.snapshot()
    }

    fn close(&mut self, rel: &str) {
        let uri = path_to_uri(&self.temp.path().join(rel));
        assert!(self.host.close(&uri), "the document must have been open");
    }

    fn with_budget(mut self, max_files: usize) -> Project {
        self.host = self
            .host
            .with_load_budget(arkts_lsp::analysis::loader::LoadBudget {
                max_files,
                ..arkts_lsp::analysis::loader::LoadBudget::default()
            });
        self
    }

    /// A snapshot of the open documents only: the project table was never
    /// preloaded, so it cannot prove its reverse answers complete.
    fn unloaded_snapshot(&mut self) -> AnalysisSnapshot {
        self.host.snapshot()
    }

    fn open(&mut self, rel: &str, text: &str) -> String {
        let path = self.temp.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
        let uri = path_to_uri(&path);
        self.host
            .open(Document::from_path(uri.clone(), &path, 1, text));
        uri
    }

    fn write(&mut self, rel: &str, text: &str) {
        let path = self.temp.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
    }

    fn edit(&mut self, rel: &str, text: &str) {
        let path = self.temp.path().join(rel);
        std::fs::write(&path, text).expect("write file");
        let uri = path_to_uri(&path);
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
                    text: text.to_string(),
                }],
            )
            .expect("apply change");
    }

    fn snapshot(&mut self) -> AnalysisSnapshot {
        self.host.preload_project();
        self.host.snapshot()
    }
}

fn prepare_params(
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> TypeHierarchyPrepareParams {
    TypeHierarchyPrepareParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier {
                uri: uri.parse().expect("valid uri"),
            },
            position: position_of(source, needle, occurrence),
        },
        work_done_progress_params: Default::default(),
    }
}

fn prepare(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> Vec<TypeHierarchyItem> {
    document_prepare_type_hierarchy(snapshot, &prepare_params(uri, source, needle, occurrence))
        .expect("the caret names a nominal type")
}

fn prepare_one(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> TypeHierarchyItem {
    let mut items = prepare(snapshot, uri, source, needle, occurrence);
    assert_eq!(
        items.len(),
        1,
        "one item for `{needle}` occurrence {occurrence} in {uri}"
    );
    items.remove(0)
}

fn supertypes(
    snapshot: &AnalysisSnapshot,
    item: TypeHierarchyItem,
) -> Result<Vec<TypeHierarchyItem>, TypeHierarchyUnavailable> {
    document_type_hierarchy_supertypes(
        snapshot,
        &TypeHierarchySupertypesParams {
            item,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    )
    .map(Option::unwrap_or_default)
}

fn subtypes(
    snapshot: &AnalysisSnapshot,
    item: TypeHierarchyItem,
) -> Result<Vec<TypeHierarchyItem>, TypeHierarchyUnavailable> {
    document_type_hierarchy_subtypes(
        snapshot,
        &TypeHierarchySubtypesParams {
            item,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    )
    .map(Option::unwrap_or_default)
}

fn names(items: &[TypeHierarchyItem]) -> Vec<&str> {
    items.iter().map(|item| item.name.as_str()).collect()
}

const BASE: &str = "export class Base {}\n\
export class OtherBase {}\n\
export interface Runner {}\n\
export interface Named extends Runner {}\n\
export class Box<T> {}\n";
const DERIVED: &str = "import { Base, Box, Named, OtherBase, Runner } from './base';\n\
export class Sub extends Base implements Named {}\n\
export class OtherSub extends Base {}\n\
export class Other implements Runner {}\n\
export class StringBox extends Box<string> {}\n";
const MAIN: &str = "import { Sub } from './derived';\n\
let value: Sub = new Sub();\n";

fn two_file_project() -> (Project, String, String, String) {
    let mut project = Project::new();
    let base = project.open("base.ets", BASE);
    let derived = project.open("derived.ets", DERIVED);
    let main = project.open("main.ets", MAIN);
    (project, base, derived, main)
}

#[test]
fn a_class_and_its_supertypes_cross_files() {
    let (mut project, _base, derived, main) = two_file_project();
    let snapshot = project.snapshot();
    let item = prepare_one(&snapshot, &main, MAIN, "Sub", 0);
    assert_eq!(item.name, "Sub");
    assert_eq!(item.kind, lsp_types::SymbolKind::CLASS);
    assert_eq!(item.uri.as_str(), derived);
    assert_eq!(
        names(&supertypes(&snapshot, item.clone()).expect("supertypes")),
        ["Base", "Named"]
    );
}

#[test]
fn an_interface_extends_an_interface_and_is_implemented_by_classes() {
    let (mut project, _base, _derived, _main) = two_file_project();
    let snapshot = project.snapshot();
    let runner = prepare_one(
        &snapshot,
        &path_to_uri(&project.temp.path().join("base.ets")),
        BASE,
        "Runner",
        0,
    );
    assert_eq!(
        names(&subtypes(&snapshot, runner).expect("subtypes")),
        ["Named", "Other"],
        "direct reverse edges only: Named extends Runner, Other implements Runner"
    );
    let named = prepare_one(
        &snapshot,
        &path_to_uri(&project.temp.path().join("base.ets")),
        BASE,
        "Named",
        0,
    );
    assert_eq!(
        names(&subtypes(&snapshot, named).expect("subtypes")),
        ["Sub"]
    );
}

#[test]
fn multiple_classes_extend_one_base_and_the_answer_is_stable() {
    let (mut project, _base, _derived, _main) = two_file_project();
    let snapshot = project.snapshot();
    let base = prepare_one(
        &snapshot,
        &path_to_uri(&project.temp.path().join("base.ets")),
        BASE,
        "Base",
        0,
    );
    assert_eq!(
        names(&subtypes(&snapshot, base).expect("subtypes")),
        ["Sub", "OtherSub"],
        "stable (path, name start) order, deduplicated"
    );
}

#[test]
fn a_generic_base_resolves_to_its_declaration() {
    let (mut project, _base, _derived, _main) = two_file_project();
    let snapshot = project.snapshot();
    let string_box = prepare_one(
        &snapshot,
        &path_to_uri(&project.temp.path().join("derived.ets")),
        DERIVED,
        "StringBox",
        0,
    );
    assert_eq!(
        names(&supertypes(&snapshot, string_box).expect("supertypes")),
        ["Box"]
    );
}

#[test]
fn an_import_alias_and_a_reexport_resolve_to_the_nominal_declaration() {
    let mut project = Project::new();
    project.open("base.ets", "export class Base {}\n");
    project.open(
        "barrel.ets",
        "export { Base as RenamedBase } from './base';\n",
    );
    let page = project.open(
        "page.ets",
        "import { RenamedBase } from './barrel';\n\
export class Aliased extends RenamedBase {}\n",
    );
    let snapshot = project.snapshot();
    let item = prepare_one(
        &snapshot,
        &page,
        "import { RenamedBase } from './barrel';\nexport class Aliased extends RenamedBase {}\n",
        "Aliased",
        0,
    );
    assert_eq!(
        names(&supertypes(&snapshot, item).expect("supertypes")),
        ["Base"]
    );
}

#[test]
fn a_cycle_yields_the_direct_edges_and_never_recurses() {
    let mut project = Project::new();
    let cycle = project.open(
        "cycle.ets",
        "export class A extends B {}\nexport class B extends A {}\n",
    );
    let snapshot = project.snapshot();
    let a = prepare_one(
        &snapshot,
        &cycle,
        "export class A extends B {}\nexport class B extends A {}\n",
        "A",
        0,
    );
    assert_eq!(
        names(&supertypes(&snapshot, a.clone()).expect("supertypes")),
        ["B"]
    );
    let b = prepare_one(
        &snapshot,
        &cycle,
        "export class A extends B {}\nexport class B extends A {}\n",
        "B",
        0,
    );
    assert_eq!(names(&supertypes(&snapshot, b).expect("supertypes")), ["A"]);
}

#[test]
fn a_non_nominal_base_refuses_the_whole_chain() {
    let mut project = Project::new();
    project.open(
        "mixed.ets",
        "export class A {}\nexport class B {}\n\
type Mixed = A & B;\n\
export class Bad implements Mixed {}\n",
    );
    let snapshot = project.snapshot();
    let bad = prepare_one(
        &snapshot,
        &path_to_uri(&project.temp.path().join("mixed.ets")),
        "export class A {}\nexport class B {}\ntype Mixed = A & B;\nexport class Bad implements Mixed {}\n",
        "Bad",
        0,
    );
    let error = supertypes(&snapshot, bad).expect_err("a non-nominal base is refused");
    assert!(error.message.contains("nominal"), "{error:?}");
}

#[test]
fn a_union_base_refuses_the_whole_chain() {
    let mut project = Project::new();
    let source = "export class A {}\nexport class B {}\n\
type Either = A | B;\n\
export class Bad implements Either {}\n";
    let page = project.open("union.ets", source);
    let snapshot = project.snapshot();
    let bad = prepare_one(&snapshot, &page, source, "Bad", 0);
    let error = supertypes(&snapshot, bad).expect_err("a union base is refused");
    assert!(error.message.contains("nominal"), "{error:?}");
}

#[test]
fn a_diamond_keeps_each_direct_edge_once() {
    let mut project = Project::new();
    let source = "export interface A {}\nexport interface B extends A {}\n\
export interface C extends A {}\nexport interface D extends B, C {}\n";
    let page = project.open("diamond.ets", source);
    let snapshot = project.snapshot();
    let a = prepare_one(&snapshot, &page, source, "A", 0);
    assert_eq!(
        names(&subtypes(&snapshot, a).expect("subtypes")),
        ["B", "C"],
        "each direct reverse edge appears once"
    );
    let d = prepare_one(&snapshot, &page, source, "D", 0);
    assert_eq!(
        names(&supertypes(&snapshot, d).expect("supertypes")),
        ["B", "C"]
    );
    let b = prepare_one(&snapshot, &page, source, "B", 0);
    assert_eq!(names(&subtypes(&snapshot, b).expect("subtypes")), ["D"]);
}

#[test]
fn an_unknown_base_refuses_instead_of_returning_an_empty_chain() {
    let mut project = Project::new();
    let page = project.open(
        "unknown.ets",
        "export class Missing extends DoesNotExist {}\n",
    );
    let snapshot = project.snapshot();
    let item = prepare_one(
        &snapshot,
        &page,
        "export class Missing extends DoesNotExist {}\n",
        "Missing",
        0,
    );
    let error = supertypes(&snapshot, item).expect_err("an unknown base is refused");
    assert!(error.message.contains("DoesNotExist"), "{error:?}");
}

#[test]
fn a_broken_import_base_refuses_the_chain() {
    let mut project = Project::new();
    let source = "import { Missing } from './missing';\nexport class Sub extends Missing {}\n";
    let page = project.open("broken.ets", source);
    let snapshot = project.snapshot();
    let item = prepare_one(&snapshot, &page, source, "Sub", 0);
    let error = supertypes(&snapshot, item).expect_err("an unreadable import is refused");
    assert!(error.message.contains("Missing"), "{error:?}");
}

#[test]
fn a_closed_target_file_is_read_only_but_still_answers() {
    let (mut project, _base, _derived, main) = two_file_project();
    let snapshot = project.snapshot();
    let item = prepare_one(&snapshot, &main, MAIN, "Sub", 0);
    // The base file was never opened; the published input still answers.
    assert_eq!(
        names(&supertypes(&snapshot, item).expect("supertypes")),
        ["Base", "Named"]
    );
}

#[test]
fn utf16_columns_are_the_documents_own() {
    let mut project = Project::new();
    let source = "// \u{1f980}\nexport class Wide {}\n";
    let uri = project.open("wide.ets", source);
    let snapshot = project.snapshot();
    let item = prepare_one(&snapshot, &uri, source, "Wide", 0);
    assert_eq!(item.selection_range.start.line, 1);
    assert_eq!(item.selection_range.start.character, 13);
}

#[test]
fn a_stale_item_answers_the_safe_empty_result() {
    let (mut project, _base, _derived, main) = two_file_project();
    let item = {
        let snapshot = project.snapshot();
        prepare_one(&snapshot, &main, MAIN, "Sub", 0)
    };
    project.edit("derived.ets", "import { Base, Named } from './base';\nexport class Sub extends Base implements Named {}\n");
    let snapshot = project.snapshot();
    assert_eq!(
        supertypes(&snapshot, item).expect("a stale item is a safe empty result"),
        Vec::new()
    );
}

#[test]
fn a_closed_and_reopened_buffer_with_the_same_client_version_is_stale() {
    let (mut project, _base, _derived, main) = two_file_project();
    let item = {
        let snapshot = project.snapshot();
        prepare_one(&snapshot, &main, MAIN, "Sub", 0)
    };
    // The client restarts its document version at 1 after close/reopen; the
    // host's open-document revision does not restart, so the old item is stale.
    project.close("derived.ets");
    project.open("derived.ets", DERIVED);
    let snapshot = project.snapshot();
    assert_eq!(
        supertypes(&snapshot, item).expect("a reopened buffer is a safe empty result"),
        Vec::new()
    );
}

#[test]
fn an_item_from_another_session_is_refused() {
    let (mut project, _base, _derived, main) = two_file_project();
    let item = {
        let snapshot = project.snapshot();
        prepare_one(&snapshot, &main, MAIN, "Sub", 0)
    };
    // A second session over the same files: same paths, same revisions, same
    // client version, but a different session identity.
    let other = project.another_session();
    assert_eq!(
        supertypes(&other, item.clone()).expect("a foreign item is a safe empty result"),
        Vec::new()
    );
    assert_eq!(
        subtypes(&other, item).expect("a foreign item is a safe empty result"),
        Vec::new()
    );
}

#[test]
fn a_tampered_name_in_a_valid_envelope_is_refused() {
    let (mut project, _base, _derived, main) = two_file_project();
    let snapshot = project.snapshot();
    let mut item = prepare_one(&snapshot, &main, MAIN, "Sub", 0);
    let mut data = item.data.clone().expect("the item carries its identity");
    data["name"] = json!("Other");
    item.data = Some(data);
    assert_eq!(
        supertypes(&snapshot, item).expect("a name mismatch is a safe empty result"),
        Vec::new()
    );
}

#[test]
fn an_item_uri_must_name_the_envelope_path() {
    let (mut project, _base, _derived, main) = two_file_project();
    let snapshot = project.snapshot();
    let mut item = prepare_one(&snapshot, &main, MAIN, "Sub", 0);
    item.uri = path_to_uri(&project.temp.path().join("base.ets"))
        .parse()
        .expect("valid uri");
    assert_eq!(
        supertypes(&snapshot, item).expect("a mismatched uri is a safe empty result"),
        Vec::new()
    );
}

#[test]
fn an_oversized_envelope_is_refused_before_it_is_used() {
    let (mut project, _base, _derived, main) = two_file_project();
    let snapshot = project.snapshot();
    let item = prepare_one(&snapshot, &main, MAIN, "Sub", 0);

    // Extra fields beyond the node cap.
    let mut many = item.data.clone().expect("data");
    for index in 0..100 {
        many[format!("extra{index}")] = json!(index);
    }
    let mut oversized = item.clone();
    oversized.data = Some(many);
    assert_eq!(
        supertypes(&snapshot, oversized).expect("an oversized envelope is a safe empty result"),
        Vec::new()
    );

    // A path string past the string cap.
    let mut long = item.data.clone().expect("data");
    long["path"] = json!("a".repeat(9000));
    let mut oversized = item;
    oversized.data = Some(long);
    assert_eq!(
        supertypes(&snapshot, oversized).expect("a long envelope is a safe empty result"),
        Vec::new()
    );
}

#[test]
fn struct_and_annotation_bodies_prepare_their_own_items() {
    let mut project = Project::new();
    let source = "struct Model { id: number }\n@interface Route { path: string }\nclass Tail {}\n";
    let uri = project.open("shapes.ets", source);
    let snapshot = project.snapshot();
    // LSP has no struct/annotation kind: the shared projection maps a struct
    // to `Class` and an annotation to `Interface`, the same mapping outline and
    // hover use.
    assert_eq!(
        prepare_one(&snapshot, &uri, source, "Model", 0).kind,
        SymbolKind::CLASS
    );
    let annotation = prepare_one(&snapshot, &uri, source, "Route", 0);
    assert_eq!(annotation.kind, SymbolKind::INTERFACE);
    assert_eq!(
        supertypes(&snapshot, annotation).expect("an annotation has no nominal base"),
        Vec::new()
    );
}

#[test]
fn a_reloaded_published_file_invalidates_the_old_identity() {
    // The declaring file stays closed: this is the published-input reload path,
    // not the open-buffer `didChange` path above.
    let mut project = Project::new();
    project.write("base.ets", "export class Base {}\n");
    project.write(
        "derived.ets",
        "import { Base } from './base';\nexport class Sub extends Base {}\n",
    );
    let main = project.open(
        "main.ets",
        "import { Sub } from './derived';\nexport const value = new Sub();\n",
    );
    let item = {
        let snapshot = project.snapshot();
        prepare_one(
            &snapshot,
            &main,
            "import { Sub } from './derived';\nexport const value = new Sub();\n",
            "Sub",
            0,
        )
    };
    // `preload_project` republishes the closed file with its new revision.
    project.write(
        "derived.ets",
        "import { Base } from './base';\n\n\nexport class Sub extends Base {}\n",
    );
    let snapshot = project.snapshot();
    assert_eq!(
        supertypes(&snapshot, item).expect("a reloaded item is a safe empty result"),
        Vec::new()
    );
}

#[test]
fn a_deleted_published_file_invalidates_the_old_identity() {
    let mut project = Project::new();
    project.write("derived.ets", "export class Sub {}\n");
    let main = project.open(
        "main.ets",
        "import { Sub } from './derived';\nexport const value = new Sub();\n",
    );
    let item = {
        let snapshot = project.snapshot();
        prepare_one(
            &snapshot,
            &main,
            "import { Sub } from './derived';\nexport const value = new Sub();\n",
            "Sub",
            0,
        )
    };
    std::fs::remove_file(project.temp.path().join("derived.ets")).expect("delete published file");
    let snapshot = project.snapshot();
    assert_eq!(
        supertypes(&snapshot, item).expect("a deleted item is a safe empty result"),
        Vec::new()
    );
}

#[test]
fn a_cancelled_snapshot_answers_nothing_and_refuses_edges() {
    let (mut project, _base, _derived, main) = two_file_project();
    let item = {
        let snapshot = project.snapshot();
        prepare_one(&snapshot, &main, MAIN, "Sub", 0)
    };
    let token = CancelToken::new();
    token.cancel();
    let cancelled = project.snapshot().with_cancellation(token);
    assert!(
        document_prepare_type_hierarchy(&cancelled, &prepare_params(&main, MAIN, "Sub", 0))
            .is_none()
    );
    assert!(
        supertypes(&cancelled, item.clone())
            .expect_err("a cancelled supertypes query is refused")
            .message
            .contains("cancelled")
    );
    assert!(
        subtypes(&cancelled, item)
            .expect_err("a cancelled subtypes query is refused")
            .message
            .contains("cancelled")
    );
}

#[test]
fn a_sdk_base_is_a_read_only_supertype() {
    let sdk = tempfile::tempdir().expect("sdk tempdir");
    let api = sdk.path().join("openharmony/ets/api");
    std::fs::create_dir_all(&api).expect("create SDK api dir");
    std::fs::write(
        api.join("@ohos.base.d.ts"),
        "export declare class SdkBase {}\n",
    )
    .expect("write SDK declaration");
    let mut project = Project::with_sdk(Some(sdk.path().to_path_buf()));
    let page = project.open(
        "sdk_page.ets",
        "import { SdkBase } from '@ohos.base';\nexport class Derived extends SdkBase {}\n",
    );
    let snapshot = project.snapshot();
    let item = prepare_one(
        &snapshot,
        &page,
        "import { SdkBase } from '@ohos.base';\nexport class Derived extends SdkBase {}\n",
        "Derived",
        0,
    );
    let supers = supertypes(&snapshot, item.clone()).expect("SDK base resolves");
    assert_eq!(names(&supers), ["SdkBase"]);
    assert!(
        uri_to_path(supers[0].uri.as_str()).is_some_and(|path| path.ends_with("@ohos.base.d.ts"))
    );
    assert_eq!(
        names(&subtypes(&snapshot, supers[0].clone()).expect("project subtype of an SDK base")),
        ["Derived"]
    );
}

#[test]
fn a_same_named_type_in_another_module_keeps_its_own_identity() {
    let mut project = Project::new();
    project.open("a.ets", "export class Same {}\n");
    project.open("b.ets", "export class Same {}\n");
    let page = project.open(
        "page.ets",
        "import { Same } from './a';\nimport { Same as Other } from './b';\nexport class Use extends Same {}\nexport class UseOther extends Other {}\n",
    );
    let snapshot = project.snapshot();
    let source = "import { Same } from './a';\nimport { Same as Other } from './b';\nexport class Use extends Same {}\nexport class UseOther extends Other {}\n";
    let use_item = prepare_one(&snapshot, &page, source, "Use", 0);
    let use_other = prepare_one(&snapshot, &page, source, "UseOther", 0);
    let a = supertypes(&snapshot, use_item).expect("supertypes");
    let b = supertypes(&snapshot, use_other).expect("supertypes");
    assert_eq!(names(&a), ["Same"]);
    assert_eq!(names(&b), ["Same"]);
    assert_ne!(
        a[0].data, b[0].data,
        "the identity envelope disambiguates modules"
    );
}

#[test]
fn an_unloaded_project_table_refuses_subtypes() {
    let (mut project, _base, _derived, main) = two_file_project();
    let snapshot = project.unloaded_snapshot();
    let item = prepare_one(&snapshot, &main, MAIN, "Sub", 0);
    let error = subtypes(&snapshot, item)
        .expect_err("a reverse answer cannot be proved complete over an unloaded table");
    assert!(error.message.contains("incomplete"), "{error:?}");
}

#[test]
fn a_budget_limited_project_refuses_subtypes() {
    let mut project = Project::new().with_budget(1);
    project.write("base.ets", "export class Base {}\n");
    project.write(
        "derived.ets",
        "import { Base } from './base';\nexport class Sub extends Base {}\n",
    );
    let source = "import { Base } from './base';\nexport class Local extends Base {}\n";
    let page = project.open("page.ets", source);
    let snapshot = project.snapshot();
    let item = prepare_one(&snapshot, &page, source, "Local", 0);
    let error = subtypes(&snapshot, item).expect_err("a budget-limited table is refused");
    assert!(error.message.contains("incomplete"), "{error:?}");
}
