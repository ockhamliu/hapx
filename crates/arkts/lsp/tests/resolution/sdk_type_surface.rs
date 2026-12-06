//! The SDK's public declaration **surface**, end to end (plan item §10.5-5,
//! "完整 SDK 公共类型面").
//!
//! This file pins the one declaration-driven resolver
//! (`arkts_lsp::analysis::sdk_surface`) and the three features it backs —
//! `textDocument/completion`, `textDocument/signatureHelp`,
//! `textDocument/hover` — over a **hermetic** in-memory SDK tree and project.
//! The declarations are ordinary `.d.ts` text; nothing here hard-codes a
//! component, attribute, kit or member list, so every answer below is read
//! back from a declaration:
//!
//! * **ambient name completion** — the page's typed prefix offers the published
//!   ambient names that match it, once each, carrying the declaration's kind
//!   and rendered headline (`Hil` offers `namespace Hilog`, not `Gauge`);
//! * **member completion through resolved types** — a namespace's children
//!   (same-named overloads merged into one member), an interface's fields, and
//!   a class' members reached through **two** `extends` edges;
//! * **call-result chaining** — `Text('x').` resolves the `TextInterface`
//!   call signature's return type to `TextAttribute` and offers *its* members,
//!   so the attribute set comes from the declaration, never a list;
//! * **signature help** — every overload, the declared optional/rest/default
//!   markers, `activeSignature` picked by the arguments typed so far, and
//!   `activeParameter` clamped to the chosen signature; constructors come from
//!   the class' declared `constructor`;
//! * **hover** — an ambient name, a namespace member and a property each render
//!   the declaring file's own headline and file name;
//! * **explicit degradation** — a bare type parameter displays `unknown`, an
//!   unresolved `extends` base and a missing member type are reported as
//!   [`Degradation`] values with `complete == false`, and the heritage bound
//!   cuts the traversal at the named constant instead of inventing a member.
//!
//! The last section proves the features and the resolver **agree**: the
//! completion labels at `Hilog.` are exactly the resolver's member names, and
//! the signature-help labels start from the resolver's own signature labels.
//! That is the "one shared resolver" contract of the plan item, not a
//! coincidence measured once.
//!
//! The fixture is small and fully readable, so the *complete* case is the
//! pinned one and only the deliberately broken declarations report a
//! degradation. Every query runs over frozen inputs: the SDK model and the
//! project preload read through one in-memory provider, and the assertions
//! read the snapshot the preload built.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::ModuleGraph;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::loader::LoadBudget;
use arkts_lsp::analysis::module_graph::LoadedModule;
use arkts_lsp::analysis::sdk_surface::{
    Degradation, MAX_AMBIENT_COMPLETIONS, MAX_HERITAGE_DEPTH, MAX_SURFACE_MEMBERS, MemberSurface,
    SdkSurface,
};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::features::completion::{
    MAX_AUTO_IMPORT_COMPLETIONS, completion, completion_outcome,
};
use arkts_lsp::features::definition::definition;
use arkts_lsp::features::hover::hover;
use arkts_lsp::features::references::references;
use arkts_lsp::features::signature_help::signature_help;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::syntax::ast::ItemKind;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use arkts_lsp_test_support::answers::parameter_labels;
use arkts_lsp_test_support::coords::{
    position_after, position_at, position_at_end, position_of, range_of,
};

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/surface/project";
const ETS: &str = "/surface/project/entry/src/main/ets";
const OH_MODULES: &str = "/surface/project/oh_modules";
const PAGE: &str = "/surface/project/entry/src/main/ets/Index.ets";

const SDK_ROOT: &str = "/surface/sdk";
const SDK_PKG: &str = "/surface/sdk/sdk-pkg.json";
const TEXT_DTS: &str = "/surface/sdk/openharmony/ets/component/text.d.ts";
const COLUMN_DTS: &str = "/surface/sdk/openharmony/ets/component/column.d.ts";
const HILOG_DTS: &str = "/surface/sdk/openharmony/ets/component/hilog.d.ts";
const GAUGE_DTS: &str = "/surface/sdk/openharmony/ets/component/gauge.d.ts";
const WRAPPER_DTS: &str = "/surface/sdk/openharmony/ets/component/wrapper.d.ts";
const RESOURCE_DTS: &str = "/surface/sdk/openharmony/ets/api/global/resource.d.ts";
const COMPONENT_DTS: &str = "/surface/sdk/openharmony/ets/component/custom_component.d.ts";

/// A component value whose declared type is an interface with **two** call
/// signatures and a class whose attribute type inherits from a generic base.
/// The call-result chain reads all of this from the declarations.
const TEXT_DTS_TEXT: &str = "\
export interface TextInterface {
  (content?: string): TextAttribute;
  (content: Resource): TextAttribute;
}
declare const Text: TextInterface;
declare class CommonMethod<T> {
  width(value: Length): T;
}
declare class TextAttribute extends CommonMethod<TextAttribute> {
  fontSize(value: number | string): TextAttribute;
  fontColor(value: ResourceColor): TextAttribute;
}
";

/// A second component with no heritage: its attribute type resolves completely,
/// which is the positive control against the generic base above.
const COLUMN_DTS_TEXT: &str = "\
declare const Column: ColumnInterface;
declare interface ColumnInterface {
  (): ColumnAttribute;
}
declare class ColumnAttribute {
  height(value: Length): ColumnAttribute;
}
";

/// An ambient namespace: a merged overload group, a function with a default and
/// a rest parameter, another function, and a property.
const HILOG_DTS_TEXT: &str = "\
declare namespace Hilog {
  function info(domain: number, tag: string, format: string, ...args: any[]): void;
  function info(domain: number, tag: string): void;
  function debug(domain: number, tag: string, format: string, ...args: any[]): void;
  function configure(a: number = 1, ...flags: string[]): void;
  const level: number;
}
";

/// A class with a declared constructor (one optional parameter) and a method
/// taking a function-typed parameter.
const GAUGE_DTS_TEXT: &str = "\
declare class Gauge {
  constructor(value: number, options?: GaugeOptions);
  value: number;
  onChange(callback: (value: number) => void): Gauge;
}
declare interface GaugeOptions {
  min: number;
  max: number;
}
";

/// ArkUI's source `struct` receives this SDK-published component base from its
/// decorator even though the source declaration has no `extends` clause.
const COMPONENT_DTS_TEXT: &str = "\
declare const Component: ClassDecorator;
declare const ComponentV2: ClassDecorator;
declare const Entry: ClassDecorator;
declare class CustomCommonMethod<T> {
  width(value: number): T;
}
declare class CustomCommonAttribute extends CustomCommonMethod<CustomCommonAttribute> {}
declare class BaseCustomComponent extends CustomCommonAttribute {
  aboutToAppear?(): void;
}
declare class CustomComponent extends BaseCustomComponent {}
declare class CustomComponentV2 extends BaseCustomComponent {
  aboutToReuse?(): void;
}
";

/// The degradation and boundary fixture: two `extends` edges resolved
/// completely (`Leaf`), a generic class whose member type is an unbound type
/// parameter, an unresolved `extends` base, a missing member type, and a
/// nine-deep heritage chain that crosses [`MAX_HERITAGE_DEPTH`].
const WRAPPER_DTS_TEXT: &str = "\
declare class Base {
  base(value: number): void;
}
declare class Mid extends Base {
  mid(): void;
}
declare class Leaf extends Mid {
  leaf(): void;
}
declare class Wrapper<T> {
  value: T;
  unwrap(): T;
}
declare class Broken extends NoSuchBase {
  own: number;
}
declare class Odd {
  thing: SomeMissingType;
}
declare class C0 { p0(): void; }
declare class C1 extends C0 { p1(): void; }
declare class C2 extends C1 { p2(): void; }
declare class C3 extends C2 { p3(): void; }
declare class C4 extends C3 { p4(): void; }
declare class C5 extends C4 { p5(): void; }
declare class C6 extends C5 { p6(): void; }
declare class C7 extends C6 { p7(): void; }
declare class C8 extends C7 { p8(): void; }
declare class C9 extends C8 { p9(): void; }
";

const RESOURCE_DTS_TEXT: &str = "export interface Resource {\n  id: number;\n}\n";
const SDK_PKG_TEXT: &str = "{\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}\n";

/// The page names every ambient declaration the tests ask about, so the
/// bounded preload publishes exactly those files. The trailing `Hil` is the
/// typed prefix the ambient-completion test completes, and the member chains
/// (`Hilog.`, `Leaf.`, `Wrapper.`, `Text('x').`) are the caret positions.
const PAGE_TEXT: &str = "\
@Component
struct Page {
  build() {
    Column() {
      Text('x').fontSize(12)
      Text('x').fontColor(1)
    }
  }
}
Hilog.info(0, 'tag', 'format');
Hilog.info(0, 'tag');
Hilog.configure(1);
const lvl = Hilog.level;
const g = new Gauge(1);
const h = new Gauge(1, options);
let w: Wrapper<number> = source;
let b: Broken = source;
let o: Odd = source;
let l: Leaf = source;
let n: C9 = source;
let r: Resource = source;
let c: Column = source;
Leaf.leaf();
Wrapper.unwrap();
Hil
";

fn project() -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(ROOT),
        workspace_uri: path_to_uri(Path::new(ROOT)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: vec![PathBuf::from(OH_MODULES)],
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "sdk-type-surface".to_string(),
    })
}

fn fixture_io(page: &str) -> Arc<MemLoaderIo> {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(PAGE, page)
        .add_file(TEXT_DTS, TEXT_DTS_TEXT)
        .add_file(COLUMN_DTS, COLUMN_DTS_TEXT)
        .add_file(HILOG_DTS, HILOG_DTS_TEXT)
        .add_file(GAUGE_DTS, GAUGE_DTS_TEXT)
        .add_file(WRAPPER_DTS, WRAPPER_DTS_TEXT)
        .add_file(RESOURCE_DTS, RESOURCE_DTS_TEXT)
        .add_file(SDK_PKG, SDK_PKG_TEXT);
    io
}

