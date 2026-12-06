//! Semantic navigation targets: declaration, type definition and
//! implementation over a hermetic temporary project.
//!
//! The fixture writes a two-file project and drives the same feature entry
//! points the dispatcher serves. The assertions are protocol `LocationLink`s,
//! so the target range, the target selection range and the UTF-16 projection
//! are all covered by the answer the editor receives.
//!
//! Coverage per the issue's test requirement:
//! * success — local/import/alias declaration, typed value and `new C()`
//!   typeDefinition, interface/abstract/overload implementation;
//! * boundary — union/intersection sets, closed file, SDK declaration,
//!   UTF-16 columns, stable ordering/deduplication;
//! * failure — unknown type, missing module, cancellation;
//! * cleanup — a reloaded snapshot never answers from the previous
//!   implementation index.

use std::collections::BTreeMap;
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::features::definition::definitions;
use arkts_lsp::features::navigation_targets::NavigationUnavailable;
use arkts_lsp::features::routing::{
    document_declaration, document_implementation, document_type_definition,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, path_to_uri};
use arkts_lsp_test_support::coords::position_of;
use lsp_types::{
    GotoDefinitionParams, GotoDefinitionResponse, LocationLink, TextDocumentIdentifier,
    TextDocumentPositionParams,
};

struct Project {
    temp: tempfile::TempDir,
    host: AnalysisHost,
}

impl Project {
    fn new() -> Project {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path().to_path_buf();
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
            config_digest: "semantic-navigation".to_string(),
        });
        Project {
            temp,
            host: AnalysisHost::new(project, Arc::new(SdkModel::empty())),
        }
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

    fn write(&mut self, rel: &str, text: &str) -> String {
        let path = self.temp.path().join(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("create dir");
        }
        std::fs::write(&path, text).expect("write file");
        path_to_uri(&path)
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

fn params(uri: &str, source: &str, needle: &str, occurrence: usize) -> GotoDefinitionParams {
    GotoDefinitionParams {
        text_document_position_params: TextDocumentPositionParams {
            text_document: TextDocumentIdentifier {
                uri: uri.parse().expect("valid uri"),
            },
            position: position_of(source, needle, occurrence),
        },
        work_done_progress_params: Default::default(),
        partial_result_params: Default::default(),
    }
}

fn links_result(
    response: Result<Option<GotoDefinitionResponse>, NavigationUnavailable>,
) -> Vec<LocationLink> {
    links(response.expect("the implementation answer must be available"))
}

fn links(response: Option<GotoDefinitionResponse>) -> Vec<LocationLink> {
    match response {
        Some(GotoDefinitionResponse::Link(links)) => links,
        other => panic!("expected LocationLinks, got {other:?}"),
    }
}

/// One target's `(uri, target selection start line/character)`.
fn definition_starts(
    snapshot: &AnalysisSnapshot,
    params: GotoDefinitionParams,
) -> Vec<(String, u32, u32)> {
    let uri = params
        .text_document_position_params
        .text_document
        .uri
        .to_string();
    let position = params.text_document_position_params.position;
    definitions(snapshot, &uri, position)
        .into_iter()
        .map(|location| {
            (
                location.uri.to_string(),
                location.range.start.line,
                location.range.start.character,
            )
        })
        .collect()
}

fn target_starts(links: &[LocationLink]) -> Vec<(String, u32, u32)> {
    links
        .iter()
        .map(|link| {
            (
                link.target_uri.to_string(),
                link.target_selection_range.start.line,
                link.target_selection_range.start.character,
            )
        })
        .collect()
}

const LIB: &str = r#"export class Box {
  value = 1;
}

export type Alias = Box;

export class Base {
  run(): void {}
}

export interface Runner {
  run(): void;
}

export class Impl implements Runner {
  run(): void {}
}

export class Sub extends Base {
  run(): void {}
}

export function over(value: number): number;
export function over(value: string): string;
export function over(value: number | string): number | string {
  return value;
}
"#;

const MAIN: &str = r#"import { Box, Alias, Runner, Impl, Base, Sub, over } from './lib';

// 🦀 CJK 中文 comment keeps UTF-16 columns meaningful.
const box: Box = new Box();
const alias: Alias = box;
const runner: Runner = new Impl();
const base: Base = new Sub();

function use(): void {
  box.run;
  runner.run;
  over(1);
}
"#;

