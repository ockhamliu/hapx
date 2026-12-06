//! Call hierarchy: prepare/incoming/outgoing over a hermetic
//! temporary project.
//!
//! The fixture writes a two-file project and drives the same routing entry
//! points the dispatcher serves, so the assertions cover the protocol item, the
//! versioned `data` envelope and the UTF-16 `fromRanges` the editor receives.
//!
//! Coverage per the issue's test requirement:
//! * success — same-file function, cross-file import, member method, static
//!   method, constructor, callable value (arrow), overload group;
//! * boundary — optional call, generic call, `super`, recursion, closed file,
//!   stable ordering, UTF-16;
//! * failure — unknown/dynamic callee, unprovable incoming, stale item,
//!   cancellation;
//! * cleanup — an edited snapshot no longer answers the old call sites.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{InputTransaction, MemLoaderIo};
use arkts_lsp::features::call_hierarchy::CallableUnavailable;
use arkts_lsp::features::routing::{
    document_incoming_calls, document_outgoing_calls, document_prepare_call_hierarchy,
};
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::coords::position_of;
use lsp_types::{
    CallHierarchyIncomingCall, CallHierarchyIncomingCallsParams, CallHierarchyItem,
    CallHierarchyOutgoingCall, CallHierarchyOutgoingCallsParams, CallHierarchyPrepareParams,
    TextDocumentIdentifier, TextDocumentPositionParams,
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
            config_digest: "call-hierarchy".to_string(),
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

    /// A snapshot of the open documents only: the project table was never
    /// preloaded, so it cannot prove its reverse answers complete.
    fn unloaded_snapshot(&mut self) -> AnalysisSnapshot {
        self.host.snapshot()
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
) -> CallHierarchyPrepareParams {
    CallHierarchyPrepareParams {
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
) -> Vec<CallHierarchyItem> {
    document_prepare_call_hierarchy(snapshot, &prepare_params(uri, source, needle, occurrence))
        .expect("the caret names a callable")
}

fn prepare_one(
    snapshot: &AnalysisSnapshot,
    uri: &str,
    source: &str,
    needle: &str,
    occurrence: usize,
) -> CallHierarchyItem {
    let mut items = prepare(snapshot, uri, source, needle, occurrence);
    assert_eq!(
        items.len(),
        1,
        "one callable for `{needle}` occurrence {occurrence} in {uri}"
    );
    items.remove(0)
}

fn incoming(
    snapshot: &AnalysisSnapshot,
    item: CallHierarchyItem,
) -> Result<Vec<CallHierarchyIncomingCall>, CallableUnavailable> {
    document_incoming_calls(
        snapshot,
        &CallHierarchyIncomingCallsParams {
            item,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    )
    .map(Option::unwrap_or_default)
}

fn outgoing(
    snapshot: &AnalysisSnapshot,
    item: CallHierarchyItem,
) -> Result<Vec<CallHierarchyOutgoingCall>, CallableUnavailable> {
    document_outgoing_calls(
        snapshot,
        &CallHierarchyOutgoingCallsParams {
            item,
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        },
    )
    .map(Option::unwrap_or_default)
}

fn incoming_names(calls: &[CallHierarchyIncomingCall]) -> Vec<(String, usize)> {
    calls
        .iter()
        .map(|call| (call.from.name.clone(), call.from_ranges.len()))
        .collect()
}

fn outgoing_names(calls: &[CallHierarchyOutgoingCall]) -> Vec<(String, usize)> {
    calls
        .iter()
        .map(|call| (call.to.name.clone(), call.from_ranges.len()))
        .collect()
}

#[test]
fn a_same_file_function_answers_its_caller_and_callee() {
    let source = "\
function callee(): number {
  return 1;
}

function caller(): number {
  return callee();
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let callee = prepare_one(&snapshot, &uri, source, "callee", 0);
    assert_eq!(callee.name, "callee");
    assert_eq!(callee.kind, lsp_types::SymbolKind::FUNCTION);
    assert!(callee.detail.is_some(), "the declaration headline travels");

    let callers = incoming(&snapshot, callee.clone()).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("caller".to_string(), 1)]);
    let range = callers[0].from_ranges[0];
    assert_eq!(range.start.line, 5, "the call site's UTF-16 line");
    assert_eq!(range.start.character, 9);

    let callees = outgoing(&snapshot, callers[0].from.clone()).expect("outgoing is answerable");
    assert_eq!(outgoing_names(&callees), vec![("callee".to_string(), 1)]);
}

#[test]
fn a_cross_file_import_resolves_both_directions() {
    let lib = "\
export function helper(): void {}

export function nested(): void {
  helper();
}
";
    let main = "\
import { helper } from './lib';

export function caller(): void {
  helper();
}
";
    let mut project = Project::new();
    let lib_uri = project.open("entry/lib.ets", lib);
    let main_uri = project.open("entry/main.ets", main);
    let snapshot = project.snapshot();
    let helper = prepare_one(&snapshot, &lib_uri, lib, "helper", 0);
    // A cross-file **use** site names the same callable as its declaration.
    let helper_use = prepare_one(&snapshot, &main_uri, main, "helper", 1);
    assert_eq!(
        helper_use.data, helper.data,
        "an imported use site prepares the exported callable"
    );
    let callers = incoming(&snapshot, helper.clone()).expect("incoming is complete");
    assert_eq!(
        incoming_names(&callers),
        vec![("nested".to_string(), 1), ("caller".to_string(), 1)],
        "the lib caller sorts before the importer by path, and both answer"
    );
    assert!(
        callers
            .iter()
            .any(|call| call.from.uri.as_str() == main_uri),
        "the imported caller lives in the other file"
    );

    let caller = prepare_one(&snapshot, &main_uri, main, "caller", 0);
    let callees = outgoing(&snapshot, caller).expect("outgoing is answerable");
    assert_eq!(outgoing_names(&callees), vec![("helper".to_string(), 1)]);
    assert_eq!(
        callees[0].to.uri.as_str(),
        lib_uri,
        "the outgoing item is the library's declaration"
    );
}

#[test]
fn member_method_static_method_and_this_calls_resolve() {
    let source = "\
class Counter {
  value: number = 0;

  bump(): void {
    this.value = this.value + 1;
  }

  run(): void {
    this.bump();
  }

  static create(): Counter {
    return new Counter();
  }
}

function drive(): void {
  Counter.create().run();
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let bump = prepare_one(&snapshot, &uri, source, "bump", 0);
    assert_eq!(bump.kind, lsp_types::SymbolKind::METHOD);
    let callers = incoming(&snapshot, bump).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("run".to_string(), 1)]);

    let run = prepare_one(&snapshot, &uri, source, "run", 0);
    let callees = outgoing(&snapshot, run.clone()).expect("outgoing is answerable");
    assert_eq!(outgoing_names(&callees), vec![("bump".to_string(), 1)]);
    let callers = incoming(&snapshot, run).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("drive".to_string(), 1)]);

    let create = prepare_one(&snapshot, &uri, source, "create", 0);
    let callees = outgoing(&snapshot, create.clone()).expect("outgoing is answerable");
    assert_eq!(
        outgoing_names(&callees),
        vec![("Counter".to_string(), 1)],
        "a `new Counter()` is the constructor group"
    );
    let callers = incoming(&snapshot, create).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("drive".to_string(), 1)]);
}