/// The preloaded host with the page open: the model build, the project preload
/// and the page's document all read through the same in-memory provider.
struct Fixture {
    host: AnalysisHost,
    page: String,
    /// The exact page text the fixture opened, after any fixture-specific
    /// prologue.
    text: String,
}

/// The fixture with the rich [`PAGE_TEXT`] page.
fn fixture() -> Fixture {
    fixture_with(PAGE_TEXT)
}

/// The fixture over a caller-supplied page. The member-completion tests need a
/// page whose **last** token is the `.` under test, because the caret question
/// reads the token it lands in: a later identifier would become the prefix.
fn fixture_with(text: &str) -> Fixture {
    fixture_with_io(fixture_io(text), text)
}

fn component_fixture(text: &str) -> Fixture {
    let io = fixture_io(text);
    io.add_file(COMPONENT_DTS, COMPONENT_DTS_TEXT);
    fixture_with_io(io, text)
}

/// The fixture over a caller-supplied provider and page: the model build, the
/// project preload and the page's document all read through `io`. Tests that
/// need a declaration file the base fixture does not add build the provider
/// themselves and hand it here.
fn fixture_with_io(io: Arc<MemLoaderIo>, text: &str) -> Fixture {
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    assert!(
        sdk.declaration_subroot().is_some(),
        "the fixture SDK exposes its declaration subroot"
    );
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the fixture preload reports no failure: {:?}",
        load.report.failures
    );
    let page = path_to_uri(Path::new(PAGE));
    host.open(Document::from_path(page.clone(), Path::new(PAGE), 1, text));
    Fixture {
        host,
        page,
        text: text.to_string(),
    }
}

// ------------------------------------------ completeness fixtures

/// A declaration file with an in-file `Publisher` marker declaration plus
/// `declarations` `Bulk<i>` constants. The marker is what the page names, so a
/// page that spells only `Publisher` publishes this whole file and exposes all
/// of the `Bulk` names at once — the shape an ambient-completion cap needs.
const BULK_DTS: &str = "/surface/sdk/openharmony/ets/component/bulk.d.ts";

/// The page of the ambient-cap fixtures: it names `Publisher` (which publishes
/// [`BULK_DTS`]) and leaves `Bulk` as the caret's prefix. `Bulk` cannot be a
/// substring of `Publisher`, so `position_of(page, "Bulk", 0)` finds the caret.
fn bulk_page() -> String {
    "const published = Publisher;\nconst probe = Bulk".to_string()
}

/// The text of [`BULK_DTS`]: the marker plus `declarations` prefixed names.
fn bulk_sdk_text(declarations: usize) -> String {
    let mut text = String::from("declare const Publisher: number;\n");
    for index in 0..declarations {
        text.push_str(&format!("declare const Bulk{index}: number;\n"));
    }
    text
}

/// The fixture whose SDK declares exactly `declarations` `Bulk` names, all
/// matching the caret's prefix.
fn bulk_fixture(declarations: usize) -> Fixture {
    let page = bulk_page();
    let io = fixture_io(&page);
    io.add_file(BULK_DTS, bulk_sdk_text(declarations));
    fixture_with_io(io, &page)
}

/// The page of the cross-file cap fixtures: a typed prefix no scope symbol,
/// ambient name or keyword matches, so the only contributor is the bounded
/// candidate walk.
const CROSS_FILE_PAGE: &str = "const probe = cross";

/// The fixture whose host has `documents` extra open documents, each exporting
/// one `cross<i>` name. Open documents are candidate files whether or not they
/// exist on disk, so this drives the walk without touching the filesystem.
fn cross_file_fixture(documents: usize) -> Fixture {
    let io = fixture_io(CROSS_FILE_PAGE);
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the fixture preload reports no failure: {:?}",
        load.report.failures
    );
    let page = path_to_uri(Path::new(PAGE));
    host.open(Document::from_path(
        page.clone(),
        Path::new(PAGE),
        1,
        CROSS_FILE_PAGE,
    ));
    for index in 0..documents {
        let path = PathBuf::from(ETS).join(format!("extra{index}.ets"));
        let uri = path_to_uri(&path);
        let text = format!("export const cross{index} = {index};\n");
        host.open(Document::from_path(uri, &path, 1, &text));
    }
    Fixture {
        host,
        page,
        text: CROSS_FILE_PAGE.to_string(),
    }
}

// ----------------------------------------------------------------- helpers

/// The loaded main module the surface resolves names in.
fn main_module<'a>(snapshot: &'a AnalysisSnapshot) -> (ModuleGraph<'a>, Arc<LoadedModule>) {
    let graph = ModuleGraph::new(snapshot);
    let main = graph.load(Path::new(PAGE)).expect("the page loads");
    (graph, main)
}

fn labels(items: &[lsp_types::CompletionItem]) -> Vec<String> {
    items.iter().map(|item| item.label.clone()).collect()
}

fn detail(items: &[lsp_types::CompletionItem], label: &str) -> String {
    items
        .iter()
        .find(|item| {
            item.label == label
                || item
                    .label
                    .strip_prefix(label)
                    .is_some_and(|rest| rest.starts_with('(') || rest.starts_with(':'))
        })
        .and_then(|item| item.detail.clone())
        .unwrap_or_else(|| panic!("no completion item labelled {label}: {items:?}"))
}

fn markdown(value: &lsp_types::Hover) -> String {
    match &value.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value.clone(),
        other => panic!("hover uses markdown contents, got {other:?}"),
    }
}

fn member_names(surface: &MemberSurface) -> Vec<String> {
    surface
        .members
        .iter()
        .map(|member| member.name.clone())
        .collect()
}

// ------------------------------------------------- 1. ambient name completion

/// A typed prefix offers the published ambient names that match it — once
/// each, with the declaration's kind and headline — and nothing else. The page
/// spells `Hilog` three times, so a non-deduplicated implementation would
/// offer it three times.
#[test]
fn ambient_name_completion_is_declaration_driven_prefixed_and_deduplicated() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    let at = position_after(PAGE_TEXT, "Hil", 0);
    let items = completion(&snapshot, &fixture.page, at);
    let offered = labels(&items);
    assert_eq!(
        offered.iter().filter(|label| *label == "Hilog").count(),
        1,
        "the page spells `Hilog` three times; the item is offered once: {offered:?}"
    );
    assert_eq!(
        detail(&items, "Hilog"),
        "namespace Hilog",
        "the item carries the ambient declaration's own kind and name"
    );
    assert!(
        !offered
            .iter()
            .any(|label| label == "Gauge" || label == "Broken"),
        "only ambient names matching the prefix are offered: {offered:?}"
    );

    // The surface's own ambient set is sorted and names `Hilog` once, so the
    // completion dedup is a property of the resolver, not of this page.
    let (graph, _) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let names = surface.ambient_names();
    for name in &names {
        let full = surface
            .declaration_of(&graph.resolve_ambient(name).expect("published name"))
            .expect("published declaration");
        assert_eq!(
            surface.ambient_completion(name),
            Some((full.kind, full.headline)),
            "the header-only projection preserves {name}"
        );
    }
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "ambient names are sorted");
    assert_eq!(
        names.iter().filter(|name| name.as_str() == "Hilog").count(),
        1,
        "ambient names are deduplicated: {names:?}"
    );
    assert!(
        names.iter().any(|name| name == "Text"),
        "the published surface declares `Text`: {names:?}"
    );
    assert!(
        MAX_AMBIENT_COMPLETIONS >= names.len(),
        "the fixture's ambient surface is inside the named cap"
    );
}

// ------------------------------------------- 2. member completion + extends

/// A namespace's children complete through the resolved declaration, with
/// same-named overloads merged into one member, and the feature answers
/// exactly the resolver's member list.
#[test]
fn namespace_member_completion_merges_overloads_and_shares_the_resolver() {
    let fixture = fixture_with("Hilog.\n");
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let namespace = surface
        .resolve_name_in(&main, "Hilog")
        .expect("the ambient namespace resolves");
    let resolved = surface.members_of(&namespace);
    assert!(resolved.complete, "the namespace surface is complete");
    assert_eq!(
        member_names(&resolved),
        vec!["info", "debug", "configure", "level"],
        "the two `info` overloads merge into one member"
    );
    let info = resolved.member("info").expect("the merged member");
    assert_eq!(
        info.signatures
            .iter()
            .map(|signature| signature.label.clone())
            .collect::<Vec<_>>(),
        vec![
            "info(domain: number, tag: string, format: string, ...args: any[]): void".to_string(),
            "info(domain: number, tag: string): void".to_string(),
        ],
        "both declared overloads are kept, in source order"
    );

    let at = position_after("Hilog.\n", "Hilog.", 0);
    let items = completion(&snapshot, &fixture.page, at);
    assert_eq!(
        labels(&items),
        // Member labels spell one additional overload in the singular and
        // normalize a default parameter to `?`, the reference editor's
        // presentation (`completion_label`/`normalize_default_parameters` in
        // `analysis/semantics/members.rs`; `fix(lsp): align member completion
        // signatures and insertion`).
        vec![
            "info(domain: number, tag: string, format: string, ...args: any[]): void (+1 overload)",
            "debug(domain: number, tag: string, format: string, ...args: any[]): void",
            "configure(a?: number, ...flags: string[]): void",
            "level: number",
        ],
        "completion at `Hilog.` is the resolver's member list, in the same order"
    );
    assert_eq!(
        detail(&items, "info"),
        info.detail,
        "the item's detail is the resolver member's rendered signature"
    );
    assert_eq!(
        detail(&items, "level"),
        "level: number",
        "a namespace property renders its declared type"
    );
}