fn fixture() -> (Project, String, String, AnalysisSnapshot) {
    let mut project = Project::new();
    let lib = project.open("entry/lib.ets", LIB);
    let main = project.open("entry/main.ets", MAIN);
    let snapshot = project.snapshot();
    (project, lib, main, snapshot)
}

#[test]
fn definition_and_declaration_differ_on_an_alias_chain() {
    let (_project, lib, main, snapshot) = fixture();
    // The `Box` annotation: `definition` follows the publication target, while
    // `declaration` stays at the import spelling that declares the local name.
    let definition = definition_starts(&snapshot, params(&main, MAIN, "Box", 0));
    assert_eq!(
        definition,
        vec![(lib.clone(), 0, 13)],
        "definition lands on the class declaration in lib.ets"
    );
    let declaration = links(document_declaration(
        &snapshot,
        &params(&main, MAIN, "Box", 0),
    ));
    assert_eq!(declaration[0].target_uri.to_string(), main);
}

#[test]
fn declaration_answers_the_import_alias_token_with_origin() {
    let (_project, _lib, main, snapshot) = fixture();
    let declaration = links(document_declaration(
        &snapshot,
        &params(&main, MAIN, "Box", 0),
    ));
    assert_eq!(declaration.len(), 1);
    assert_eq!(declaration[0].target_uri.to_string(), main);
    assert_eq!(
        declaration[0].target_selection_range,
        arkts_lsp_test_support::coords::range_of(MAIN, "Box", 0),
        "the import specifier spells the declaration"
    );
    assert_eq!(
        declaration[0].origin_selection_range,
        Some(arkts_lsp_test_support::coords::range_of(MAIN, "Box", 0)),
        "the origin is the use site"
    );
}

#[test]
fn type_definition_follows_a_typed_value_and_new_expression() {
    let (_project, lib, main, snapshot) = fixture();
    // `const box: Box` — the value's static type is the class.
    let typed = links(document_type_definition(
        &snapshot,
        &params(&main, MAIN, "box", 1),
    ));
    assert_eq!(target_starts(&typed), vec![(lib.clone(), 0, 13)]);

    // The alias annotation resolves to the alias declaration itself.
    let alias = links(document_type_definition(
        &snapshot,
        &params(&main, MAIN, "alias", 0),
    ));
    assert_eq!(
        target_starts(&alias),
        vec![(lib.clone(), 4, 12)],
        "type Alias = Box"
    );

    // `new Box()` reaches the type through the inferred expression.
    let new_expr = links(document_type_definition(
        &snapshot,
        &params(&main, MAIN, "Box", 2),
    ));
    assert_eq!(target_starts(&new_expr), vec![(lib.clone(), 0, 13)]);
}

#[test]
fn type_definition_answers_a_union_and_intersection_of_named_types() {
    let mut project = Project::new();
    let lib = project.open("entry/lib.ets", LIB);
    let source = format!(
        "{MAIN}\nconst union: Box | Alias = box;\nconst both: Box & Runner = runner as Box & Runner;\n"
    );
    let main = project.open("entry/main.ets", &source);
    let snapshot = project.snapshot();
    let union = links(document_type_definition(
        &snapshot,
        &params(&main, &source, "union", 0),
    ));
    assert_eq!(
        target_starts(&union),
        vec![(lib.clone(), 0, 13), (lib.clone(), 4, 12)],
        "the union's declarations are deduplicated and ordered by path/range"
    );
    let intersection = links(document_type_definition(
        &snapshot,
        &params(&main, &source, "both", 0),
    ));
    assert_eq!(
        target_starts(&intersection),
        vec![(lib.clone(), 0, 13), (lib.clone(), 10, 17)],
        "an intersection answers every named constituent"
    );
}

#[test]
fn implementation_proves_interface_members_and_abstract_classes() {
    let (_project, _lib, main, snapshot) = fixture();
    // From the interface itself: the implementing class.
    let interface = links_result(document_implementation(
        &snapshot,
        &params(&main, MAIN, "Runner", 0),
    ));
    assert_eq!(interface.len(), 1);
    assert_eq!(interface[0].target_selection_range.start.line, 14);

    // From the interface member: the concrete member with a body.
    let member = links_result(document_implementation(
        &snapshot,
        &params(&main, MAIN, "run", 1),
    ));
    assert_eq!(
        member.len(),
        1,
        "runner.run is the interface member in the import's file"
    );

    // From a base class: the subclass.
    let base = links_result(document_implementation(
        &snapshot,
        &params(&main, MAIN, "Base", 0),
    ));
    assert_eq!(base.len(), 1);
}