#[test]
fn a_constructor_answers_from_its_new_call_sites_and_body() {
    let source = "\
class Box {
  constructor(readonly value: number) {}

  read(): number {
    return this.value;
  }
}

function make(): Box {
  return new Box(1);
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let constructor = prepare_one(&snapshot, &uri, source, "constructor", 0);
    assert_eq!(constructor.kind, lsp_types::SymbolKind::CONSTRUCTOR);
    let callers = incoming(&snapshot, constructor.clone()).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("make".to_string(), 1)]);

    // Preparing on the class name a `new` spells answers the same constructor.
    let from_new = prepare_one(&snapshot, &uri, source, "Box", 1);
    assert_eq!(from_new.name, "Box");
    assert_eq!(from_new.kind, lsp_types::SymbolKind::CONSTRUCTOR);
    assert_eq!(from_new.data, constructor.data);
}

#[test]
fn a_callable_value_answers_like_a_function() {
    let source = "\
const twice = (value: number): number => value * 2;

function caller(): number {
  return twice(2);
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let twice = prepare_one(&snapshot, &uri, source, "twice", 0);
    assert_eq!(twice.name, "twice");
    let callers = incoming(&snapshot, twice.clone()).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("caller".to_string(), 1)]);
    let callees = outgoing(&snapshot, callers[0].from.clone()).expect("outgoing is answerable");
    assert_eq!(outgoing_names(&callees), vec![("twice".to_string(), 1)]);
}