/// A class' members complete through two `extends` edges, and the inherited
/// members are marked as such while the surface stays complete.
#[test]
fn class_members_resolve_through_two_extends_edges() {
    let fixture = fixture_with("Leaf.\n");
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let leaf = surface
        .resolve_name_in(&main, "Leaf")
        .expect("the ambient class resolves");
    let resolved = surface.members_of(&leaf);
    assert!(
        resolved.complete,
        "two resolved heritage edges leave the surface complete: {:?}",
        resolved.degraded
    );
    assert_eq!(
        member_names(&resolved),
        vec!["leaf", "mid", "base"],
        "own member first, then the two inherited edges breadth-first"
    );
    assert!(
        resolved
            .members
            .iter()
            .find(|member| member.name == "leaf")
            .is_some_and(|member| !member.inherited),
        "`leaf` is declared on the type itself"
    );
    assert!(
        resolved
            .members
            .iter()
            .filter(|member| member.name != "leaf")
            .all(|member| member.inherited),
        "`mid` and `base` are marked inherited"
    );

    let at = position_after("Leaf.\n", "Leaf.", 0);
    let items = completion(&snapshot, &fixture.page, at);
    assert_eq!(
        labels(&items),
        vec!["leaf(): void", "mid(): void", "base(value: number): void"],
        "the feature offers the inherited members too"
    );
}

#[test]
fn a_boundary_caret_before_an_existing_member_offers_the_whole_surface() {
    let page = "Leaf.foo\n";
    let fixture = fixture_with(page);
    let snapshot = fixture.host.snapshot();
    let at = position_after(page, "Leaf.", 0);
    let labels = labels(&completion(&snapshot, &fixture.page, at));

    assert_eq!(
        labels,
        vec!["leaf(): void", "mid(): void", "base(value: number): void"],
        "the token after the caret is existing text, not a typed completion prefix"
    );
}

#[test]
fn an_arkui_component_receives_its_sdk_base_members() {
    let page = "\
@Component
struct Sample {
  own: number = 1;
  build() {
    this.
  }
}
";
    let fixture = component_fixture(page);
    let snapshot = fixture.host.snapshot();
    let at = position_after(page, "this.", 0);
    let labels = labels(&completion(&snapshot, &fixture.page, at));

    assert!(labels.contains(&"own: number".to_string()), "{labels:#?}");
    // A scope label is the declaration head, return type included
    // (`fix(lsp): render completion declaration labels`, `scope_label`).
    assert!(labels.contains(&"build(): void".to_string()), "{labels:#?}");
    assert!(
        labels.contains(&"aboutToAppear?(): void".to_string()),
        "{labels:#?}"
    );
    assert!(
        labels.contains(&"width(value: number): CustomCommonAttribute".to_string()),
        "{labels:#?}"
    );
}

#[test]
fn an_empty_scope_inside_a_component_offers_its_member_surface_before_keywords() {
    let page = "\
@Component
struct Sample {
  own: number = 1;
  build() {
  }
}
";
    let fixture = component_fixture(page);
    let snapshot = fixture.host.snapshot();
    let at = position_after(page, "build() {", 0);
    let labels = labels(&completion_outcome(&snapshot, &fixture.page, at).items);

    assert!(labels.contains(&"own: number".to_string()), "{labels:#?}");
    assert!(
        labels.contains(&"aboutToAppear?(): void".to_string()),
        "{labels:#?}"
    );
    assert!(
        labels
            .iter()
            .position(|label| label == "own: number")
            .zip(labels.iter().position(|label| label == "const"))
            .is_some_and(|(member, keyword)| member < keyword),
        "contextual members precede the keyword tail"
    );
}

// ------------------------------------------------ 3. call-result chaining

/// `Text('x').` chains through the declarations: `Text` → its annotated
/// `TextInterface` → that interface's call signature's return type
/// `TextAttribute` → its members. The members include the one inherited from
/// the generic base, and the generic instantiation is reported honestly.
#[test]
fn call_result_chaining_resolves_the_declared_return_type() {
    let fixture = fixture_with("Text('x').\n");
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let chained = surface
        .call_result_members(&main, "Text")
        .expect("the call result's type resolves");
    assert_eq!(
        member_names(&chained),
        vec!["fontSize", "fontColor", "width"],
        "own members first, then the base's"
    );
    assert!(
        chained.complete && chained.degraded.is_empty(),
        "`extends CommonMethod<TextAttribute>` substitutes the base's parameter: {:?}",
        chained.degraded
    );
    assert_eq!(
        chained.member("width").map(|member| member.detail.clone()),
        Some("width(value: Length): TextAttribute".to_string()),
        "the inherited member renders its substituted return type"
    );

    let at = position_after("Text('x').\n", "Text('x').", 0);
    let items = completion(&snapshot, &fixture.page, at);
    assert_eq!(
        labels(&items),
        vec![
            "fontSize(value: number | string): TextAttribute",
            "fontColor(value: ResourceColor): TextAttribute",
            "width(value: Length): TextAttribute",
        ],
        "completion after the call chain offers exactly those members"
    );
}

// ---------------------------------------------------- 4. signature help

/// Every overload is presented, and the arguments typed so far pick the active
/// signature and the active parameter.
#[test]
fn signature_help_presents_every_overload_and_picks_the_active_one() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();

    let three = position_after(PAGE_TEXT, "'format'", 0);
    let help = signature_help(&snapshot, &fixture.page, three).expect("three-argument overload");
    assert_eq!(help.signatures.len(), 2, "both overloads are presented");
    assert_eq!(help.active_signature, Some(0));
    assert_eq!(help.active_parameter, Some(2));
    assert!(
        help.signatures[0]
            .label
            .contains("info(domain: number, tag: string, format: string, ...args: any[]): void"),
        "the first label is the declared one: {:?}",
        help.signatures[0].label
    );

    let two = position_after(PAGE_TEXT, "'tag'", 0);
    let help = signature_help(&snapshot, &fixture.page, two).expect("two-argument overload");
    assert_eq!(help.signatures.len(), 2);
    assert_eq!(
        help.active_signature,
        Some(1),
        "three parameters cannot accept two arguments, so the two-parameter overload wins"
    );
    assert_eq!(help.active_parameter, Some(1));
}

/// The declaration's optional, rest and default markers survive into the
/// presented parameter labels.
#[test]
fn signature_help_reads_optional_rest_and_default_markers() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let configure = surface
        .member_call_signatures(&main, "Hilog", "configure")
        .expect("the declared method resolves");
    assert_eq!(configure.signatures.len(), 1);
    let parameters = &configure.signatures[0].parameters;
    assert_eq!(parameters[0].label, "a: number = 1");
    assert!(
        parameters[0].optional && parameters[0].default.as_deref() == Some("1"),
        "a defaulted parameter is optional and keeps its initializer: {parameters:?}"
    );
    assert_eq!(parameters[1].label, "...flags: string[]");
    assert!(parameters[1].rest, "the rest marker survives");

    let at = position_after(PAGE_TEXT, "Hilog.configure(", 0);
    let help = signature_help(&snapshot, &fixture.page, at).expect("the declared method's help");
    assert_eq!(
        parameter_labels(&help.signatures[0]),
        vec![
            "a: number = 1".to_string(),
            "...flags: string[]".to_string()
        ],
        "the feature presents the declaration's own parameter labels"
    );
    assert_eq!(
        help.active_signature,
        Some(0),
        "a defaulted first parameter accepts zero required arguments"
    );
    assert_eq!(help.active_parameter, Some(0));
}

/// The `render_callable` construction point's own contract, asserted directly:
/// a rendered declaration's [`SurfaceSignature::label`] is exactly its
/// [`SurfaceSignature::declaration_label`] followed by the declared return type,
/// because one rendering of the declaration produces both. review
/// found that `declaration_label` had no direct assertion; the nominal path
/// exercised it only transitively.
///
/// Only this construction point is asserted. A function-typed member's
/// **synthesized** signature (the expression-projection half) deliberately
/// violates the relation — `label` is the whole declared function type while
/// `declaration_label` is the closest honest header — and that exception is
/// documented on the field; asserting it here would pin the exception as if it
/// were the contract.
#[test]
fn a_rendered_declaration_label_is_its_header_plus_the_declared_return_type() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    // One signature of each rendered shape: a defaulted/rest method, an
    // overload group, a declared constructor (no return type), and the nameless
    // call signatures of an interface a value is annotated with.
    let mut signatures = Vec::new();
    for (receiver, member) in [("Hilog", "configure"), ("Hilog", "info")] {
        signatures.extend(
            surface
                .member_call_signatures(&main, receiver, member)
                .unwrap_or_else(|| panic!("{receiver}.{member} is declared"))
                .signatures,
        );
    }
    signatures.extend(
        surface
            .constructor_signatures(&main, "Gauge")
            .expect("Gauge declares a constructor")
            .signatures,
    );
    signatures.extend(
        surface
            .call_signatures(&main, "Text")
            .expect("Text's interface declares call signatures")
            .signatures,
    );

    assert!(
        signatures.len() >= 4,
        "every rendered shape is covered: {signatures:?}"
    );
    for signature in &signatures {
        let returns = signature
            .label
            .strip_prefix(&signature.declaration_label)
            .unwrap_or_else(|| {
                panic!(
                    "{:?} opens with its declaration label {:?}",
                    signature.label, signature.declaration_label
                )
            });
        let expected = signature
            .return_type
            .as_ref()
            .map_or_else(String::new, |returns| format!(": {returns}"));
        assert_eq!(
            returns, expected,
            "{}: the label is the declaration's header plus its declared return type",
            signature.label
        );
        assert!(
            !signature.declaration_label.is_empty(),
            "{}: the header is present",
            signature.label
        );
    }
}