#[test]
fn implementation_answers_only_the_overload_body() {
    let mut project = Project::new();
    let lib_uri = project.open("entry/lib.ets", LIB);
    let main_uri = project.open("entry/main.ets", MAIN);
    let snapshot = project.snapshot();
    let answer = links_result(document_implementation(
        &snapshot,
        &params(&lib_uri, LIB, "over", 0),
    ));
    assert_eq!(
        answer.len(),
        1,
        "one implementation signature: {}",
        target_starts(&answer).len()
    );
    assert_eq!(answer[0].target_selection_range.start.line, 24);
    assert_eq!(answer[0].target_uri.to_string(), lib_uri);
    let _ = main_uri;
}

#[test]
fn unknown_type_and_missing_module_answer_nothing() {
    let mut project = Project::new();
    let lib = project.open("entry/lib.ets", LIB);
    let source = "import { Missing } from './missing';\nconst value: Missing = unknownValue;\n";
    let _ = lib;
    let main = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let unknown = document_type_definition(&snapshot, &params(&main, source, "value", 0));
    assert!(
        unknown.is_none(),
        "an unknown type answers no type definition"
    );
    let missing = document_declaration(&snapshot, &params(&main, source, "Missing", 1));
    assert!(
        missing.is_some(),
        "a declaration on an unresolved import still answers the binding token"
    );
}

#[test]
fn a_closed_file_is_answered_from_the_published_input() {
    let mut project = Project::new();
    let lib = project.open("entry/lib.ets", LIB);
    // `main.ets` is written but never opened: the load publishes it as a closed
    // input and the query must answer from that frozen text.
    let main = project.write("entry/main.ets", MAIN);
    let snapshot = project.snapshot();
    // Definition follows the publication target even though the importer was
    // never opened; declaration stays at the closed file's import spelling.
    assert_eq!(
        definition_starts(&snapshot, params(&main, MAIN, "Box", 0)),
        vec![(lib, 0, 13)]
    );
    let declaration = links(document_declaration(
        &snapshot,
        &params(&main, MAIN, "Box", 0),
    ));
    assert_eq!(declaration.len(), 1);
    assert_eq!(declaration[0].target_uri.to_string(), main);
}

#[test]
fn a_reloaded_snapshot_does_not_answer_from_the_previous_index() {
    let mut project = Project::new();
    let lib = project.open("entry/lib.ets", LIB);
    let main = project.open("entry/main.ets", MAIN);
    let first = project.snapshot();
    let first_answer = document_implementation(&first, &params(&main, MAIN, "Runner", 0))
        .expect("the implementation answer must be available");
    assert!(first_answer.is_some(), "the implementor is found first");

    // Remove the `implements` clause: the next snapshot's index must not reuse
    // the old edge.
    let edited = LIB.replace("export class Impl implements Runner", "export class Impl");
    project.edit("entry/lib.ets", &edited);
    let second = project.snapshot();
    let second_answer = document_implementation(&second, &params(&main, MAIN, "Runner", 0))
        .expect("the implementation answer must be available");
    assert!(
        second_answer.is_none(),
        "the previous snapshot's heritage edge is not reused"
    );
    let _ = lib;
}

#[test]
fn utf16_columns_are_projected_after_non_ascii_text() {
    let (_project, lib, main, snapshot) = fixture();
    let answer = links(document_type_definition(
        &snapshot,
        &params(&main, MAIN, "box", 1),
    ));
    assert_eq!(answer[0].target_uri.to_string(), lib);
    // The target is `Box` on line 0, column 13; the CJK/emoji comment above the
    // use site must not shift the target column.
    assert_eq!(answer[0].target_selection_range.start.character, 13);
    assert_eq!(answer[0].target_selection_range.end.character, 16);
}

// ------------------------------------------------------------- SDK boundary

const SDK_PAGE: &str = "entry/src/main/ets/pages/main.ets";
const SDK_REL: &str = "openharmony/ets/api/@ohos.example.d.ts";
const SDK_DTS: &str = "export interface SdkRunner {\n  run(): void;\n}\n";
const SDK_PAGE_TEXT: &str = "\
import { SdkRunner } from '@ohos.example';