#[test]
fn an_overload_group_is_one_callable_identity() {
    let source = "\
function pick(value: number): number;
function pick(value: string): string;
function pick(value: number | string): number | string {
  return value;
}

function caller(): void {
  pick(1);
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let first = prepare_one(&snapshot, &uri, source, "pick", 0);
    let second = prepare_one(&snapshot, &uri, source, "pick", 1);
    assert_eq!(first.data, second.data, "both overloads name one group");
    let callers = incoming(&snapshot, first).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("caller".to_string(), 1)]);
}

#[test]
fn optional_and_generic_calls_are_call_edges() {
    let source = "\
class Box {
  read(): number {
    return 1;
  }
}

function identity<T>(value: T): T {
  return value;
}

function caller(box?: Box): void {
  box?.read();
  identity<number>(1);
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let read = prepare_one(&snapshot, &uri, source, "read", 0);
    let callers = incoming(&snapshot, read).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("caller".to_string(), 1)]);

    let identity = prepare_one(&snapshot, &uri, source, "identity", 0);
    let callers = incoming(&snapshot, identity.clone()).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("caller".to_string(), 1)]);
    let callees = outgoing(&snapshot, callers[0].from.clone()).expect("outgoing is answerable");
    assert!(
        outgoing_names(&callees).contains(&("identity".to_string(), 1)),
        "the generic call resolves through its type arguments: {callees:?}"
    );
}

#[test]
fn super_calls_reach_the_direct_base_method() {
    let source = "\
class Base {
  ping(): void {}
}

class Derived extends Base {
  pong(): void {
    super.ping();
  }
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let ping = prepare_one(&snapshot, &uri, source, "ping", 0);
    let callers = incoming(&snapshot, ping).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("pong".to_string(), 1)]);

    let pong = prepare_one(&snapshot, &uri, source, "pong", 0);
    let callees = outgoing(&snapshot, pong).expect("outgoing is answerable");
    assert_eq!(outgoing_names(&callees), vec![("ping".to_string(), 1)]);
}

#[test]
fn recursion_is_a_stable_self_edge() {
    let source = "\
function loop(depth: number): void {
  if (depth > 0) {
    loop(depth - 1);
  }
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let loop_fn = prepare_one(&snapshot, &uri, source, "loop", 0);
    let callers = incoming(&snapshot, loop_fn.clone()).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("loop".to_string(), 1)]);
    let callees = outgoing(&snapshot, loop_fn).expect("outgoing is answerable");
    assert_eq!(outgoing_names(&callees), vec![("loop".to_string(), 1)]);
}

#[test]
fn unknown_and_dynamic_callees_make_no_edge() {
    let source = "\
declare function external(): () => void;

const holder = external();

function caller(): void {
  holder();
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let caller = prepare_one(&snapshot, &uri, source, "caller", 0);
    let callees = outgoing(&snapshot, caller).expect("outgoing is answerable");
    assert!(
        callees.is_empty(),
        "a value reached through an unproved initializer is no call edge: {callees:?}"
    );
}

#[test]
fn a_stale_item_is_refused() {
    let source = "\
function callee(): void {}
function caller(): void {
  callee();
}
";
    let updated = "\
function callee(): void {}
function caller(): void {
  callee();
}
function extra(): void {}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let callee = prepare_one(&snapshot, &uri, source, "callee", 0);
    project.edit("entry/main.ets", updated);
    let snapshot = project.snapshot();
    let error = incoming(&snapshot, callee).expect_err("a stale item is refused");
    assert!(
        error.message.contains("stale"),
        "the refusal names staleness: {error:?}"
    );
}

#[test]
fn a_cancelled_snapshot_answers_nothing_and_refuses_calls() {
    let source = "\
function callee(): void {}
function caller(): void {
  callee();
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let callee = prepare_one(&snapshot, &uri, source, "callee", 0);
    let token = arkts_lsp::cancel::CancelToken::new();
    token.cancel();
    let cancelled = project.snapshot().with_cancellation(token);
    assert!(cancelled.cancelled());
    assert!(
        document_prepare_call_hierarchy(&cancelled, &prepare_params(&uri, source, "callee", 0))
            .is_none(),
        "a cancelled prepare answers nothing"
    );
    let error = incoming(&cancelled, callee).expect_err("a cancelled incoming is refused");
    assert!(error.message.contains("cancelled"), "{error:?}");
}

#[test]
fn a_closed_file_caller_is_found_by_the_occurrence_index() {
    let lib = "export function helper(): void {}\n";
    let main = "import { helper } from './lib';\nexport function caller(): void { helper(); }\n";
    let mut project = Project::new();
    let lib_uri = project.open("entry/lib.ets", lib);
    // `main.ets` is published by the project table but never opened: the
    // incoming answer must still see its call site.
    project.write("entry/main.ets", main);
    let snapshot = project.snapshot();
    let helper = prepare_one(&snapshot, &lib_uri, lib, "helper", 0);
    let callers = incoming(&snapshot, helper).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("caller".to_string(), 1)]);
    assert!(
        callers[0].from.uri.as_str().ends_with("main.ets"),
        "the closed importer is the caller"
    );
}