/// A constructor call presents the class' **declared** constructor — including
/// its optional parameter — and no constructor is invented for a class that
/// declares none.
#[test]
fn constructor_signature_help_uses_the_declared_constructor() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let declared = surface
        .constructor_signatures(&main, "Gauge")
        .expect("Gauge declares a constructor");
    assert_eq!(
        declared.signatures[0].label,
        "constructor(value: number, options?: GaugeOptions)"
    );
    assert!(declared.signatures[0].parameters[1].optional);

    assert!(
        surface.constructor_signatures(&main, "Leaf").is_none(),
        "a class with no declared constructor has no invented one"
    );

    let at = position_after(PAGE_TEXT, "new Gauge(", 0);
    let help = signature_help(&snapshot, &fixture.page, at).expect("the constructor's help");
    assert_eq!(help.signatures.len(), 1);
    assert_eq!(
        help.signatures[0].label,
        "constructor(value: number, options?: GaugeOptions)"
    );
    assert_eq!(help.active_signature, Some(0));
}

// ------------------------------------------------------------- 5. hover

/// Hover renders the resolved declaration: an ambient name, a namespace member
/// and a namespace property, each with the SDK file that declares it.
#[test]
fn hover_reports_the_sdk_name_member_and_namespace_child() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();

    let value = markdown(
        &hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "Hilog", 0))
            .expect("hover on the ambient namespace"),
    );
    assert!(
        value.contains("namespace Hilog") && value.contains("hilog.d.ts"),
        "the ambient name hover names the declaration and its file: {value:?}"
    );

    let value = markdown(
        &hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "info", 0))
            .expect("hover on the namespace member"),
    );
    assert_eq!(
        value,
        "```ets\n(method) Hilog.info(domain: number, tag: string, format: string, ...args: \
         any[]): void (+1 overload)\n```\n\ndeclared at line 1, character 11 in hilog.d.ts",
        "the member hover renders the owner-qualified first overload and overload count"
    );

    let value = markdown(
        &hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "level", 0))
            .expect("hover on the namespace property"),
    );
    assert!(
        value.contains("level: number") && value.contains("hilog.d.ts"),
        "the property hover renders the declared type and file: {value:?}"
    );

    let value = markdown(
        &hover(&snapshot, &fixture.page, position_of(PAGE_TEXT, "Gauge", 0))
            .expect("hover on the ambient class"),
    );
    assert!(
        value.contains("class Gauge") && value.contains("gauge.d.ts"),
        "the class hover renders the declaration headline from its file: {value:?}"
    );
}

// --------------------------------------------------------- 6. degradation

/// A bare type parameter displays `unknown` and is reported; the surface never
/// guesses a substituted type.
#[test]
fn a_bare_type_parameter_degrades_to_unknown() {
    let fixture = fixture_with("Wrapper.\n");
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let wrapper = surface
        .resolve_name_in(&main, "Wrapper")
        .expect("the generic class resolves");
    let resolved = surface.members_of(&wrapper);
    assert!(!resolved.complete);
    assert_eq!(resolved.degraded, vec![Degradation::TypeParameter]);
    assert_eq!(
        resolved.member("value").map(|member| member.detail.clone()),
        Some("value: unknown".to_string()),
        "the unbound type parameter is displayed as unknown, never substituted"
    );
    assert_eq!(
        resolved
            .member("unwrap")
            .map(|member| member.detail.clone()),
        Some("unwrap(): T".to_string()),
        "the declared return type is still reported verbatim"
    );
    assert_eq!(
        member_names(&resolved),
        vec!["value", "unwrap"],
        "nothing is invented for the unbound parameter"
    );

    let at = position_after("Wrapper.\n", "Wrapper.", 0);
    let items = completion(&snapshot, &fixture.page, at);
    assert_eq!(
        detail(&items, "value"),
        "value: unknown",
        "the feature surfaces the same honest display"
    );
}

/// An unresolved `extends` base and a missing member type each degrade with the
/// matching [`Degradation`] and `complete == false`, and add no member.
#[test]
fn unresolved_bases_and_missing_types_degrade_explicitly() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let broken = surface
        .resolve_name_in(&main, "Broken")
        .expect("the class resolves; its base does not");
    let resolved = surface.members_of(&broken);
    assert_eq!(resolved.degraded, vec![Degradation::UnresolvedBase]);
    assert!(!resolved.complete, "a degraded surface is never complete");
    assert_eq!(
        member_names(&resolved),
        vec!["own"],
        "only the declared member is reported"
    );

    let odd = surface
        .resolve_name_in(&main, "Odd")
        .expect("the class resolves; its member type does not");
    let resolved = surface.members_of(&odd);
    assert_eq!(resolved.degraded, vec![Degradation::UnresolvedType]);
    assert_eq!(
        resolved.member("thing").map(|member| member.detail.clone()),
        Some("thing: unknown".to_string()),
        "the missing type is displayed as unknown"
    );

    let positive = surface
        .resolve_name_in(&main, "Column")
        .expect("the degradation-free component resolves");
    let resolved = surface.members_of(&positive);
    assert!(
        resolved.complete && resolved.degraded.is_empty(),
        "a fully resolved declaration reports no degradation: {:?}",
        resolved.degraded
    );

    assert!(
        surface
            .resolve_name_in(&main, "NoSuchAmbientName")
            .is_none(),
        "a name no declaration answers stays absent, never fabricated"
    );
    assert!(
        surface.member_of(&broken, "NoSuchMember").is_none(),
        "a member no declaration answers stays absent"
    );
}

/// The heritage traversal is bounded by the named constant: the chain stops at
/// [`MAX_HERITAGE_DEPTH`] edges and says so, instead of silently shortening or
/// inventing the cut member.
#[test]
fn the_heritage_bound_is_named_and_reported() {
    assert_eq!(MAX_HERITAGE_DEPTH, 8, "the bound is a named constant");
    assert_eq!(
        MAX_SURFACE_MEMBERS, 512,
        "the member bound is a named constant"
    );

    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let deep = surface
        .resolve_name_in(&main, "C9")
        .expect("the deep chain's head resolves");
    let resolved = surface.members_of(&deep);
    assert!(
        !resolved.complete && resolved.degraded.contains(&Degradation::TraversalBound),
        "crossing the bound is reported: {:?}",
        resolved.degraded
    );
    assert_eq!(
        resolved.members.len(),
        MAX_HERITAGE_DEPTH + 1,
        "the head plus one member per traversed edge, and no more"
    );
    assert!(
        resolved.member("p1").is_some(),
        "the last traversed edge's member is kept"
    );
    assert!(
        resolved.member("p0").is_none(),
        "the member beyond the bound is never fabricated"
    );
}

// ------------------------------------------------ 5. completion completeness

/// An untruncated answer reports `complete`, is deterministic across calls,
/// and the item-only wrapper agrees with it item for item. The ambition here
/// is the *positive* control: a completeness flag that is always `false` would
/// satisfy every degradation test below without carrying information.
#[test]
fn scope_completion_is_complete_ordered_and_deterministic_when_nothing_truncates() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    assert!(
        snapshot.sdk.ambient_index().is_complete(),
        "the fixture's ambient surface is fully observed, so `complete` is not vacuous"
    );
    let at = position_after(PAGE_TEXT, "Hil", 0);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert!(
        outcome.complete,
        "no surface contributing to `Hil` is truncated"
    );
    assert!(!outcome.items.is_empty(), "the prefix matches `Hilog`");
    assert_eq!(
        labels(&outcome.items),
        labels(&completion(&snapshot, &fixture.page, at)),
        "the item-only wrapper and the outcome never disagree"
    );
    assert_eq!(
        labels(&outcome.items),
        labels(&completion_outcome(&snapshot, &fixture.page, at).items),
        "the answer is deterministic"
    );

    // A member completion that resolves every heritage edge is complete too,
    // so the flag is not reserved for scope answers.
    let member_page = "Leaf.\n";
    let fixture = fixture_with(member_page);
    let snapshot = fixture.host.snapshot();
    let at = position_after(member_page, "Leaf.", 0);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert!(
        outcome.complete,
        "two resolved `extends` edges leave the member surface complete"
    );
    assert_eq!(
        labels(&outcome.items),
        vec!["leaf(): void", "mid(): void", "base(value: number): void"]
    );
}

/// The ambient completion cap is exact at the bound: `MAX_AMBIENT_COMPLETIONS`
/// matching, offerable names are the **whole** list (`complete == true`), and
/// the very next matching name makes the answer `complete == false`. The cap
/// drops matches, not candidates that were never offerable — a name without a
/// declaration would make the answer incomplete without consuming a slot.
#[test]
fn the_ambient_completion_cap_is_exact_at_the_bound_and_incomplete_past_it() {
    let page = bulk_page();
    let at = position_after(&page, "Bulk", 0);

    let at_cap = bulk_fixture(MAX_AMBIENT_COMPLETIONS);
    let snapshot = at_cap.host.snapshot();
    let outcome = completion_outcome(&snapshot, &at_cap.page, at);
    assert_eq!(
        outcome.items.len(),
        MAX_AMBIENT_COMPLETIONS,
        "the bound offers every matching name it holds"
    );
    assert!(
        outcome.complete,
        "exactly `MAX_AMBIENT_COMPLETIONS` matching names is still the whole list"
    );

    let past_cap = bulk_fixture(MAX_AMBIENT_COMPLETIONS + 1);
    let snapshot = past_cap.host.snapshot();
    let outcome = completion_outcome(&snapshot, &past_cap.page, at);
    assert_eq!(
        outcome.items.len(),
        MAX_AMBIENT_COMPLETIONS,
        "the cap is the bound, not a bound minus one"
    );
    assert!(
        !outcome.complete,
        "one match past the cap is a dropped name, so the answer is incomplete"
    );
}