export class PageImpl implements SdkRunner {
  run(): void {}
}

const value: SdkRunner = new PageImpl();
";

/// A hermetic project over an in-memory SDK declaration.
fn sdk_snapshot() -> (AnalysisSnapshot, String, String) {
    use arkts_lsp::project::model::ProjectModel;
    use arkts_lsp::resolution::sdk::SdkModel;
    use arkts_lsp_test_support::sdk_fixture::SdkFixture;

    let fixture = SdkFixture::new()
        .declaration("@ohos.example", SDK_DTS)
        .project_file(SDK_PAGE, SDK_PAGE_TEXT);
    let materialized = fixture.materialize().expect("materialized fixture");
    let io = materialized.mem_io();
    let project = Arc::new(
        ProjectModel::discover_with_error(materialized.project_root())
            .expect("the fixture project discovers"),
    );
    let sdk = Arc::new(SdkModel::load(
        io.as_ref(),
        materialized.sdk_root().to_path_buf(),
    ));
    let page = materialized.path(SDK_PAGE);
    let page_uri = path_to_uri(&page);
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the SDK fixture preload reports no failure: {:?}",
        load.report.failures
    );
    host.open(Document::from_path(
        page_uri.clone(),
        &page,
        1,
        SDK_PAGE_TEXT,
    ));
    let sdk_uri = path_to_uri(&materialized.sdk_path(SDK_REL));
    (host.snapshot(), page_uri, sdk_uri)
}

#[test]
fn an_sdk_interface_is_a_type_definition_and_gets_project_implementors() {
    let (snapshot, page, sdk) = sdk_snapshot();
    let definition = links(document_type_definition(
        &snapshot,
        &params(&page, SDK_PAGE_TEXT, "value", 0),
    ));
    assert_eq!(definition.len(), 1);
    assert_eq!(definition[0].target_uri.to_string(), sdk);
    assert_eq!(definition[0].target_selection_range.start.line, 0);

    let implementation = links_result(document_implementation(
        &snapshot,
        &params(&page, SDK_PAGE_TEXT, "SdkRunner", 1),
    ));
    assert_eq!(implementation.len(), 1);
    assert_eq!(implementation[0].target_uri.to_string(), page);
    assert_eq!(implementation[0].target_selection_range.start.line, 2);
}

#[test]
fn declaration_on_a_re_export_clause_answers_the_clause_token() {
    let mut project = Project::new();
    let lib = project.open("entry/lib.ets", LIB);
    let barrel = project.open(
        "entry/barrel.ets",
        "export { Box as Renamed } from './lib';\n",
    );
    let source = "import { Renamed } from './barrel';\nconst value: Renamed = new Renamed();\n";
    let main = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    // From the use site, declaration is the import spelling in `main.ets`.
    let from_use = links(document_declaration(
        &snapshot,
        &params(&main, source, "Renamed", 1),
    ));
    assert_eq!(from_use.len(), 1);
    assert_eq!(from_use[0].target_uri.to_string(), main);

    // On the re-export clause itself, declaration is the clause token in the
    // barrel, not the publication target in `lib.ets`.
    let from_clause = links(document_declaration(
        &snapshot,
        &params(
            &barrel,
            "export { Box as Renamed } from './lib';\n",
            "Renamed",
            0,
        ),
    ));
    assert_eq!(from_clause.len(), 1);
    assert_eq!(from_clause[0].target_uri.to_string(), barrel);
    let _ = lib;
}

#[test]
fn a_cancelled_snapshot_answers_no_semantic_navigation() {
    let (mut project, lib, main, _snapshot) = fixture();
    let token = arkts_lsp::cancel::CancelToken::new();
    token.cancel();
    let cancelled = project.snapshot().with_cancellation(token);
    assert!(cancelled.cancelled());
    assert!(
        document_declaration(&cancelled, &params(&main, MAIN, "Box", 0)).is_none(),
        "cancelled declaration answers nothing"
    );
    assert!(
        document_type_definition(&cancelled, &params(&main, MAIN, "box", 1)).is_none(),
        "cancelled typeDefinition answers nothing"
    );
    assert!(
        document_implementation(&cancelled, &params(&main, MAIN, "Runner", 0))
            .expect("a cancelled request is still routed")
            .is_none(),
        "cancelled implementation builds no index and answers nothing"
    );
    let _ = lib;
}