#[test]
fn several_call_sites_of_one_caller_group_into_one_edge() {
    let source = "\
function target(): void {}

function caller(): void {
  target();
  target();
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let target = prepare_one(&snapshot, &uri, source, "target", 0);
    let callers = incoming(&snapshot, target).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("caller".to_string(), 2)]);
    assert_eq!(
        callers[0].from_ranges,
        vec![
            lsp_types::Range {
                start: lsp_types::Position {
                    line: 3,
                    character: 2
                },
                end: lsp_types::Position {
                    line: 3,
                    character: 8
                },
            },
            lsp_types::Range {
                start: lsp_types::Position {
                    line: 4,
                    character: 2
                },
                end: lsp_types::Position {
                    line: 4,
                    character: 8
                },
            },
        ],
        "both call sites are reported in source order"
    );
}

#[test]
fn same_named_members_keep_separate_identities() {
    let source = "\
class First {
  run(): void {}
}

class Second {
  run(): void {}
}

function caller(first: First): void {
  first.run();
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let first = prepare_one(&snapshot, &uri, source, "run", 0);
    let second = prepare_one(&snapshot, &uri, source, "run", 1);
    assert_ne!(
        first.data, second.data,
        "two declarations are two callables"
    );
    assert_eq!(
        incoming_names(&incoming(&snapshot, first).expect("incoming is complete")),
        vec![("caller".to_string(), 1)],
        "only the receiver's own member is called"
    );
    assert!(
        incoming(&snapshot, second)
            .expect("incoming is complete")
            .is_empty(),
        "the other class's same-named member has no caller"
    );
}