/// A member surface that hit a traversal bound or degraded on a generic
/// instantiation reports `complete == false`; a member surface that resolved
/// every edge reports `complete == true`. Both carry the same item shape, so
/// the flag is the only signal the difference.
#[test]
fn a_bounded_member_surface_makes_completion_incomplete() {
    // The nine-deep heritage chain crosses `MAX_HERITAGE_DEPTH`.
    let deep_page = "C9.\n";
    let fixture = fixture_with(deep_page);
    let snapshot = fixture.host.snapshot();
    let at = position_after(deep_page, "C9.", 0);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert!(
        !outcome.complete,
        "the heritage traversal bound degraded the surface"
    );
    assert_eq!(
        outcome.items.len(),
        MAX_HERITAGE_DEPTH + 1,
        "the items are still every member the bounded walk resolved"
    );

    // A generic declaration reached without a generic reference keeps its
    // parameter unbound: its member display degrades rather than being guessed.
    let generic_page = "Wrapper.\n";
    let fixture = fixture_with(generic_page);
    let snapshot = fixture.host.snapshot();
    let at = position_after(generic_page, "Wrapper.", 0);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert!(
        !outcome.complete,
        "an unbound type parameter is not the whole answer"
    );
    assert!(
        !outcome.items.is_empty(),
        "the degraded surface still offers the members it did resolve"
    );

    // The same generic shape with its argument **written** is substituted, so
    // the answer is complete and the inherited return type says the argument.
    let substituted_page = "Text('x').\n";
    let fixture = fixture_with(substituted_page);
    let snapshot = fixture.host.snapshot();
    let at = position_after(substituted_page, "Text('x').", 0);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert!(
        outcome.complete,
        "`CommonMethod<TextAttribute>` is fully substituted, so nothing is missing"
    );

    // The positive control: the same shape, with every edge resolved.
    let complete_page = "Leaf.\n";
    let fixture = fixture_with(complete_page);
    let snapshot = fixture.host.snapshot();
    let at = position_after(complete_page, "Leaf.", 0);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert!(
        outcome.complete,
        "the same member request over a fully resolved chain is complete"
    );
}

/// The auto-import candidate list is bounded by
/// [`MAX_AUTO_IMPORT_COMPLETIONS`]: exactly the bound of candidates is complete,
/// and one more makes the answer incomplete because a candidate was dropped.
/// The fixture contributes one export per open document, so the typed prefix
/// matches exactly the documents it opens.
#[test]
fn the_auto_import_candidate_list_is_bounded_and_exact_at_the_cap() {
    assert_eq!(
        MAX_AUTO_IMPORT_COMPLETIONS, 128,
        "the auto-import bound is a named constant"
    );

    let at_cap = cross_file_fixture(MAX_AUTO_IMPORT_COMPLETIONS);
    let snapshot = at_cap.host.snapshot();
    let at = position_after(CROSS_FILE_PAGE, "cross", 0);
    let outcome = completion_outcome(&snapshot, &at_cap.page, at);
    assert_eq!(
        outcome.items.len(),
        MAX_AUTO_IMPORT_COMPLETIONS,
        "every candidate the bound admits contributes its one export"
    );
    assert!(
        outcome.complete,
        "exactly `MAX_AUTO_IMPORT_COMPLETIONS` candidates is the whole answer"
    );

    let past_cap = cross_file_fixture(MAX_AUTO_IMPORT_COMPLETIONS + 1);
    let snapshot = past_cap.host.snapshot();
    let at = position_after(CROSS_FILE_PAGE, "cross", 0);
    let outcome = completion_outcome(&snapshot, &past_cap.page, at);
    assert_eq!(
        outcome.items.len(),
        MAX_AUTO_IMPORT_COMPLETIONS,
        "the dropped candidate contributes nothing"
    );
    assert!(
        !outcome.complete,
        "a candidate dropped by the cap makes the answer incomplete"
    );
}

// ------------------------------------- 6. published-table completeness

/// The huge ambient declaration the member-bound fixture uses: one class with
/// one member past [`MAX_SURFACE_MEMBERS`].
const HUGE_DTS: &str = "/surface/sdk/openharmony/ets/component/huge.d.ts";

fn huge_sdk_text() -> String {
    let mut text = String::from("declare class Huge {\n");
    for index in 0..=MAX_SURFACE_MEMBERS {
        text.push_str(&format!("  f{index}: number;\n"));
    }
    text.push_str("}\n");
    text
}

/// The fixture of the truncated-project tests: the same in-memory SDK and page,
/// but a load budget that publishes only the page, so
/// `project_inputs_complete()` is `false` while the open document still
/// answers. The page names one ambient declaration (`Text`), so the ambient
/// bootstrap is the step the budget cuts.
fn truncated_project_fixture(text: &str) -> Fixture {
    let text = format!("const published = Text;\n{text}");
    let io = fixture_io(&text);
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io).with_load_budget(LoadBudget {
        max_files: 1,
        max_dirs: 1024,
        max_rounds: 8,
        ..LoadBudget::default()
    });
    let load = host.preload_project();
    assert!(load.report.truncated, "the budget cut the publication");
    assert!(
        !host.project_inputs_complete(),
        "the truncated table is not complete"
    );
    let page = path_to_uri(Path::new(PAGE));
    host.open(Document::from_path(page.clone(), Path::new(PAGE), 1, &text));
    Fixture { host, page, text }
}

/// The fixture of the incomplete-ambient tests: an ambient declaration file
/// the view cannot read makes the SDK's ambient surface explicitly incomplete
/// while the project closure stays whole.
fn incomplete_ambient_fixture(text: &str) -> Fixture {
    let io = fixture_io(text);
    io.fail(HILOG_DTS, "unreadable");
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    assert!(
        !sdk.ambient_index().is_complete(),
        "the unreadable candidate is recorded"
    );
    let mut host = AnalysisHost::with_loader_io(project(), sdk, io);
    let load = host.preload_project();
    assert!(
        load.report.ambient_incomplete,
        "the load observes the incomplete ambient surface"
    );
    assert!(host.project_inputs_complete(), "the project table is whole");
    assert!(!host.sdk_ambient_complete());
    let page = path_to_uri(Path::new(PAGE));
    host.open(Document::from_path(page.clone(), Path::new(PAGE), 1, text));
    Fixture {
        host,
        page,
        text: text.to_string(),
    }
}

/// A typed prefix enumerates the project's published input table and the SDK
/// ambient surface. When the load budget truncated the table — even though the
/// caret's own document is published and the loaded candidate count is far
/// below the cross-file cap — a matching candidate may exist that this answer
/// does not carry, so the outcome is not complete and the server's
/// `isIncomplete` follows.
#[test]
fn a_truncated_project_table_makes_a_typed_prefix_incomplete() {
    let fixture = truncated_project_fixture("const probe = Hil");
    let snapshot = fixture.host.snapshot();
    assert!(
        !snapshot.project_inputs_complete(),
        "the table is truncated"
    );
    let at = position_after(&fixture.text, "Hil", 0);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert!(
        !outcome.complete,
        "a truncated table may hide a candidate the prefix would match"
    );

    // An **empty** prefix also includes the published project and SDK tables,
    // so a truncated table keeps the local binder answer but cannot claim the
    // list is complete.
    let fixture = truncated_project_fixture("const probe = 1;\n");
    let snapshot = fixture.host.snapshot();
    assert!(!snapshot.project_inputs_complete());
    let at = position_of(&fixture.text, "1;", 0);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert!(
        !outcome.complete,
        "the empty-prefix answer still depends on the truncated project table"
    );
    assert!(
        labels(&outcome.items)
            .iter()
            .any(|label| label == "probe: 1"),
        "the local binder still answers: {:?}",
        labels(&outcome.items)
    );
}

/// An SDK ambient surface that was not fully observed makes a typed prefix
/// incomplete while the project table stays whole: the two completeness axes
/// are independent, and the ambient one reaches `completion`.
#[test]
fn an_incomplete_ambient_surface_makes_a_typed_prefix_incomplete() {
    let page = "const probe = Hil";
    let fixture = incomplete_ambient_fixture(page);
    let snapshot = fixture.host.snapshot();
    assert!(
        snapshot.project_inputs_complete(),
        "the project table is whole"
    );
    assert!(
        !snapshot.sdk_ambient_complete(),
        "the ambient surface is not"
    );
    let at = position_after(&fixture.text, "Hil", 0);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert!(
        !outcome.complete,
        "an incompletely observed ambient surface may hide a matching name"
    );
}

/// A receiver that resolves to no declaration fails closed. Its **empty** member
/// answer is complete only when both published tables were fully observed: with
/// either truncated, a declaration the request never saw could still declare
/// the member.
#[test]
fn an_unresolved_receiver_is_complete_only_with_both_published_tables() {
    let whole = fixture_with("const probe = Mystery.");
    let snapshot = whole.host.snapshot();
    let at = position_after(&whole.text, "Mystery.", 0);
    let outcome = completion_outcome(&snapshot, &whole.page, at);
    assert!(outcome.items.is_empty(), "`Mystery` declares nothing");
    assert!(
        outcome.complete,
        "with both tables whole the fail-closed empty answer is complete"
    );

    let truncated = truncated_project_fixture("const probe = Mystery.");
    let snapshot = truncated.host.snapshot();
    let at = position_after(&truncated.text, "Mystery.", 0);
    let outcome = completion_outcome(&snapshot, &truncated.page, at);
    assert!(outcome.items.is_empty());
    assert!(
        !outcome.complete,
        "an unpublished declaration may still declare the member"
    );
}