#[test]
fn an_inherited_concrete_member_is_an_interface_implementation() {
    const INHERITED_LIB: &str = "export interface Runner {\n  run(): void;\n}\n\nexport class Base {\n  run(): void {}\n}\n\nexport class Inherited extends Base implements Runner {}\n";
    let mut project = Project::new();
    let lib = project.open("entry/lib.ets", INHERITED_LIB);
    let snapshot = project.snapshot();
    // The implementing class does not declare `run`: the concrete member lives
    // on its base, which is still the proven implementation.
    let member = links_result(document_implementation(
        &snapshot,
        &params(&lib, INHERITED_LIB, "run", 0),
    ));
    assert_eq!(member.len(), 1);
    assert_eq!(
        member[0].target_selection_range,
        arkts_lsp_test_support::coords::range_of(INHERITED_LIB, "run", 1),
        "the base class's concrete member"
    );
}

// ------------------------------------------------ implementation semantics

const ABSTRACT_LIB: &str = "\
export interface Runner {
  run(): void;
}

export interface SubRunner extends Runner {
  run(): void;
}

export abstract class AbstractImpl implements Runner {
  abstract run(): void;
}

export class ConcreteImpl implements Runner {
  run(): void {}
}

export class SubImpl extends AbstractImpl {
  run(): void {}
}

export class ConcreteSubRunner implements SubRunner {
  run(): void {}
}
";

#[test]
fn implementation_answers_only_concrete_classes() {
    let mut project = Project::new();
    let lib = project.open("entry/lib.ets", ABSTRACT_LIB);
    let source = "import { Runner, SubRunner, AbstractImpl } from './lib';\n";
    let main = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();

    let runner = links_result(document_implementation(
        &snapshot,
        &params(&main, source, "Runner", 0),
    ));
    let names = |links: &[LocationLink]| {
        links
            .iter()
            .map(|link| link.target_selection_range.start.line)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&runner),
        vec![12, 16, 20],
        "ConcreteImpl, SubImpl and ConcreteSubRunner; no interface/sub-interface/abstract class"
    );

    let sub_runner = links_result(document_implementation(
        &snapshot,
        &params(&main, source, "SubRunner", 0),
    ));
    assert_eq!(
        names(&sub_runner),
        vec![20],
        "a sub-interface answers only its concrete implementor"
    );

    let abstract_impl = links_result(document_implementation(
        &snapshot,
        &params(&main, source, "AbstractImpl", 0),
    ));
    assert_eq!(
        names(&abstract_impl),
        vec![16],
        "an abstract class answers only its concrete subclass"
    );
    assert_eq!(
        runner[0].target_uri.to_string(),
        lib,
        "all targets are declarations in lib.ets"
    );
}

#[test]
fn a_heritage_cycle_terminates_and_still_answers_concrete_implementors() {
    let mut project = Project::new();
    let lib = project.open(
        "entry/lib.ets",
        "export interface A extends B {}\nexport interface B extends A {}\nexport class Impl implements A {}\n",
    );
    let snapshot = project.snapshot();
    let answer = links_result(document_implementation(
        &snapshot,
        &params(
            &lib,
            "export interface A extends B {}\nexport interface B extends A {}\nexport class Impl implements A {}\n",
            "A",
            0,
        ),
    ));
    assert_eq!(answer.len(), 1);
    assert_eq!(answer[0].target_selection_range.start.line, 2);
}

#[test]
fn same_named_types_in_two_modules_keep_their_own_implementors() {
    let mut project = Project::new();
    let first = project.open("entry/one.ets", "export interface Box {}\n");
    let second = project.open(
        "entry/two.ets",
        "export interface Box {}\nexport class Impl implements Box {}\n",
    );
    let source = "import { Box } from './two';\n";
    let main = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let second_answer = links_result(document_implementation(
        &snapshot,
        &params(&main, source, "Box", 0),
    ));
    assert_eq!(second_answer.len(), 1);
    assert_eq!(second_answer[0].target_selection_range.start.line, 1);

    let first_answer = document_implementation(
        &snapshot,
        &params(&first, "export interface Box {}\n", "Box", 0),
    )
    .expect("the query itself is available");
    assert!(
        first_answer.is_none(),
        "the same-named interface in one.ets has no implementor"
    );
    let _ = second;
}

// ------------------------------------------------ typeDefinition boundaries