#[test]
fn ranges_are_utf16_at_a_non_ascii_call_site() {
    let source = "\
function callee(): void {}

function caller(): void {
  const marker = \"\u{1F600}\"; callee();
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let callee = prepare_one(&snapshot, &uri, source, "callee", 0);
    let callers = incoming(&snapshot, callee).expect("incoming is complete");
    let range = callers[0].from_ranges[0];
    assert_eq!(range.start.line, 3);
    assert_eq!(
        range.start.character, 23,
        "the emoji before the call counts as two UTF-16 code units"
    );
}

#[test]
fn an_incomplete_project_table_refuses_incoming_calls() {
    let source = "\
function callee(): void {}
function caller(): void {
  callee();
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.unloaded_snapshot();
    let callee = prepare_one(&snapshot, &uri, source, "callee", 0);
    let error = incoming(&snapshot, callee)
        .expect_err("a reverse answer cannot be proved complete over an unloaded table");
    assert!(
        error.message.contains("complete project input table"),
        "{error:?}"
    );
}

#[test]
fn a_non_callable_caret_prepares_nothing() {
    let source = "\
const count = 1;
interface Options {
  flag: boolean;
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    assert!(
        document_prepare_call_hierarchy(&snapshot, &prepare_params(&uri, source, "count", 0))
            .is_none(),
        "a scalar value is no callable"
    );
    assert!(
        document_prepare_call_hierarchy(&snapshot, &prepare_params(&uri, source, "flag", 0))
            .is_none(),
        "an interface property is no callable"
    );
}

#[test]
fn an_edit_removes_old_call_edges() {
    let source = "\
function callee(): void {}
function caller(): void {
  callee();
}
";
    let updated = "\
function callee(): void {}
function caller(): void {
  const kept = 1;
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let callee = prepare_one(&snapshot, &uri, source, "callee", 0);
    project.edit("entry/main.ets", updated);
    let snapshot = project.snapshot();
    let refreshed = prepare_one(&snapshot, &uri, updated, "callee", 0);
    assert!(
        incoming(&snapshot, refreshed)
            .expect("the fresh item is answerable")
            .is_empty(),
        "the removed call site is gone from the new snapshot"
    );
    assert!(
        incoming(&snapshot, callee).is_err(),
        "the pre-edit item is stale"
    );
}

// ------------------------------------------------------------------- SDK ---

const SDK_ROOT: &str = "/callh/sdk";
const SDK_PKG: &str = "/callh/sdk/sdk-pkg.json";
const SDK_DTS: &str = "/callh/sdk/openharmony/ets/component/sdk.d.ts";
const SDK_PAGE: &str = "/callh/project/entry/src/main/ets/Index.ets";

#[test]
fn an_sdk_declaration_is_navigable_and_read_only() {
    let page = "declare function sdkCall(): void;\nsdkCall();\n";
    let page_text = "function pageCaller(): void {\n  sdkCall();\n}\n";
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(SDK_PAGE, page_text)
        .add_file(SDK_DTS, page)
        .add_file(
            SDK_PKG,
            "{\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}\n",
        );
    let root = PathBuf::from("/callh/project");
    let project = Arc::new(ProjectModel {
        effective: Default::default(),
        root: root.clone(),
        workspace_uri: path_to_uri(&root),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: root.join("entry"),
            source_root: root.join("entry/src/main/ets"),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "call-hierarchy-sdk".to_string(),
    });
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    host.preload_project();
    // Publish the ambient declaration as a frozen input, exactly like the
    // project's SDK bootstrap does in production; a `.d.ts` path derives its
    // language without a source root.
    let mut transaction = InputTransaction::new();
    transaction.set_file(SDK_DTS, Arc::from(page), None, None);
    host.apply(transaction);
    let page_uri = path_to_uri(Path::new(SDK_PAGE));
    host.open(Document::from_path(
        page_uri.clone(),
        Path::new(SDK_PAGE),
        1,
        page_text,
    ));
    let snapshot = host.snapshot();

    let item = prepare_one(&snapshot, &page_uri, page_text, "sdkCall", 0);
    assert_eq!(item.name, "sdkCall");
    assert!(
        item.uri.as_str().ends_with("sdk.d.ts"),
        "the item points at the SDK declaration: {}",
        item.uri.as_str()
    );
    // The declaration itself is navigable/answerable without opening the SDK
    // file in the editor: a published input is enough.
    let sdk_uri = path_to_uri(Path::new(SDK_DTS));
    let from_sdk = prepare_one(&snapshot, &sdk_uri, page, "sdkCall", 0);
    assert_eq!(from_sdk.data, item.data, "one declaration, one identity");

    let callers = incoming(&snapshot, item.clone()).expect("incoming is complete");
    assert_eq!(
        incoming_names(&callers),
        vec![("pageCaller".to_string(), 1)]
    );
    assert_eq!(callers[0].from.uri.as_str(), page_uri);

    let callees = outgoing(&snapshot, item).expect("the SDK item is answerable");
    assert!(
        callees.is_empty(),
        "an SDK declaration has no body to call from: {callees:?}"
    );
}

#[test]
fn a_hierarchy_past_the_call_site_budget_fails_closed() {
    let mut source = String::from("function target(): void {}\n\nfunction caller(): void {\n");
    for _ in 0..4_100 {
        source.push_str("  target();\n");
    }
    source.push_str("}\n");
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", &source);
    let snapshot = project.snapshot();
    let target = prepare_one(&snapshot, &uri, &source, "target", 0);
    let error = incoming(&snapshot, target).expect_err("an over-budget answer is refused");
    assert!(
        error.message.contains("budget exhausted"),
        "the refusal names the budget: {error:?}"
    );
}

#[test]
fn getter_and_setter_are_two_callables_with_their_own_bodies() {
    let source = "\
class Box {
  get doubled(): number {
    return this.readValue();
  }

  set doubled(next: number) {
    this.writeValue(next);
  }

  readValue(): number {
    return 1;
  }

  writeValue(next: number): void {}
}

function read(box: Box): number {
  return box.doubled;
}

function write(box: Box): void {
  box.doubled = 2;
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let getter = prepare_one(&snapshot, &uri, source, "doubled", 0);
    let setter = prepare_one(&snapshot, &uri, source, "doubled", 1);
    assert_eq!(getter.name, "doubled");
    assert_eq!(setter.name, "doubled");
    assert_eq!(getter.kind, lsp_types::SymbolKind::PROPERTY);
    assert_eq!(setter.kind, lsp_types::SymbolKind::PROPERTY);
    assert_ne!(getter.data, setter.data, "the pair is two callables");
    assert_ne!(
        getter.selection_range, setter.selection_range,
        "each item selects its own accessor token"
    );

    let getter_out = outgoing(&snapshot, getter.clone()).expect("getter outgoing is answerable");
    assert_eq!(
        outgoing_names(&getter_out),
        vec![("readValue".to_string(), 1)],
        "the getter body owns only its own call"
    );
    let setter_out = outgoing(&snapshot, setter.clone()).expect("setter outgoing is answerable");
    assert_eq!(
        outgoing_names(&setter_out),
        vec![("writeValue".to_string(), 1)],
        "the setter body owns only its own call, never the getter's"
    );

    assert_eq!(
        incoming_names(&incoming(&snapshot, getter).expect("getter incoming is complete")),
        vec![("read".to_string(), 1)],
        "a property read is the getter's call site"
    );
    assert_eq!(
        incoming_names(&incoming(&snapshot, setter).expect("setter incoming is complete")),
        vec![("write".to_string(), 1)],
        "a property write is the setter's call site"
    );
}

#[test]
fn a_constructor_super_call_is_a_constructor_edge() {
    let source = "\
class Base {
  constructor(value: number) {}
}

class Child extends Base {
  constructor() {
    super(1);
  }
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let base = prepare_one(&snapshot, &uri, source, "constructor", 0);
    let callers = incoming(&snapshot, base.clone()).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("Child".to_string(), 1)]);
    assert!(
        callers[0].from.selection_range.start.line == 5,
        "the caller is the child constructor: {:?}",
        callers[0].from.selection_range
    );

    let child = prepare_one(&snapshot, &uri, source, "constructor", 1);
    let callees = outgoing(&snapshot, child).expect("outgoing is answerable");
    assert_eq!(outgoing_names(&callees), vec![("Base".to_string(), 1)]);
}

#[test]
fn super_reaches_the_nearest_ancestor_that_declares_the_member() {
    let source = "\
class A {
  ping(): void {}
}

class B extends A {}

class C extends B {
  pong(): void {
    super.ping();
  }
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let ping = prepare_one(&snapshot, &uri, source, "ping", 0);
    let callers = incoming(&snapshot, ping.clone()).expect("incoming is complete");
    assert_eq!(
        incoming_names(&callers),
        vec![("pong".to_string(), 1)],
        "B inherits ping, so C's super.ping still reaches A"
    );
    let pong = prepare_one(&snapshot, &uri, source, "pong", 0);
    let callees = outgoing(&snapshot, pong).expect("outgoing is answerable");
    assert_eq!(outgoing_names(&callees), vec![("ping".to_string(), 1)]);
}

#[test]
fn an_intermediate_override_shadows_the_grandparent_super_target() {
    let source = "\
class A {
  ping(): void {}
}

class B extends A {
  ping(): void {}
}

class C extends B {
  pong(): void {
    super.ping();
  }
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let a_ping = prepare_one(&snapshot, &uri, source, "ping", 0);
    assert!(
        incoming(&snapshot, a_ping)
            .expect("incoming is complete")
            .is_empty(),
        "C's super.ping reaches B's override, not A"
    );
    let b_ping = prepare_one(&snapshot, &uri, source, "ping", 1);
    assert_eq!(
        incoming_names(&incoming(&snapshot, b_ping).expect("incoming is complete")),
        vec![("pong".to_string(), 1)]
    );
}

#[test]
fn accessor_use_sites_prepare_the_accessed_half() {
    let source = "\
class Box {
  get value(): number {
    return 1;
  }

  set value(next: number) {}

  get onlyGet(): number {
    return 2;
  }

  set onlySet(next: number) {}
}

function read(box: Box): number {
  return box.value;
}

function write(box: Box): void {
  box.value = 1;
}

function readOnly(box: Box): number {
  return box.onlyGet;
}

function writeOnly(box: Box): void {
  box.onlySet = 1;
}

function writeGetterOnly(box: Box): void {
  box.onlyGet = 1;
}

function readSetterOnly(box: Box): number {
  return box.onlySet;
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let getter = prepare_one(&snapshot, &uri, source, "value", 0);
    let setter = prepare_one(&snapshot, &uri, source, "value", 1);

    // `value` is the read use site, the write use site.
    let from_read = prepare_one(&snapshot, &uri, source, "value", 2);
    let from_write = prepare_one(&snapshot, &uri, source, "value", 3);
    assert_eq!(from_read.data, getter.data, "a read use names the getter");
    assert_eq!(from_write.data, setter.data, "a write use names the setter");

    // A getter-only property written through, and a setter-only property read,
    // have no callable of the accessed half; no fallback to the other side.
    assert!(
        document_prepare_call_hierarchy(&snapshot, &prepare_params(&uri, source, "onlyGet", 2))
            .is_none(),
        "a write of a getter-only property prepares nothing"
    );
    assert!(
        document_prepare_call_hierarchy(&snapshot, &prepare_params(&uri, source, "onlySet", 2))
            .is_none(),
        "a read of a setter-only property prepares nothing"
    );
}

#[test]
fn prefix_postfix_and_compound_accessor_writes_reach_the_setter() {
    let source = "\
class Box {
  get value(): number {
    return 1;
  }

  set value(next: number) {}
}

function writes(box: Box): void {
  ++box.value;
  box.value++;
  box.value += 1;
  --box.value;
  ++box['value'];
  box['value']++;
  box['value'] += 1;
  box.value ||= 1;
  box.value &&= 1;
  box.value ??= 1;
  box.value **= 2;
  box['value'] ||= 1;
}

function read(box: Box): number {
  return box.value;
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let getter = prepare_one(&snapshot, &uri, source, "value", 0);
    let setter = prepare_one(&snapshot, &uri, source, "value", 1);
    let setter_incoming = incoming(&snapshot, setter).expect("setter incoming is complete");
    assert_eq!(
        setter_incoming.len(),
        1,
        "one writer caller groups all writes"
    );
    assert_eq!(setter_incoming[0].from.name, "writes");
    assert_eq!(
        setter_incoming[0].from_ranges.len(),
        12,
        "prefix, postfix, compound, logical and element writes all reach the setter"
    );
    let getter_incoming = incoming(&snapshot, getter).expect("getter incoming is complete");
    assert_eq!(
        incoming_names(&getter_incoming),
        vec![("read".to_string(), 1)],
        "the getter receives only the read, not any write spelling"
    );
}

#[test]
fn an_overloaded_constructor_still_contributes_its_super_call() {
    let source = "\
class Base {
  constructor(value: number);
  constructor(value: string);
  constructor(value: number | string) {}
}

class Child extends Base {
  constructor();
  constructor() {
    super(1);
  }
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let base = prepare_one(&snapshot, &uri, source, "constructor", 0);
    let callers = incoming(&snapshot, base).expect("incoming is complete");
    assert_eq!(incoming_names(&callers), vec![("Child".to_string(), 1)]);
    assert_eq!(
        callers[0].from.selection_range.start.line, 8,
        "the caller is the child's implementation constructor"
    );

    let child = prepare_one(&snapshot, &uri, source, "constructor", 3);
    let callees = outgoing(&snapshot, child).expect("outgoing is answerable");
    assert_eq!(outgoing_names(&callees), vec![("Base".to_string(), 1)]);
}

#[test]
fn super_accessor_reads_and_writes_reach_the_right_half() {
    let source = "\
class Base {
  get value(): number {
    return this.compute();
  }

  set value(next: number) {
    this.store(next);
  }

  compute(): number {
    return 1;
  }

  store(next: number): void {}
}

class Derived extends Base {
  read(): number {
    return super.value;
  }

  write(): void {
    super.value = 2;
  }
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let getter = prepare_one(&snapshot, &uri, source, "value", 0);
    let setter = prepare_one(&snapshot, &uri, source, "value", 1);
    assert_eq!(
        incoming_names(&incoming(&snapshot, getter.clone()).expect("getter incoming")),
        vec![("read".to_string(), 1)],
        "a super read invokes the base getter"
    );
    assert_eq!(
        incoming_names(&incoming(&snapshot, setter.clone()).expect("setter incoming")),
        vec![("write".to_string(), 1)],
        "a super write invokes the base setter"
    );

    let read_fn = prepare_one(&snapshot, &uri, source, "read", 0);
    assert_eq!(
        outgoing_names(&outgoing(&snapshot, read_fn).expect("read outgoing")),
        vec![("value".to_string(), 1)]
    );
    let write_fn = prepare_one(&snapshot, &uri, source, "write", 0);
    assert_eq!(
        outgoing_names(&outgoing(&snapshot, write_fn).expect("write outgoing")),
        vec![("value".to_string(), 1)]
    );
}

#[test]
fn a_same_named_field_shadows_the_inherited_super_method() {
    let source = "\
class A {
  ping(): void {}
}

class B extends A {
  ping: () => void = () => {};
}

class C extends B {
  pong(): void {
    super.ping();
  }
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let a_ping = prepare_one(&snapshot, &uri, source, "ping", 0);
    assert!(
        incoming(&snapshot, a_ping)
            .expect("incoming is complete")
            .is_empty(),
        "B's field shadows A's method, so C's super.ping is not an A.ping edge"
    );
    let pong = prepare_one(&snapshot, &uri, source, "pong", 0);
    assert!(
        outgoing(&snapshot, pong)
            .expect("outgoing is answerable")
            .is_empty(),
        "C's super.ping resolves to a field, not to A.ping"
    );
}

#[test]
fn an_old_data_envelope_version_is_refused() {
    let source = "\
function callee(): void {}
function caller(): void {
  callee();
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let mut callee = prepare_one(&snapshot, &uri, source, "callee", 0);
    let data = callee.data.as_mut().expect("data");
    data["v"] = serde_json::json!(1);
    let error = incoming(&snapshot, callee).expect_err("a v1 envelope is refused");
    assert!(
        error.message.contains("unsupported"),
        "the refusal names the version: {error:?}"
    );
}

#[test]
fn a_same_named_accessor_shadows_the_inherited_super_method() {
    let source = "\
class A {
  ping(): void {}
}

class B extends A {
  get ping(): number {
    return 1;
  }
}

class C extends B {
  read(): number {
    return super.ping;
  }
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let a_ping = prepare_one(&snapshot, &uri, source, "ping", 0);
    assert!(
        incoming(&snapshot, a_ping)
            .expect("incoming is complete")
            .is_empty(),
        "B's accessor shadows A's method, so super.ping is not an A.ping edge"
    );
    let read_fn = prepare_one(&snapshot, &uri, source, "read", 0);
    assert_eq!(
        outgoing_names(&outgoing(&snapshot, read_fn).expect("outgoing is answerable")),
        vec![("ping".to_string(), 1)],
        "super.ping reaches B's getter"
    );
}

#[test]
fn an_oversized_data_envelope_is_refused() {
    let source = "\
function callee(): void {}
function caller(): void {
  callee();
}
";
    let mut project = Project::new();
    let uri = project.open("entry/main.ets", source);
    let snapshot = project.snapshot();
    let mut callee = prepare_one(&snapshot, &uri, source, "callee", 0);
    let data = callee.data.as_mut().expect("data");
    data["padding"] = serde_json::json!(vec![0; 512]);
    let error = incoming(&snapshot, callee).expect_err("an oversized envelope is refused");
    assert!(
        error.message.contains("too large"),
        "the refusal names the envelope bound: {error:?}"
    );
}

#[test]
fn a_cross_file_accessor_use_prepares_its_accessed_half() {
    let lib = "\
export class Box {
  get value(): number {
    return 1;
  }

  set value(next: number) {}
}
";
    let main = "\
import { Box } from './lib';

export function read(box: Box): number {
  return box.value;
}

export function write(box: Box): void {
  box.value = 1;
}
";
    let mut project = Project::new();
    project.open("entry/lib.ets", lib);
    let main_uri = project.open("entry/main.ets", main);
    let snapshot = project.snapshot();
    let getter = prepare_one(&snapshot, &main_uri, main, "value", 0);
    let setter = prepare_one(&snapshot, &main_uri, main, "value", 1);
    assert_eq!(getter.name, "value");
    assert_eq!(setter.name, "value");
    assert_ne!(
        getter.data, setter.data,
        "the imported pair stays two callables"
    );
    assert!(
        getter
            .data
            .as_ref()
            .is_some_and(|data| data["accessor"] == "get"),
        "the read use prepares the getter: {getter:?}"
    );
    assert!(
        setter
            .data
            .as_ref()
            .is_some_and(|data| data["accessor"] == "set"),
        "the write use prepares the setter: {setter:?}"
    );
}