/// A local type's direct members are a local structural proof: they stay
/// complete even when the project table was truncated, because nothing the
/// table holds could have contributed to them. A local type whose member
/// surface the shared resolver cannot traverse completely is not complete.
#[test]
fn a_local_type_member_list_needs_no_published_table() {
    let fixture =
        truncated_project_fixture("class Local { a: number; m(): void {} }\nconst use = Local.");
    let snapshot = fixture.host.snapshot();
    assert!(!snapshot.project_inputs_complete());
    let at = position_after(&fixture.text, "Local.", 0);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert_eq!(
        labels(&outcome.items),
        vec!["a: number", "m(): void"],
        "the local class' direct members are offered"
    );
    assert!(
        outcome.complete,
        "a local declaration with no heritage is proved complete locally"
    );

    // The same shape with an unresolved `extends` base: the member list may be
    // missing inherited members, so it is not the whole one.
    let fixture = truncated_project_fixture(
        "class Local extends NoSuchBase { a: number; }\nconst use = Local.",
    );
    let snapshot = fixture.host.snapshot();
    let at = position_after(&fixture.text, "Local.", 0);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert_eq!(labels(&outcome.items), vec!["a: number"]);
    assert!(
        !outcome.complete,
        "an unresolved base may hide inherited members"
    );
}

/// [`MAX_SURFACE_MEMBERS`] cuts a member list: the answer carries exactly the
/// bound and reports itself incomplete instead of presenting the short list as
/// the whole one.
#[test]
fn a_member_bound_surface_makes_completion_incomplete() {
    assert_eq!(
        MAX_SURFACE_MEMBERS, 512,
        "the member bound is a named constant"
    );
    let page = "const use = Huge.";
    let io = fixture_io(page);
    io.add_file(HUGE_DTS, huge_sdk_text());
    let fixture = fixture_with_io(io, page);
    let snapshot = fixture.host.snapshot();
    let at = position_after(page, "Huge.", 0);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert_eq!(
        outcome.items.len(),
        MAX_SURFACE_MEMBERS,
        "the bound is the member count, not the declared count"
    );
    assert!(
        !outcome.complete,
        "a member list cut by the bound is not the whole one"
    );
}

// ------------------------------ 7. qualified ambient members and heritage

/// A two-level nested ambient namespace: `ohos.ability.start` is a qualified
/// name the ambient index publishes and both the surface and navigation resolve
/// as one declaration.
const OHOS_DTS: &str = "/surface/sdk/openharmony/ets/component/ohos.d.ts";
const OHOS_DTS_TEXT: &str = "\
declare namespace ohos {
  namespace ability {
    function start(want: Want): void;
  }
}
declare interface Want { bundleName: string; }
";

/// A cross-file generic heritage fixture: `Base<T>` is re-exported through a
/// barrel and inherited with `string` written as the argument.
const HERITAGE_BASE_DTS: &str = "/surface/sdk/openharmony/ets/component/heritage_base.d.ts";
const HERITAGE_BASE_TEXT: &str = "\
export interface Base<T> {
  value: T;
  run(input: T): Promise<T>;
}
";
const HERITAGE_BARREL_DTS: &str = "/surface/sdk/openharmony/ets/component/heritage_barrel.d.ts";
const HERITAGE_BARREL_TEXT: &str = "export { Base } from './heritage_base';\n";
const HERITAGE_CHILD_DTS: &str = "/surface/sdk/openharmony/ets/component/heritage_child.d.ts";
const HERITAGE_CHILD_TEXT: &str = "\
import { Base } from './heritage_barrel';
export interface Child extends Base<string> {
  own: number;
}
export interface Alias extends Base<number> {
  tagged: boolean;
}
export interface Left extends Base<string> {}
export interface Right extends Base<string> {}
export interface Diamond extends Left, Right {
  both: number;
}
export interface CyclicA extends CyclicB {}
export interface CyclicB extends CyclicA {}
export interface Dangling extends NoSuchBase {
  kept: number;
}
";

/// The page naming every heritage head, so the ambient bootstrap publishes the
/// child declaration file (and, through its imports, the barrel and the base).
const HERITAGE_PAGE: &str = "\
const b: Base<string> = source;
const c: Child = source;
const a: Alias = source;
const d: Diamond = source;
const x: CyclicA = source;
const g: Dangling = source;
Child.
";

/// Declaration-merging fixture: one file declares `interface Same` and the
/// merged `function Util` / `namespace Util` pair; a second declares a second
/// `interface Same` and the `Other` marker that publishes it.
const MERGE_A_DTS: &str = "/surface/sdk/openharmony/ets/component/merge_a.d.ts";
const MERGE_A_TEXT: &str = "\
declare interface BaseA { fromA: number; }
declare interface Same extends BaseA { alpha: number; }
declare function Util(x: number): void;
declare namespace Util { function a(): void; }
";
const MERGE_B_DTS: &str = "/surface/sdk/openharmony/ets/component/merge_b.d.ts";
const MERGE_B_TEXT: &str = "\
declare interface BaseB { fromB: string; }
declare interface Same extends BaseB { beta: string; }
declare function Util(x: string): string;
declare interface Other { flag: boolean; }
declare interface MergedChild extends Same { own: boolean; }
";
const MERGE_PAGE: &str = "\
const s: Same = source;
const u = Util;
const o: Other = source;
";

/// The merging fixture: both declaration files published (the page names a
/// distinct capitalized name of each), over [`MERGE_PAGE`].
fn merge_fixture() -> Fixture {
    merge_fixture_with(MERGE_PAGE)
}

fn merge_fixture_with(page: &str) -> Fixture {
    let io = fixture_io(page);
    io.add_file(MERGE_A_DTS, MERGE_A_TEXT)
        .add_file(MERGE_B_DTS, MERGE_B_TEXT);
    fixture_with_io(io, page)
}

/// The heritage fixture: the base/barrel/child declaration files added to the
/// in-memory SDK, over [`HERITAGE_PAGE`].
fn heritage_fixture() -> Fixture {
    let io = fixture_io(HERITAGE_PAGE);
    io.add_file(HERITAGE_BASE_DTS, HERITAGE_BASE_TEXT)
        .add_file(HERITAGE_BARREL_DTS, HERITAGE_BARREL_TEXT)
        .add_file(HERITAGE_CHILD_DTS, HERITAGE_CHILD_TEXT);
    fixture_with_io(io, HERITAGE_PAGE)
}

/// A qualified ambient function resolves as one declaration: the surface's
/// `declaration_of`/`resolve_name_in` and the caret's `definition` all answer the
/// `start` token of `ohos.d.ts`, and the whole nested path is reachable.
#[test]
fn a_qualified_ambient_namespace_function_resolves_as_one_declaration() {
    let page = "const w: Want = source;\nohos.ability.start(w);\n";
    let io = fixture_io(page);
    io.add_file(OHOS_DTS, OHOS_DTS_TEXT);
    let fixture = fixture_with_io(io, page);
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let declaration = surface
        .declaration_of(
            &graph
                .resolve_ambient("ohos.ability.start")
                .expect("published name"),
        )
        .expect("the nested namespace function is an indexed ambient name");
    assert_eq!(declaration.kind, ItemKind::Function);
    assert_eq!(declaration.module.path, PathBuf::from(OHOS_DTS));
    assert!(
        declaration.headline.starts_with("function start("),
        "the declaration renders its own signature: {}",
        declaration.headline
    );

    let resolved = surface
        .resolve_name_in(&main, "ohos.ability.start")
        .expect("the qualified path resolves segment by segment");
    assert_eq!(
        resolved.name_range, declaration.name_range,
        "the two entry points agree on one declaration identity"
    );
    assert_eq!(resolved.module.path, declaration.module.path);

    let location = definition(&snapshot, &fixture.page, position_of(page, "start", 0))
        .expect("definition on the qualified member reaches the SDK");
    assert_eq!(location.uri.as_str(), path_to_uri(Path::new(OHOS_DTS)));
    assert_eq!(
        location.range,
        range_of(OHOS_DTS_TEXT, "start", 0),
        "definition points at the member's own declaration"
    );

    let value = markdown(
        &hover(&snapshot, &fixture.page, position_of(page, "start", 0))
            .expect("hover on the qualified member"),
    );
    assert_eq!(
        value,
        "```ets\n(method) ability.start(want: Want): void\n```\n\ndeclared at line 2, character \
         13 in ohos.d.ts",
        "hover renders the immediate namespace owner, declaration, and file"
    );
}