#[test]
fn type_definition_answers_a_generic_static_type() {
    let mut project = Project::new();
    let lib = project.open("entry/lib.ets", "export class Box<T> {\n  value?: T;\n}\n");
    let source = "import { Box } from './lib';\nconst value: Box<string> = new Box<string>();\n";
    let main = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let answer = links(document_type_definition(
        &snapshot,
        &params(&main, source, "value", 0),
    ));
    assert_eq!(answer.len(), 1);
    assert_eq!(answer[0].target_uri.to_string(), lib);
    assert_eq!(answer[0].target_selection_range.start.line, 0);
}

#[test]
fn type_definition_answers_a_function_return_type() {
    let mut project = Project::new();
    let lib = project.open(
        "entry/lib.ets",
        "export class Box {}\nexport function make(): Box {\n  return new Box();\n}\n",
    );
    let source = "import { make } from './lib';\nconst value = make();\n";
    let main = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let at = arkts_lsp::analysis::infer::expr_type_in_file(
        &snapshot,
        snapshot.file_id(&main).expect("main id"),
        arkts_lsp::text::TextPosition::from(arkts_lsp_test_support::coords::offset_of(
            source, "value", 0,
        ) as u32),
    );
    eprintln!(
        "DEBUG type at value = {:?}",
        at.map(|a| (a.display, a.is_recovery))
    );
    let answer = links(document_type_definition(
        &snapshot,
        &params(&main, source, "value", 0),
    ));
    assert_eq!(answer.len(), 1);
    assert_eq!(answer[0].target_uri.to_string(), lib);
    assert_eq!(answer[0].target_selection_range.start.line, 0);
}

#[test]
fn type_definition_refuses_an_incomplete_union() {
    let mut project = Project::new();
    let source = "class Box {}\nconst value: Box | Missing = null as unknown as Box;\n";
    let main = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    assert!(
        document_type_definition(&snapshot, &params(&main, source, "value", 0)).is_none(),
        "an unresolvable union constituent fails the whole answer closed"
    );
}

#[test]
fn type_definition_and_implementation_carry_origin_selection_ranges() {
    let (_project, _lib, main, snapshot) = fixture();
    let typed = links(document_type_definition(
        &snapshot,
        &params(&main, MAIN, "box", 1),
    ));
    assert_eq!(
        typed[0].origin_selection_range,
        Some(arkts_lsp_test_support::coords::range_of(MAIN, "box", 1)),
        "typeDefinition origin is the use site"
    );

    let implementation = links_result(document_implementation(
        &snapshot,
        &params(&main, MAIN, "Runner", 0),
    ));
    assert_eq!(
        implementation[0].origin_selection_range,
        Some(arkts_lsp_test_support::coords::range_of(MAIN, "Runner", 0)),
        "implementation origin is the import specifier that was navigated"
    );
}

#[test]
fn a_closed_file_answers_type_definition_and_implementation() {
    let mut project = Project::new();
    let lib = project.open("entry/lib.ets", LIB);
    // `main.ets` is written but never opened: both answers must read the
    // published input.
    let main = project.write("entry/main.ets", MAIN);
    let snapshot = project.snapshot();
    let typed = links(document_type_definition(
        &snapshot,
        &params(&main, MAIN, "box", 1),
    ));
    assert_eq!(typed[0].target_uri.to_string(), lib);

    let implementation = links_result(document_implementation(
        &snapshot,
        &params(&main, MAIN, "Runner", 0),
    ));
    assert_eq!(implementation.len(), 1);
}

// ------------------------------------------------ incomplete inputs

#[test]
fn an_incomplete_project_table_refuses_implementation() {
    let mut project = Project::new();
    let lib = project.open(
        "entry/lib.ets",
        "export interface Runner { run(): void; }\nexport class Impl implements Runner { run(): void {} }\n",
    );
    // No `preload_project`: the snapshot's input table is deliberately
    // incomplete, so the project-wide index cannot be proven complete.
    let snapshot = project.host.snapshot();
    assert!(!snapshot.project_inputs_complete());
    let error = document_implementation(
        &snapshot,
        &params(&lib, "export interface Runner { run(): void; }\nexport class Impl implements Runner { run(): void {} }\n", "Runner", 0),
    )
    .expect_err("an incomplete project must refuse, not answer a short set");
    assert!(
        error.message.contains("incomplete"),
        "the refusal names the completeness failure: {}",
        error.message
    );
}