/// The **real import shape**: the page reaches the SDK namespace through a
/// `@kit.*` barrel, exactly as `import { hilog } from
/// '@kit.PerformanceAnalysisKit'` does. The head of the qualified member is an
/// **import binding**, and the declaration lives in `api/@ohos.*.d.ts` — an
/// area that is not an ambient global and therefore is not in the ambient name
/// index at all. Definition and hover on the member must still reach the
/// member's own declaration token, through the same resolution the other
/// features read.
#[test]
fn an_imported_sdk_namespace_member_resolves_to_its_declaration() {
    const HONOR_IMPL_DTS: &str = "/surface/sdk/openharmony/ets/api/@ohos.surfacehonor.d.ts";
    const HONOR_IMPL_TEXT: &str = "\
declare namespace surfacehonor {
  function info(domain: number, tag: string, format: string, ...args: any[]): void;
  const level: number;
}
export default surfacehonor;
";
    const HONOR_KIT_DTS: &str = "/surface/sdk/openharmony/ets/kits/@kit.SurfaceHonor.d.ts";
    const HONOR_KIT_TEXT: &str = "\
import surfacehonor from '@ohos.surfacehonor';
export { surfacehonor };
";
    const HONOR_PAGE: &str = "\
import { surfacehonor } from '@kit.SurfaceHonor';
surfacehonor.info(0, 'tag', 'format');
const again = () => surfacehonor.info(1, 'tag', 'again');
";
    let io = fixture_io(HONOR_PAGE);
    io.add_file(HONOR_IMPL_DTS, HONOR_IMPL_TEXT);
    io.add_file(HONOR_KIT_DTS, HONOR_KIT_TEXT);
    let fixture = fixture_with_io(io, HONOR_PAGE);
    let snapshot = fixture.host.snapshot();

    let location = definition(&snapshot, &fixture.page, position_of(HONOR_PAGE, "info", 0))
        .expect("definition on the imported namespace member reaches the SDK");
    assert_eq!(
        location.uri.as_str(),
        path_to_uri(Path::new(HONOR_IMPL_DTS))
    );
    assert_eq!(
        location.range,
        range_of(HONOR_IMPL_TEXT, "info", 0),
        "definition points at the member's own declaration token"
    );

    let value = markdown(
        &hover(&snapshot, &fixture.page, position_of(HONOR_PAGE, "info", 0))
            .expect("hover on the imported namespace member"),
    );
    assert_eq!(
        value,
        "```ets\n(method) surfacehonor.info(domain: number, tag: string, format: string, ...args: \
         any[]): void\n```\n\ndeclared at line 1, character 11 in @ohos.surfacehonor.d.ts",
        "hover renders the namespace owner, declaration, and its own file"
    );

    // The member is a **qualified** use in a sibling file, so neither an
    // import binding nor a re-export entry enumerates it: the answer must come
    // from the SDK member's own use scan, and it must carry both spellings.
    let page_uri = path_to_uri(Path::new(PAGE));
    let found: Vec<(String, _)> = references(
        &snapshot,
        &fixture.page,
        position_of(HONOR_PAGE, "info", 0),
        true,
    )
    .into_iter()
    .map(|location| (location.uri.as_str().to_string(), location.range))
    .collect();
    assert_eq!(
        found,
        vec![
            (
                path_to_uri(Path::new(HONOR_IMPL_DTS)),
                range_of(HONOR_IMPL_TEXT, "info", 0)
            ),
            (page_uri.clone(), range_of(HONOR_PAGE, "info", 0)),
            (page_uri, range_of(HONOR_PAGE, "info", 1)),
        ],
        "references carry the declaration and every qualified use"
    );

    // The imported receiver behaves like the ambient one for the other two
    // consumers: the surface resolves the head through the kit and then walks
    // the declaration's members, so completion lists them and signature help
    // presents the declared parameters.
    const HONOR_MEMBERS: &str = "\
import { surfacehonor } from '@kit.SurfaceHonor';
surfacehonor.";
    let io = fixture_io(HONOR_MEMBERS);
    io.add_file(HONOR_IMPL_DTS, HONOR_IMPL_TEXT);
    io.add_file(HONOR_KIT_DTS, HONOR_KIT_TEXT);
    let fixture = fixture_with_io(io, HONOR_MEMBERS);
    let snapshot = fixture.host.snapshot();
    let offered = labels(&completion(
        &snapshot,
        &fixture.page,
        position_at_end(HONOR_MEMBERS),
    ));
    assert_eq!(
        offered,
        vec![
            "info(domain: number, tag: string, format: string, ...args: any[]): void".to_string(),
            "level: number".to_string(),
        ],
        "the imported namespace offers its declared members"
    );

    const HONOR_CALL: &str = "\
import { surfacehonor } from '@kit.SurfaceHonor';
surfacehonor.info(";
    let io = fixture_io(HONOR_CALL);
    io.add_file(HONOR_IMPL_DTS, HONOR_IMPL_TEXT);
    io.add_file(HONOR_KIT_DTS, HONOR_KIT_TEXT);
    let fixture = fixture_with_io(io, HONOR_CALL);
    let snapshot = fixture.host.snapshot();
    let help = signature_help(&snapshot, &fixture.page, position_at_end(HONOR_CALL))
        .expect("signature help on the imported qualified call");
    assert!(
        help.signatures[0].label.starts_with("info(")
            && help.signatures[0].label.contains("domain: number"),
        "the declared signature is presented: {:?}",
        help.signatures[0].label
    );
}

/// The nested namespace's members complete level by level: `ohos.` offers the
/// nested namespace, `ohos.ability.` its function, and signature help on the
/// qualified call presents the declared signature.
#[test]
fn nested_namespace_members_complete_and_help_by_level() {
    let top = "const w: Want = source;\nohos.\n";
    let io = fixture_io(top);
    io.add_file(OHOS_DTS, OHOS_DTS_TEXT);
    let fixture = fixture_with_io(io, top);
    let snapshot = fixture.host.snapshot();
    let at = position_after(top, "ohos.", 0);
    assert_eq!(
        labels(&completion(&snapshot, &fixture.page, at)),
        // A namespace member's label is its bare name, like every other
        // declaration-head label (`completion_label`, `ItemKind::Namespace`).
        vec!["ability"],
        "the outer namespace offers its nested namespace"
    );

    let nested = "const w: Want = source;\nohos.ability.\n";
    let io = fixture_io(nested);
    io.add_file(OHOS_DTS, OHOS_DTS_TEXT);
    let fixture = fixture_with_io(io, nested);
    let snapshot = fixture.host.snapshot();
    let at = position_after(nested, "ohos.ability.", 0);
    assert_eq!(
        labels(&completion(&snapshot, &fixture.page, at)),
        vec!["start(want: Want): void"],
        "the nested namespace offers its function through the qualified receiver"
    );

    let call = "const w: Want = source;\nohos.ability.start(";
    let io = fixture_io(call);
    io.add_file(OHOS_DTS, OHOS_DTS_TEXT);
    let fixture = fixture_with_io(io, call);
    let snapshot = fixture.host.snapshot();
    let help = signature_help(&snapshot, &fixture.page, position_at_end(call))
        .expect("signature help on the qualified call");
    assert_eq!(
        help.signatures[0].label, "start(want: Want): void",
        "the declared signature is presented"
    );
}

/// A cross-file generic base reached through a barrel substitutes its written
/// argument: `Child extends Base<string>` offers `own`, `value: string` and
/// `run(input: string): Promise<string>`, and the answer is complete.
#[test]
fn a_reexported_generic_base_substitutes_across_files() {
    let fixture = heritage_fixture();
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let child = surface
        .resolve_name_in(&main, "Child")
        .expect("the child declaration resolves");
    assert_eq!(child.module.path, PathBuf::from(HERITAGE_CHILD_DTS));
    let resolved = surface.members_of(&child);
    assert_eq!(
        member_names(&resolved),
        vec!["own", "value", "run"],
        "own members first, then the inherited base's"
    );
    assert!(
        resolved.complete && resolved.degraded.is_empty(),
        "the generic base is substituted, so nothing is missing: {:?}",
        resolved.degraded
    );
    assert_eq!(
        resolved.member("value").map(|member| member.detail.clone()),
        Some("value: string".to_string()),
        "the inherited property's type is substituted"
    );
    assert_eq!(
        resolved.member("run").map(|member| member.detail.clone()),
        Some("run(input: string): Promise<string>".to_string()),
        "the inherited method's parameter and return types are substituted"
    );
    assert!(
        resolved
            .member("value")
            .is_some_and(|member| member.inherited),
        "the substituted member is still marked inherited"
    );
    assert_eq!(
        resolved
            .member("value")
            .map(|member| member.declaration.module.path.clone()),
        Some(PathBuf::from(HERITAGE_BASE_DTS)),
        "the member's declaration identity is the base file, not the barrel"
    );

    // The feature projection: completion at `Child.` is the same list.
    let fixture = heritage_fixture();
    let snapshot = fixture.host.snapshot();
    let at = position_after(HERITAGE_PAGE, "Child.", 0);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert_eq!(
        labels(&outcome.items),
        vec![
            "own: number",
            "value: string",
            "run(input: string): Promise<string>"
        ]
    );
    assert!(outcome.complete);
    assert_eq!(
        detail(&outcome.items, "value"),
        "value: string",
        "completion shows the substituted type"
    );
}

/// A generic base whose argument is a different type substitutes that argument,
/// and the surface still reports the base declaration's own members.
#[test]
fn a_generic_base_substitutes_its_own_written_argument() {
    let fixture = heritage_fixture();
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let alias = surface
        .resolve_name_in(&main, "Alias")
        .expect("the alias declaration resolves");
    let resolved = surface.members_of(&alias);
    assert_eq!(
        resolved.member("value").map(|m| m.detail.clone()),
        Some("value: number".to_string())
    );
    assert_eq!(
        resolved.member("run").map(|m| m.detail.clone()),
        Some("run(input: number): Promise<number>".to_string())
    );
}

/// Diamond inheritance: two bases reached through two interfaces merge without
/// duplicating the shared base's members, and the surface stays complete.
#[test]
fn a_diamond_heritage_merges_the_shared_base_once() {
    let fixture = heritage_fixture();
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let diamond = surface
        .resolve_name_in(&main, "Diamond")
        .expect("the diamond interface resolves");
    let resolved = surface.members_of(&diamond);
    assert_eq!(
        member_names(&resolved),
        vec!["both", "value", "run"],
        "the shared base's members appear once"
    );
    assert!(
        resolved.complete,
        "reaching the same base twice is not a cycle: {:?}",
        resolved.degraded
    );
}

/// A heritage cycle and an unresolved base each degrade explicitly and never
/// fabricate a member; the answer is not complete. The provider is read zero
/// times across all of these queries.
#[test]
fn cyclic_and_unresolved_heritage_degrade_without_reading_the_provider() {
    let fixture = heritage_fixture();
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let watermark = snapshot.provider_reads();

    let cyclic = surface
        .resolve_name_in(&main, "CyclicA")
        .expect("the cyclic interface resolves");
    let resolved = surface.members_of(&cyclic);
    assert!(
        !resolved.complete && resolved.degraded.contains(&Degradation::HeritageCycle),
        "the cycle is reported: {:?}",
        resolved.degraded
    );

    let dangling = surface
        .resolve_name_in(&main, "Dangling")
        .expect("the dangling interface resolves");
    let resolved = surface.members_of(&dangling);
    assert_eq!(member_names(&resolved), vec!["kept"]);
    assert!(
        !resolved.complete && resolved.degraded.contains(&Degradation::UnresolvedBase),
        "the unresolved base is reported: {:?}",
        resolved.degraded
    );
    assert_eq!(
        snapshot.provider_reads(),
        watermark,
        "resolving heritage reads no provider"
    );
}

/// A namespace function member resolves as its own declaration identity:
/// `declaration_of` and the caret's `definition` name the same `info` token, and
/// the namespace's member surface carries the function.
#[test]
fn a_namespace_function_member_resolves_for_definition_and_completion() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let declaration = surface
        .declaration_of(&graph.resolve_ambient("Hilog.info").expect("published name"))
        .expect("the namespace function is an indexed ambient member");
    assert_eq!(declaration.kind, ItemKind::Function);
    assert_eq!(declaration.module.path, PathBuf::from(HILOG_DTS));
    assert!(
        !declaration.name_range.is_empty(),
        "the indexed identity is a real token, not an empty span"
    );

    let location = definition(&snapshot, &fixture.page, position_of(PAGE_TEXT, "info", 0))
        .expect("definition on the namespace member reaches the SDK");
    assert_eq!(location.uri.as_str(), path_to_uri(Path::new(HILOG_DTS)));
    assert_eq!(location.range, range_of(HILOG_DTS_TEXT, "info", 0));

    let namespace = surface
        .resolve_name_in(&main, "Hilog")
        .expect("the ambient namespace resolves");
    let members = surface.members_of(&namespace);
    assert!(
        members
            .member("info")
            .is_some_and(|member| member.kind == ItemKind::Function),
        "the namespace's own member surface carries the function"
    );
    assert_eq!(
        surface
            .member_of_receiver(&main, "Hilog", "info")
            .map(|member| member.declaration.name_range),
        Some(declaration.name_range),
        "the member lookup and the ambient index name one declaration"
    );
}

/// Declaration merging keeps every physical site independently inspectable,
/// while the explicit group surface is their public union.
#[test]
fn merged_ambient_sites_keep_physical_and_public_group_surfaces() {
    let fixture = merge_fixture();
    let snapshot = fixture.host.snapshot();
    let (graph, main) = main_module(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);

    let same = surface.ambient_group("Same");
    assert_eq!(same.len(), 2, "both interface sites are kept: {same:?}");
    let mut per_site: Vec<Vec<String>> = same
        .iter()
        .map(|decl| member_names(&surface.members_of(decl)))
        .collect();
    per_site.sort();
    assert_eq!(
        per_site,
        vec![
            vec!["alpha".to_string(), "fromA".to_string()],
            vec!["beta".to_string(), "fromB".to_string()],
        ],
        "each site's own surface carries only its own member"
    );
    assert_eq!(
        member_names(&surface.members_of_group(&same)),
        vec!["alpha", "fromA", "beta", "fromB"],
        "the public group surface unions direct and inherited members"
    );

    let util = surface.ambient_group("Util");
    let mut kinds: Vec<ItemKind> = util.iter().map(|decl| decl.kind).collect();
    kinds.sort_by_key(|kind| format!("{kind:?}"));
    assert_eq!(
        kinds,
        vec![ItemKind::Function, ItemKind::Function, ItemKind::Namespace],
        "the function overloads and namespace half stay separate sites"
    );
    assert_eq!(
        surface.resolve_group_in(&main, "Util").len(),
        3,
        "the module-scoped group answers every overload and namespace half"
    );
}

/// Completion, navigation, hover and signature help all consume declaration
/// groups instead of whichever physical declaration the ambient index returns
/// first. This pins both interface+interface and function+namespace merging at
/// the user-visible feature boundary.
#[test]
fn merged_ambient_groups_drive_every_sdk_feature() {
    const PREFIX: &str = "\
const s: Same = source;
const o: Other = source;
const c: MergedChild = source;
";
    let same_page = format!("{PREFIX}Same.\n");
    let fixture = merge_fixture_with(&same_page);
    let snapshot = fixture.host.snapshot();
    let same_items = completion(
        &snapshot,
        &fixture.page,
        position_after(&same_page, "Same.", 0),
    );
    assert_eq!(
        labels(&same_items),
        vec![
            "alpha: number",
            "fromA: number",
            "beta: string",
            "fromB: string"
        ],
        "completion unions both interface sites and both heritage chains"
    );

    let child_page = format!("{PREFIX}MergedChild.\n");
    let fixture = merge_fixture_with(&child_page);
    let snapshot = fixture.host.snapshot();
    let child_items = completion(
        &snapshot,
        &fixture.page,
        position_after(&child_page, "MergedChild.", 0),
    );
    assert_eq!(
        labels(&child_items),
        vec![
            "own: boolean",
            "alpha: number",
            "fromA: number",
            "beta: string",
            "fromB: string"
        ],
        "a type extending the merged interface traverses every declaration site"
    );

    let util_page = format!("{PREFIX}Util.\n");
    let fixture = merge_fixture_with(&util_page);
    let snapshot = fixture.host.snapshot();
    let util_items = completion(
        &snapshot,
        &fixture.page,
        position_after(&util_page, "Util.", 0),
    );
    assert_eq!(
        labels(&util_items),
        vec!["a(): void"],
        "the namespace half contributes members even when the function is canonical"
    );

    let function_page = format!("{PREFIX}Util(");
    let fixture = merge_fixture_with(&function_page);
    let snapshot = fixture.host.snapshot();
    let function_help = signature_help(
        &snapshot,
        &fixture.page,
        position_after(&function_page, "Util(", 0),
    )
    .expect("the merged function overloads provide signature help");
    assert_eq!(
        function_help
            .signatures
            .iter()
            .map(|signature| signature.label.clone())
            .collect::<Vec<_>>(),
        vec![
            "Util(x: number): void".to_string(),
            "Util(x: string): string".to_string(),
        ]
    );

    let member_page = format!("{PREFIX}Util.a(");
    let fixture = merge_fixture_with(&member_page);
    let snapshot = fixture.host.snapshot();
    let member_help = signature_help(
        &snapshot,
        &fixture.page,
        position_after(&member_page, "Util.a(", 0),
    )
    .expect("the namespace half's member provides signature help");
    assert_eq!(member_help.signatures[0].label, "a(): void");

    let definition = definition(&snapshot, &fixture.page, position_of(&member_page, "a", 0))
        .expect("the merged namespace member has a definition");
    assert_eq!(definition.uri.as_str(), path_to_uri(Path::new(MERGE_A_DTS)));
    assert_eq!(definition.range, range_of(MERGE_A_TEXT, "a", 0));

    let rendered = hover(&snapshot, &fixture.page, position_of(&member_page, "a", 0))
        .expect("the merged namespace member has hover");
    assert!(
        markdown(&rendered).contains("a(): void"),
        "hover renders the namespace member declaration"
    );
}

#[test]
fn ambient_cap_preserves_exact_prefix_matches_ahead_of_fuzzy_names() {
    let fuzzy: Vec<String> = (0..MAX_AMBIENT_COMPLETIONS + 20)
        .map(|n| format!("A_i_{n:03}"))
        .collect();
    let declarations = fuzzy
        .iter()
        .map(|name| format!("declare const {name}: number;\n"))
        .collect::<String>()
        + "declare class Image {}\n";
    let text = format!(
        "const seed = [{}, Image];\nconst result = I;\n",
        fuzzy.join(", ")
    );
    let io = fixture_io(&text);
    io.add_file(
        Path::new(TEXT_DTS)
            .parent()
            .unwrap()
            .join("completion-cap.d.ts"),
        declarations,
    );
    let fixture = fixture_with_io(io, &text);
    let snapshot = fixture.host.snapshot();
    let at = position_at(&text, text.rfind("I;").unwrap() + 1);
    let outcome = completion_outcome(&snapshot, &fixture.page, at);
    assert!(outcome.items.iter().any(|item| item.label == "Image"));
    assert_eq!(
        outcome
            .items
            .iter()
            .filter(|item| item.label == "Image" || item.label.starts_with("A_i_"))
            .count(),
        MAX_AMBIENT_COMPLETIONS
    );

    assert!(
        !outcome.complete,
        "the bound still reports real dropped candidates"
    );
}

#[test]
fn ambient_stream_preserves_all_fuzzy_tiers_and_unicode_order() {
    let names = [
        "AlphaImage",
        "Image",
        "imageView",
        "I_M_a_g_e",
        "ImAgeCase",
        "myImage",
        "i",
        "İmage",
        "你好Image",
        "ΩImage",
        "UIStack",
        "ImageLast",
    ];
    for (prefix, expected) in [
        (
            "im",
            vec![
                "ImAgeCase",
                "Image",
                "ImageLast",
                "imageView",
                "AlphaImage",
                "myImage",
                "ΩImage",
                "你好Image",
                "I_M_a_g_e",
                "İmage",
            ],
        ),
        (
            "IM",
            vec![
                "ImAgeCase",
                "Image",
                "ImageLast",
                "imageView",
                "AlphaImage",
                "myImage",
                "ΩImage",
                "你好Image",
                "I_M_a_g_e",
                "İmage",
            ],
        ),
        ("你", vec!["你好Image"]),
        ("Ω", vec!["ΩImage"]),
    ] {
        let text = format!("const seed = Publisher;\nconst result = {prefix}");
        let io = fixture_io(&text);
        let declarations = "declare const Publisher: number;\n".to_owned()
            + &names
                .iter()
                .map(|name| format!("declare const {name}: number;\n"))
                .collect::<String>();
        io.add_file(BULK_DTS, declarations);
        let fixture = fixture_with_io(io, &text);
        let snapshot = fixture.host.snapshot();
        let reads = snapshot.provider_reads();
        let outcome = completion_outcome(&snapshot, &fixture.page, position_at(&text, text.len()));
        let offered = outcome
            .items
            .iter()
            .filter(|item| names.contains(&item.label.as_str()))
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            offered, expected,
            "{prefix}: prefix, substring, subsequence and lexical ties keep their order"
        );
        assert_eq!(snapshot.provider_reads(), reads);
    }
}
