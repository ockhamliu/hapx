//! SDK type inference: the structured public type surface feeding body
//! inference through the nominal seam.
//!
//! `analysis/sdk_surface` reads what a declaration *says*; `analysis/sdk_types`
//! turns that into the checker's interned types and answers a `NominalType`;
//! `analysis/infer` consumes it. This file pins that chain end to end over a
//! **hermetic** in-memory SDK tree and project: every expected type below is
//! read back from a declaration, never hard-coded as a member list.
//!
//! What is pinned:
//!
//! * an ambient SDK annotation (`Want`) types a variable, a member access on it
//!   resolves the member's declared type, and a property chain continues
//!   (`want.detail.size`);
//! * a **call result** continues: `Text('x')` is the `TextInterface`'s declared
//!   return type `TextAttribute`, and `Text('x').fontSize(12)` is again
//!   `TextAttribute`;
//! * nested generics substitute positionally (`Array<Promise<WantDetail>>` →
//!   element `Promise<WantDetail>` → member `value` → `WantDetail`);
//! * a declaration imported from another file inherits an ambient SDK base
//!   (`Local extends Want`), so the import-binding and `extends` paths agree;
//! * every degradation is **observable** (`complete == false` plus the matching
//!   `Degradation`): an unresolved base, the heritage depth bound, the member
//!   bound, an unresolvable member type and an unbound type parameter; and an
//!   unknown name answers `None` rather than a fabricated shape;
//! * the control: the same expression read through the kernel façade
//!   (`expr_type_at`, no nominal environment) stays `unknown`, so the SDK
//!   answers below come from the seam and not from a vacuous assertion;
//! * the queries read no provider.
//!
//! All inputs are frozen before the queries: the model build, the project
//! preload and the page's document read through one in-memory provider.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arkts_lsp::analysis::ModuleGraph;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::infer::expr_type_at;
use arkts_lsp::analysis::sdk_types::{NominalValueEnv, SdkTypeEnv};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::analysis::ty::{Degradation, NominalEnv, NominalType, TyInterner, TypeReference};
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{ModuleModel, ProjectModel};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, TextPosition, path_to_uri};
use arkts_lsp_test_support::coords::offset_of;

// ------------------------------------------------------------------ fixture

const ROOT: &str = "/infer/project";
const ETS: &str = "/infer/project/entry/src/main/ets";
const PAGE: &str = "/infer/project/entry/src/main/ets/Index.ets";
const LOCAL: &str = "/infer/project/entry/src/main/ets/local.ets";

const SDK_ROOT: &str = "/infer/sdk";
const WANT_DTS: &str = "/infer/sdk/openharmony/ets/component/want.d.ts";
const TEXT_DTS: &str = "/infer/sdk/openharmony/ets/component/text.d.ts";
const ALIAS_DTS: &str = "/infer/sdk/openharmony/ets/component/alias.d.ts";
const ALIAS_UNITS_DTS: &str = "/infer/sdk/openharmony/ets/component/alias_units.d.ts";
const DEEP_DTS: &str = "/infer/sdk/openharmony/ets/component/deep.d.ts";
const HUGE_DTS: &str = "/infer/sdk/openharmony/ets/component/huge.d.ts";
const ODD_DTS: &str = "/infer/sdk/openharmony/ets/component/odd.d.ts";
const SDK_PKG_TEXT: &str = "{\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}\n";
/// Declaration merging across two ambient files: each declares an `interface
/// Merged` carrying one member. The page names a distinct capitalized name in
/// each file (`Alpha`/`Beta`), so both files are published and the merged group
/// is visible; `Merged` itself resolves to the first declaring file.
const MERGED_A_DTS: &str = "/infer/sdk/openharmony/ets/component/merged_a.d.ts";
const MERGED_B_DTS: &str = "/infer/sdk/openharmony/ets/component/merged_b.d.ts";
const MERGED_A_TEXT: &str = "\
declare interface Merged { alpha: number; }
declare interface Alpha { flag: boolean; }
";
const MERGED_B_TEXT: &str = "\
declare interface Merged { beta: string; }
declare interface Beta { flag: boolean; }
";

/// The SDK declarations: an interface with a primitive, a named, an array and a
/// **nested generic** member; a second interface; a generic interface; a base
/// and a derived interface; and a broken base.
const WANT_DTS_TEXT: &str = "\
declare interface Want {
  bundleName: string;
  detail: WantDetail;
  numbers: Array<number>;
  items: Array<Promise<WantDetail>>;
  optionalName?: string;
}
declare interface WantDetail {
  size: number;
}
declare interface Promise<T> {
  value: T;
}
declare interface Array<T> {
  length: number;
}
declare interface Wrap<T> {
  value: T;
}
declare interface Base {
  baseFlag: boolean;
}
declare interface Derived extends Base {
  own: number;
}
declare interface Broken extends NoSuchBase {
  own: number;
}
";

/// The call-result fixture: a component value whose declared type is an
/// interface with a call signature returning `TextAttribute`.
const TEXT_DTS_TEXT: &str = "\
declare interface TextInterface {
  (content?: string): TextAttribute;
}
declare const Text: TextInterface;
declare class TextAttribute {
  fontSize(value: number): TextAttribute;
  fontColor(value: number): TextAttribute;
}
";

/// The alias fixture: one attribute class whose parameter types are **`type`
/// aliases** — the shape is about. Everything the aliases name is
/// declared beside them (`Length`, `Chain`, ...), except `ResourceColor`, whose
/// declaration lives in [`ALIAS_UNITS_DTS`]; that split is what pins the
/// cross-file half.
///
/// The chain is two hops (`Chain` -> `MidAlias` -> `BaseAlias`), the targets are
/// a union, an interface, an array and a function type, and the boundaries are
/// spelled in place: a self cycle, a two-alias cycle, an alias whose
/// right-hand side the reader keeps verbatim (`keyof Want`), a bare name no
/// declaration introduces (`NoSuchType`), and a **generic** alias
/// (`Container<T>`), which this adapter deliberately does not expand.
const ALIAS_DTS_TEXT: &str = "\
declare class AliasAttribute {
  fontColor(value: ResourceColor): AliasAttribute;
  width(value: Length): AliasAttribute;
  backgroundColor(value: ResourceColor): AliasAttribute;
  chain(value: Chain): AliasAttribute;
  iface(value: WantAlias): AliasAttribute;
  numbers(value: Numbers): AliasAttribute;
  handler(value: Handler): AliasAttribute;
  unreadable(value: KeyOfAlias): AliasAttribute;
  unknownName(value: NoSuchType): AliasAttribute;
  cyclic(value: CycleA): AliasAttribute;
  selfCycle(value: SelfCycle): AliasAttribute;
  generic(value: Container<number>): AliasAttribute;
  textOnly(value: TextOnly): AliasAttribute;
}
declare type Chain = MidAlias;
declare type MidAlias = BaseAlias;
declare type BaseAlias = number | string;
declare type WantAlias = Want;
declare type Numbers = number[];
declare type Handler = (value: number) => void;
declare type KeyOfAlias = keyof Want;
declare type CycleA = CycleB;
declare type CycleB = CycleA;
declare type SelfCycle = SelfCycle;
declare type Container<T> = T | undefined;
declare type TextOnly = string;
";

/// The other file of the alias fixture: the declaration `ResourceColor` names,
/// and the two declarations its right-hand side names. Nothing on the page
/// spells any of these three names, so publishing this file is a decision of the
/// preload's alias closure — the real SDK's `units.d.ts` shape (`ResourceColor`
/// is declared there and written in `text.d.ts`).
const ALIAS_UNITS_DTS_TEXT: &str = "\
declare enum Color { Red, Green }
declare interface Resource { id: number }
declare type ResourceColor = Color | number | string | Resource;
declare type Length = string | number | Resource;
";

/// A nine-deep heritage chain: it crosses `MAX_HERITAGE_DEPTH` at the ninth
/// edge and must report the bound instead of shortening silently.
const DEEP_DTS_TEXT: &str = "\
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

/// A declaration with more members than the surface lists: the member bound.
fn huge_dts_text() -> String {
    let mut text = String::from("declare interface Huge {\n");
    for index in 0..600 {
        text.push_str(&format!("  p{index}: number;\n"));
    }
    text.push_str("}\n");
    text
}

/// A declaration whose member names a type no declaration introduces.
const ODD_DTS_TEXT: &str = "\
declare interface Odd {
  thing: SomeMissingType;
}
";

/// A project declaration importing nothing but inheriting an **ambient SDK**
/// base, so the import-binding path and the ambient path meet on one type.
const LOCAL_TEXT: &str = "\
export interface Local extends Want {
  extra: string;
}
";

/// The page: every query below reads the type of one of these bindings, so each
/// needs a name no other binding shares as a whole word.
const PAGE_TEXT: &str = "\
import { Local } from './local';
import { Missing } from './nowhere';

const w: Want = source;
const plain = source;
const bundleName = w.bundleName;
const detail = w.detail;
const detailSize = w.detail.size;
const numbers = w.numbers;
const firstNumber = w.numbers[0];
const firstItem = w.items[0];
const itemValue = w.items[0].value;
const wrap: Wrap<number> = source;
const wrapValue = wrap.value;
const bareWrap: Wrap = source;
const textAttr = Text('x');
const attrSize = Text('x').fontSize(12);
const attrChain = Text('x').fontSize(12).fontColor(0);
const direct: TextAttribute = source;
const directSize = direct.fontSize(4);
const broken: Broken = source;
const deep: C9 = source;
const huge: Huge = source;
const odd: Odd = source;
const importedValue: Local = source;
const localExtra = importedValue.extra;
const localInherited = importedValue.bundleName;
const missingMember = w.noSuchMember;
const m: Merged = source;
const alpha = m.alpha;
const beta = m.beta;
const alphaMarker: Alpha = source;
const betaMarker: Beta = source;
const alias: AliasAttribute = source;
const valueHandler = (value: number) => value;
const aliasColor = alias.fontColor(0);
const aliasWidth = alias.width(100);
const aliasBackground = alias.backgroundColor('#fff');
const aliasChain = alias.chain('x');
const aliasIface = alias.iface(want);
const aliasHandler = alias.handler(valueHandler);
const aliasUnreadable = alias.unreadable(0);
const aliasUnknownName = alias.unknownName(0);
const aliasCyclic = alias.cyclic(0);
const aliasSelfCycle = alias.selfCycle(0);
const aliasGeneric = alias.generic(0);
const aliasTextOnly = alias.textOnly(0);
const aliasBoolean = alias.fontColor(true);
";

fn project() -> Arc<ProjectModel> {
    project_at(ROOT, ETS)
}

/// [`project`] over another root, for the fixtures that need their own SDK
/// tree beside the shared one.
fn project_at(root: &str, ets: &str) -> Arc<ProjectModel> {
    Arc::new(ProjectModel {
        effective: Default::default(),
        root: PathBuf::from(root),
        workspace_uri: path_to_uri(Path::new(root)),
        modules: vec![ModuleModel {
            name: "entry".to_string(),
            root: PathBuf::from(root).join("entry"),
            source_root: PathBuf::from(ets),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: vec![PathBuf::from(root).join("oh_modules")],
            sdk: None,
        }],
        products: Vec::new(),
        sdk: SdkVersions {
            compile: Some("5.0.0(12)".to_string()),
            compatible: None,
            target: None,
        },
        issues: Vec::new(),
        config_digest: "sdk-type-inference".to_string(),
    })
}

struct Fixture {
    host: AnalysisHost,
    page: String,
    file: arkts_lsp::base_db::FileId,
}

fn fixture() -> Fixture {
    let huge = huge_dts_text();
    fixture_over(
        project(),
        SDK_ROOT,
        PAGE,
        PAGE_TEXT,
        &[
            (LOCAL, LOCAL_TEXT),
            (WANT_DTS, WANT_DTS_TEXT),
            (TEXT_DTS, TEXT_DTS_TEXT),
            (ALIAS_DTS, ALIAS_DTS_TEXT),
            (ALIAS_UNITS_DTS, ALIAS_UNITS_DTS_TEXT),
            (DEEP_DTS, DEEP_DTS_TEXT),
            (HUGE_DTS, huge.as_str()),
            (ODD_DTS, ODD_DTS_TEXT),
            (MERGED_A_DTS, MERGED_A_TEXT),
            (MERGED_B_DTS, MERGED_B_TEXT),
        ],
    )
}

/// One hermetic fixture: `project` and its one module, the SDK at `sdk_root`
/// over `files` (SDK and project declarations together), and the open `page`.
fn fixture_over(
    project: Arc<ProjectModel>,
    sdk_root: &str,
    page: &str,
    page_text: &str,
    files: &[(&str, &str)],
) -> Fixture {
    let io = Arc::new(MemLoaderIo::new());
    for (path, text) in files {
        io.add_file(*path, *text);
    }
    io.add_file(page, page_text)
        .add_file(format!("{sdk_root}/sdk-pkg.json"), SDK_PKG_TEXT);
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(sdk_root)));
    assert!(
        sdk.declaration_subroot().is_some(),
        "the fixture SDK exposes its declaration subroot"
    );
    let mut host = AnalysisHost::with_loader_io(project, sdk, io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the fixture preload reports no failure: {:?}",
        load.report.failures
    );
    let page_uri = path_to_uri(Path::new(page));
    host.open(Document::from_path(
        page_uri.clone(),
        Path::new(page),
        1,
        page_text,
    ));
    let snapshot = host.snapshot();
    let file = snapshot
        .file_id(&page_uri)
        .expect("the open page is interned");
    drop(snapshot);
    Fixture {
        host,
        page: page_uri,
        file,
    }
}

/// The interned position of the `occurrence`-th whole-word `needle` of the page.
fn at(needle: &str, occurrence: usize) -> TextPosition {
    at_in(PAGE_TEXT, needle, occurrence)
}

/// [`at`] over any page text: the fixtures other than the shared one spell
/// their own page.
fn at_in(text: &str, needle: &str, occurrence: usize) -> TextPosition {
    let offset = offset_of(text, needle, occurrence);
    TextPosition::new(u32::try_from(offset).expect("offset fits in u32"))
}

/// The displayed type of the `needle`-named binding of the page, read through
/// the snapshot inference façade.
fn display_of(
    snapshot: &AnalysisSnapshot,
    file: arkts_lsp::base_db::FileId,
    needle: &str,
) -> String {
    display_of_in(snapshot, file, PAGE_TEXT, needle)
}

/// [`display_of`] over any page text.
fn display_of_in(
    snapshot: &AnalysisSnapshot,
    file: arkts_lsp::base_db::FileId,
    text: &str,
    needle: &str,
) -> String {
    arkts_lsp::analysis::infer::expr_type_in_file(snapshot, file, at_in(text, needle, 0))
        .unwrap_or_else(|| panic!("`{needle}` has a type"))
        .display
}

/// The environment's answer for the type named `path`, with no instantiation.
fn shape_of(env: &SdkTypeEnv<'_>, types: &TyInterner, path: &str) -> Option<NominalType> {
    env.nominal(
        types,
        &TypeReference {
            path: path.into(),
            args: Vec::new(),
        },
    )
}

/// The environment over the page, built from the page's own import bindings
/// exactly as the snapshot façade builds it.
fn env_of<'a>(snapshot: &'a AnalysisSnapshot, file: arkts_lsp::base_db::FileId) -> SdkTypeEnv<'a> {
    env_of_page(snapshot, file, PAGE)
}

/// [`env_of`] over any page path.
fn env_of_page<'a>(
    snapshot: &'a AnalysisSnapshot,
    file: arkts_lsp::base_db::FileId,
    page: &str,
) -> SdkTypeEnv<'a> {
    let graph = ModuleGraph::new(snapshot);
    let main = graph.load(Path::new(page)).expect("the page loads");
    SdkTypeEnv::for_file(snapshot, file, main.tree.imports.clone()).expect("the page has a path")
}

// ------------------------------------------------------------- success paths

/// An ambient SDK annotation types a binding, a member access on it resolves
/// the member's declared type, and a property chain continues.
#[test]
fn an_ambient_sdk_annotation_types_a_binding_and_its_member_chain() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    assert_eq!(display_of(&snapshot, fixture.file, "w"), "Want");
    assert_eq!(display_of(&snapshot, fixture.file, "bundleName"), "string");
    assert_eq!(display_of(&snapshot, fixture.file, "detail"), "WantDetail");
    assert_eq!(display_of(&snapshot, fixture.file, "detailSize"), "number");
}

/// Arrays and nested generics: `Array<number>` element, the nested
/// `Array<Promise<WantDetail>>` element, and the substituted `Promise<T>`
/// member after it.
#[test]
fn nested_generics_substitute_their_arguments_positionally() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    assert_eq!(
        display_of(&snapshot, fixture.file, "numbers"),
        "Array<number>"
    );
    assert_eq!(display_of(&snapshot, fixture.file, "firstNumber"), "number");
    assert_eq!(
        display_of(&snapshot, fixture.file, "firstItem"),
        "Promise<WantDetail>"
    );
    assert_eq!(
        display_of(&snapshot, fixture.file, "itemValue"),
        "WantDetail"
    );
    assert_eq!(display_of(&snapshot, fixture.file, "wrapValue"), "number");
}

/// The call-result continuation: the component value's declared call signature
/// returns `TextAttribute`, and a member call on that result is again
/// `TextAttribute` — a chain, not one hop.
#[test]
fn a_call_result_continues_into_the_declared_return_type() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    assert_eq!(
        display_of(&snapshot, fixture.file, "textAttr"),
        "TextAttribute"
    );
    assert_eq!(
        display_of(&snapshot, fixture.file, "attrSize"),
        "TextAttribute"
    );
    assert_eq!(
        display_of(&snapshot, fixture.file, "attrChain"),
        "TextAttribute"
    );
    assert_eq!(
        display_of(&snapshot, fixture.file, "directSize"),
        "TextAttribute"
    );
}

/// An imported declaration inherits an **ambient SDK** base: the import-binding
/// path and the ambient path resolve on one type, and the inherited member is
/// reachable through it.
#[test]
fn an_imported_declaration_inherits_an_ambient_sdk_base() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    assert_eq!(
        display_of(&snapshot, fixture.file, "importedValue"),
        "Local"
    );
    assert_eq!(display_of(&snapshot, fixture.file, "localExtra"), "string");
    assert_eq!(
        display_of(&snapshot, fixture.file, "localInherited"),
        "string"
    );
}

/// Declaration merging and inherited members are visible in the shape itself,
/// not only through a feature.
#[test]
fn the_shape_carries_its_members_bases_and_degradations() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    let env = env_of(&snapshot, fixture.file);
    let types = TyInterner::new();

    let want = shape_of(&env, &types, "Want").expect("Want resolves");
    assert!(
        want.is_complete(),
        "Want is fully read: {:?}",
        want.degraded
    );
    assert_eq!(
        want.type_parameters.len(),
        0,
        "Want declares no type parameter"
    );
    assert!(want.member("bundleName").is_some());
    assert_eq!(
        want.member("optionalName").map(|member| member.optional),
        Some(true),
        "an optional member keeps its `?`"
    );

    let derived = shape_of(&env, &types, "Derived").expect("Derived resolves");
    assert!(derived.is_complete(), "{:?}", derived.degraded);
    assert_eq!(
        derived.bases,
        vec![TypeReference {
            path: "Base".into(),
            args: Vec::new()
        }],
        "the base is part of the shape"
    );
    let inherited = derived
        .member("baseFlag")
        .expect("the base member is visible");
    assert!(inherited.inherited, "the base member is marked inherited");
    let own = derived.member("own").expect("the own member is visible");
    assert!(!own.inherited, "the own member is not inherited");

    // A generic declaration exposes its declared parameters, and a callable
    // member is callable.
    let wrap = shape_of(&env, &types, "Wrap").expect("Wrap resolves");
    assert_eq!(
        wrap.type_parameters,
        vec![Box::<str>::from("T")],
        "the declared type parameter is part of the shape"
    );
    let text = shape_of(&env, &types, "Text").expect("Text resolves");
    assert!(
        text.is_complete(),
        "the component value's annotated interface reads in full: {:?}",
        text.degraded
    );
}

// ------------------------------------------------------------------ failure

/// Every degradation the surface reports is observable on the shape: an
/// unresolved base, the heritage depth bound, the member bound, an
/// unresolvable member type and an unbound type parameter each answer
/// `complete == false` with the matching reason, and never a fabricated member.
#[test]
fn bounds_and_unresolved_names_degrade_observably() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    let env = env_of(&snapshot, fixture.file);
    let types = TyInterner::new();

    let broken = shape_of(&env, &types, "Broken").expect("Broken resolves");
    assert!(!broken.complete, "an unresolved base is incomplete");
    assert!(
        broken.degraded.contains(&Degradation::UnresolvedBase),
        "an unresolved base is named: {:?}",
        broken.degraded
    );

    let deep = shape_of(&env, &types, "C9").expect("C9 resolves");
    assert!(!deep.complete, "the depth bound is incomplete");
    assert!(
        deep.degraded.contains(&Degradation::TraversalBound),
        "the heritage depth bound is named: {:?}",
        deep.degraded
    );

    let huge = shape_of(&env, &types, "Huge").expect("Huge resolves");
    assert!(!huge.complete, "the member bound is incomplete");
    assert!(
        huge.degraded.contains(&Degradation::MemberBound),
        "the member bound is named: {:?}",
        huge.degraded
    );
    assert_eq!(
        huge.members.len(),
        arkts_lsp::analysis::sdk_surface::MAX_SURFACE_MEMBERS,
        "the member bound is exactly the named constant"
    );

    let odd = shape_of(&env, &types, "Odd").expect("Odd resolves");
    assert!(!odd.complete, "an unresolvable member type is incomplete");
    assert!(
        odd.degraded.contains(&Degradation::UnresolvedType),
        "an unresolvable member type is named: {:?}",
        odd.degraded
    );

    // `Wrap` with no argument leaves its member type parameter unbound; with
    // the argument it is substituted and the shape is complete.
    let bare = shape_of(&env, &types, "Wrap").expect("Wrap resolves");
    assert!(!bare.complete, "an unbound type parameter is incomplete");
    assert!(
        bare.degraded.contains(&Degradation::TypeParameter),
        "an unbound type parameter is named: {:?}",
        bare.degraded
    );
    let bound = env
        .nominal(
            &types,
            &TypeReference {
                path: "Wrap".into(),
                args: vec![types.number()],
            },
        )
        .expect("Wrap<number> resolves");
    assert!(
        bound.is_complete(),
        "a bound type parameter is complete: {:?}",
        bound.degraded
    );
    assert_eq!(
        bound.member("value").map(|member| member.ty),
        Some(types.number()),
        "the argument is substituted into the member"
    );

    // A name no declaration introduces answers `None`, never a fabricated shape.
    assert!(
        shape_of(&env, &types, "NoSuchSdkName").is_none(),
        "an unknown name is not a shape"
    );
}

/// A member a complete named shape does not carry is `unknown`, not `error`:
/// the declaration is known in full and does not accuse the source of a
/// missing property (only an object literal is known that completely).
#[test]
fn a_missing_member_on_a_named_shape_stays_unknown() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    assert_eq!(
        display_of(&snapshot, fixture.file, "missingMember"),
        "unknown"
    );
}

/// The seam is what makes an SDK type continue: the kernel façade, which has no
/// nominal environment, answers `unknown` for the very same member access. The
/// success assertions above are therefore not vacuous.
#[test]
fn without_the_environment_the_same_member_access_stays_unknown() {
    let member = expr_type_at(PAGE_TEXT, at("bundleName", 0)).expect("the member access lowers");
    assert_eq!(
        member.display, "unknown",
        "the kernel façade has no nominal environment"
    );
    assert!(member.is_recovery, "an unknown answer is a recovery answer");

    // The value half is what types the ambient component call; without it the
    // call's callee is the unresolved-name recovery, so the call is `error`.
    let call = expr_type_at(PAGE_TEXT, at("textAttr", 0)).expect("the declarator lowers");
    assert_eq!(call.display, "error");
    assert!(call.is_recovery, "an error answer is a recovery answer");
}

/// The value half of the seam answers a named value, and the same name through
/// no environment answers `unknown` (the historical reading).
#[test]
fn the_value_half_types_an_imported_or_ambient_value_name() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    let env = env_of(&snapshot, fixture.file);
    let types = TyInterner::new();

    let text = env
        .value(&types, "Text")
        .expect("the ambient component value resolves");
    assert!(
        types.with_data(text, |data| matches!(
            data,
            arkts_lsp::analysis::ty::TyData::Function(_)
        )),
        "a component value is callable"
    );
    assert!(
        env.value(&types, "NoSuchValue").is_none(),
        "an unknown value is not a type"
    );
    // The fabrication this half must never commit: a declaration with no
    // modelled type is not answered by its own name.
    assert!(
        env.value(&types, "plain").is_none(),
        "an unannotated declaration is not its own type"
    );
    assert!(
        env.value(&types, "Missing").is_none(),
        "an import binding whose specifier resolves to no published file has no value"
    );
    // The façade agrees: the same unannotated binding is a recovery answer, so
    // hover shows no type line rather than `type: plain`.
    let plain =
        arkts_lsp::analysis::infer::expr_type_in_file(&snapshot, fixture.file, at("plain", 0))
            .expect("the declaration lowers");
    assert!(
        plain.is_recovery,
        "an unannotated declaration has no inferred type line: {}",
        plain.display
    );
}

// ------------------------------------------------------------------ cleanup

/// The whole chain is a pure read of frozen inputs: the preload published the
/// closure and the queries ask the provider for nothing.
#[test]
fn the_inference_chain_reads_no_provider() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    let _ = display_of(&snapshot, fixture.file, "itemValue");
    let _ = display_of(&snapshot, fixture.file, "attrChain");
    assert_eq!(
        snapshot.provider_reads(),
        0,
        "the SDK type chain must not read the provider"
    );
    assert_eq!(
        snapshot.file_id(&fixture.page),
        Some(fixture.file),
        "the fixture's interned page identity is stable"
    );
}

/// Declaration merging: two ambient `interface Merged` declarations in two files
/// merge, so a binding annotated `Merged` resolves members from both. The group
/// is what `ModuleGraph::resolve_ambient_group` answers, not one silent winner.
#[test]
fn merged_ambient_interfaces_expose_every_declaration_site() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    assert_eq!(display_of(&snapshot, fixture.file, "m"), "Merged");
    assert_eq!(
        display_of(&snapshot, fixture.file, "alpha"),
        "number",
        "the first file's member"
    );
    assert_eq!(
        display_of(&snapshot, fixture.file, "beta"),
        "string",
        "the second file's member, from the merged group"
    );
    assert_eq!(snapshot.provider_reads(), 0);
}

// ------------------------------------------------------- type alias expansion

/// The shared query's answer at the **call** expression whose whole text is
/// `call`: the inferred return type and the overload outcome word, read at the
/// call's closing paren so the query resolves the call and not one of its
/// operands.
fn call_answer(
    snapshot: &AnalysisSnapshot,
    file: arkts_lsp::base_db::FileId,
    call: &str,
) -> (String, &'static str) {
    call_answer_in(snapshot, file, PAGE_TEXT, call)
}

/// [`call_answer`] over any page text.
fn call_answer_in(
    snapshot: &AnalysisSnapshot,
    file: arkts_lsp::base_db::FileId,
    text: &str,
    call: &str,
) -> (String, &'static str) {
    let start = offset_of(text, call, 0);
    let offset = start + call.len() - 1;
    let at = arkts_lsp::analysis::infer::expr_type_in_file(
        snapshot,
        file,
        TextPosition::new(u32::try_from(offset).expect("offset fits in u32")),
    )
    .unwrap_or_else(|| panic!("`{call}` has a type"));
    (
        at.display,
        at.overloads
            .unwrap_or_else(|| panic!("`{call}` is a call of an overload group"))
            .outcome,
    )
}

/// The displayed type of the alias-declared member `member` of `AliasAttribute`,
/// read from the shape itself — so an expansion is observed on the type the
/// environment built, not only through a call that happened to succeed.
fn alias_member_display(env: &SdkTypeEnv<'_>, types: &TyInterner, member: &str) -> String {
    let shape = shape_of(env, types, "AliasAttribute").expect("AliasAttribute resolves");
    let member = shape
        .member(member)
        .unwrap_or_else(|| panic!("AliasAttribute declares `{member}`"));
    let ty = match member.overloads.first() {
        Some(signature) => signature
            .params
            .first()
            .map_or(member.ty, |parameter| parameter.ty),
        None => member.ty,
    };
    types.display(ty)
}

/// **A `type` alias expands to the type it aliases**, so a method
/// whose parameter is written `ResourceColor`/`Length`/`Chain`/... is checked
/// against the aliased type instead of against a name the relation has no
/// declaration for.
///
/// The three success shapes are the issue's own: `fontColor(0)`, `width(100)`
/// and `backgroundColor('#fff')` (the last one is the same alias on a second
/// member, which keeps the assertion about the *alias* rather than about one
/// member). The boundary shapes are a two-hop chain into a union, an alias of an
/// interface, of an array and of a function type.
#[test]
fn a_type_alias_parameter_expands_to_the_type_it_aliases() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();

    // Every alias declared beside its use accepts an argument its aliased type
    // admits, and the call answers its declared return type — selected, not
    // refused, and not the historical `unknown`.
    for (call, expected) in [
        ("alias.chain('x')", "AliasAttribute"),
        ("alias.iface(want)", "AliasAttribute"),
        ("alias.handler(valueHandler)", "AliasAttribute"),
    ] {
        assert_eq!(
            call_answer(&snapshot, fixture.file, call),
            (expected.to_string(), "selected"),
            "{call}: the alias expands and the argument is proven assignable"
        );
    }

    // The expanded type itself, as the nominal shape carries it: a two-hop
    // chain lands on a union, and the array/function/interface aliases land on
    // the shapes they name.
    let env = env_of(&snapshot, fixture.file);
    let types = TyInterner::new();
    assert_eq!(
        alias_member_display(&env, &types, "chain"),
        "number | string",
        "a two-hop alias chain expands to the union at its end"
    );
    assert_eq!(
        alias_member_display(&env, &types, "iface"),
        "Want",
        "an alias of an interface keeps the interface's own reference"
    );
    assert_eq!(
        alias_member_display(&env, &types, "numbers"),
        "number[]",
        "an alias of an array type is the array type"
    );
    assert_eq!(
        alias_member_display(&env, &types, "handler"),
        "(number) => void",
        "an alias of a function type is the function type"
    );
}

/// **An alias that cannot be expanded still fails closed**: the call answers
/// `unknown`, and the group says why instead of silently accepting the argument.
///
/// The six shapes are the ones a fail-open implementation would get wrong: an
/// argument outside the expanded union (`fontColor(true)` — the issue's own
/// counter-example), an argument no member of a plain alias accepts
/// (`textOnly(0)`, a definite `no-match`), a right-hand side the reader keeps
/// verbatim (`keyof Want`), a name no declaration introduces, a two-alias cycle
/// and `type A = A`.
#[test]
fn an_alias_that_cannot_expand_still_fails_closed() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    for (call, outcome) in [
        // `true` fits no member of `Color | number | string | Resource`: the
        // reference members stay undecided, so the relation refuses to claim
        // either verdict.
        ("alias.fontColor(true)", "unsupported-shape"),
        // A `string` alias against a number is a proven mismatch.
        ("alias.textOnly(0)", "no-match"),
        // `keyof Want` is an expression the surface reader keeps verbatim, so
        // the alias keeps its reference.
        ("alias.unreadable(0)", "unsupported-shape"),
        // No declaration introduces `NoSuchType`.
        ("alias.unknownName(0)", "unsupported-shape"),
        // `type CycleA = CycleB; type CycleB = CycleA`.
        ("alias.cyclic(0)", "unsupported-shape"),
        // `type SelfCycle = SelfCycle`.
        ("alias.selfCycle(0)", "unsupported-shape"),
        // A generic alias: substituting the reference's arguments into its
        // right-hand side is not this adapter's read, so it stays a reference.
        ("alias.generic(0)", "unsupported-shape"),
    ] {
        assert_eq!(
            call_answer(&snapshot, fixture.file, call),
            ("unknown".to_string(), outcome),
            "{call}: an unexpanded alias is `unknown`, never an accepted argument"
        );
    }
}

/// **A `type` alias declared in another file expands too** — the real SDK's
/// `ResourceColor` shape, which is written in `text.d.ts` and declared in
/// `units.d.ts`.
///
/// The page never spells `ResourceColor`, `Color` or `Resource`, so the preload
/// publishes `alias_units.d.ts` only if the bootstrap follows an alias's
/// right-hand side across files the way it already follows an `extends` base.
#[test]
fn a_type_alias_declared_in_another_file_expands_across_files() {
    let fixture = fixture();
    let snapshot = fixture.host.snapshot();
    // The issue's three properties: `fontColor` and `backgroundColor` take
    // `ResourceColor`, `width` takes `Length`; both aliases are declared in the
    // other file.
    for (call, expected) in [
        ("alias.fontColor(0)", "AliasAttribute"),
        ("alias.width(100)", "AliasAttribute"),
        ("alias.backgroundColor('#fff')", "AliasAttribute"),
    ] {
        assert_eq!(
            call_answer(&snapshot, fixture.file, call),
            (expected.to_string(), "selected"),
            "{call}: a cross-file alias expands exactly like a same-file one"
        );
    }

    // And the expansion is on the shape itself: the union `ResourceColor`
    // names, interned through the type core.
    let env = env_of(&snapshot, fixture.file);
    let types = TyInterner::new();
    assert_eq!(
        alias_member_display(&env, &types, "fontColor"),
        "number | string | Color | Resource",
        "the cross-file alias's union is interned as a union, in the type core's canonical order"
    );
    assert_eq!(
        alias_member_display(&env, &types, "width"),
        "number | string | Resource",
        "the second cross-file alias expands through the same lookup"
    );
}

// ------------------------------------------- SDK alias text scope

/// The fixture of: the same `Text`/`TextAttribute` shape the issue
/// writes, with the alias's declaration in `units.d.ts` and its use in
/// `text.d.ts` — so an alias name is read *out of SDK declaration text*, which
/// is the path whose scope this issue is about.
const SCOPE_ROOT: &str = "/scope/project";
const SCOPE_ETS: &str = "/scope/project/entry/src/main/ets";
const SCOPE_PAGE: &str = "/scope/project/entry/src/main/ets/Index.ets";
const SCOPE_SDK_ROOT: &str = "/scope/sdk";
const SCOPE_TEXT_DTS: &str = "/scope/sdk/openharmony/ets/component/text.d.ts";
const SCOPE_UNITS_DTS: &str = "/scope/sdk/openharmony/ets/component/units.d.ts";
const SCOPE_PALETTE_DTS: &str = "/scope/sdk/openharmony/ets/component/palette.d.ts";

/// The file that **writes** the alias names: `ResourceColor` and `Length` are
/// declared in `units.d.ts` (the real SDK's split), `SameName` is declared in
/// both files, and the `Hop` chain pins the alias depth bound.
const SCOPE_TEXT_DTS_TEXT: &str = "\
declare interface TextInterface {
  (content?: string): TextAttribute;
}
declare const Text: TextInterface;
declare class TextAttribute {
  fontColor(value: ResourceColor): TextAttribute;
  backgroundColor(value: ResourceColor): TextAttribute;
  width(value: Length): TextAttribute;
  sameName(value: SameName): TextAttribute;
  eight(value: Hop8): TextAttribute;
  nine(value: Hop9): TextAttribute;
  needsNumber(value: number): TextAttribute;
  chain(value: ChainedColor): TextAttribute;
}
declare type SameName = number;
declare type Hop1 = number;
declare type Hop2 = Hop1;
declare type Hop3 = Hop2;
declare type Hop4 = Hop3;
declare type Hop5 = Hop4;
declare type Hop6 = Hop5;
declare type Hop7 = Hop6;
declare type Hop8 = Hop7;
declare type Hop9 = Hop8;
";

/// The other SDK file of the fixture: the aliases `text.d.ts` writes, plus a
/// `SameName` of its own — two ambient files declaring one alias name, each
/// file's own declaration answering inside that file.
const SCOPE_UNITS_DTS_TEXT: &str = "\
declare enum Color { Red, Green }
declare interface Resource { id: number }
declare type ResourceColor = Color | number | string | Resource;
declare type Length = string | number | Resource;
declare type SameName = string;
declare type Foo = string;
declare type ChainedColor = Palette | number;
declare class UnitsAttribute {
  sameName(value: SameName): UnitsAttribute;
}
";

/// The third SDK file: the second hop of a **cross-file** alias chain
/// (`ChainedColor` in `units.d.ts` -> `Palette` here -> `Color` there), so the
/// scope has to follow the text from file to file, not just once.
const SCOPE_PALETTE_DTS_TEXT: &str = "\
declare type Palette = Color | Resource;
";

/// The page without a single local alias: every answer below is the SDK's, so
/// it pins the behavior the shadowed page must reproduce.
const SCOPE_PAGE_TEXT: &str = "\
const t = Text('x');
const units: UnitsAttribute = source;
const zero = t.fontColor(0);
const background = t.backgroundColor('#fff');
const width = t.width(100);
const sameNameNumber = t.sameName(0);
const sameNameString = units.sameName('x');
const eight = t.eight(0);
const nine = t.nine(0);
const chain = t.chain(0);
";

/// The page of the issue: it re-declares two SDK alias names. The page's own
/// references must keep resolving to these declarations; the SDK's declaration
/// text must not.
const SCOPE_SHADOWED_PAGE_TEXT: &str = "\
type ResourceColor = boolean;
type Length = number;
type Foo = number;

const t = Text('x');
const trueCase = t.fontColor(true);
const zeroCase = t.fontColor(0);
const backgroundCase = t.backgroundColor('#fff');
const wideCase = t.width('100%');
const pageColor: ResourceColor = source;
const pageFoo: Foo = source;
";

/// A page that re-declares the SDK alias names as **other kinds**: neither is
/// expandable, so a query-page-scoped read would refuse both arguments.
const SCOPE_KIND_PAGE_TEXT: &str = "\
interface ResourceColor { pageOnly: boolean }
class Length { pageOnly: boolean }

const t = Text('x');
const zeroCase = t.fontColor(0);
const wideCase = t.width('100%');
";

fn scope_fixture(page_text: &str) -> Fixture {
    fixture_over(
        project_at(SCOPE_ROOT, SCOPE_ETS),
        SCOPE_SDK_ROOT,
        SCOPE_PAGE,
        page_text,
        &[
            (SCOPE_TEXT_DTS, SCOPE_TEXT_DTS_TEXT),
            (SCOPE_UNITS_DTS, SCOPE_UNITS_DTS_TEXT),
            (SCOPE_PALETTE_DTS, SCOPE_PALETTE_DTS_TEXT),
        ],
    )
}

/// **A page declaration cannot replace an SDK alias inside SDK text** (issue
/// The page below declares `type ResourceColor = boolean` — the issue's
/// own reproduction — and `type Length = number`. `text.d.ts` writes both names
/// in `TextAttribute`'s parameters; that text means what `text.d.ts` means by
/// them, so `true` must not be accepted as a color and `'100%'` must not be
/// refused as a length.
///
/// Before the fix every answer here was the page's: `fontColor(true)` was
/// **accepted** (`TextAttribute`/`selected`) and the three valid arguments were
/// refused (`no-match`) — a fail-open on the issue's exact expression plus the
/// mirrored false rejection.
#[test]
fn a_page_alias_cannot_resolve_names_in_sdk_declaration_text() {
    let fixture = scope_fixture(SCOPE_SHADOWED_PAGE_TEXT);
    let snapshot = fixture.host.snapshot();
    for (call, expected) in [
        // The issue's own counter-example: `boolean` fits no member of
        // `Color | number | string | Resource`, so the relation refuses both
        // verdicts rather than accepting the argument.
        ("t.fontColor(true)", ("unknown", "unsupported-shape")),
        // And the arguments the SDK's own union admits stay accepted.
        ("t.fontColor(0)", ("TextAttribute", "selected")),
        ("t.backgroundColor('#fff')", ("TextAttribute", "selected")),
        ("t.width('100%')", ("TextAttribute", "selected")),
    ] {
        assert_eq!(
            call_answer_in(&snapshot, fixture.file, SCOPE_SHADOWED_PAGE_TEXT, call),
            (expected.0.to_string(), expected.1),
            "{call}: the SDK's declaration text resolves in the SDK file's scope"
        );
    }
    assert_eq!(
        display_of_in(
            &snapshot,
            fixture.file,
            SCOPE_SHADOWED_PAGE_TEXT,
            "trueCase"
        ),
        "unknown",
        "the accepted-argument failure is an unknown, never a fabricated type"
    );
}

/// A page name of a **different kind** cannot stand in for an SDK alias either:
/// `interface ResourceColor` and `class Length` are not expandable aliases, so a
/// query-page-scoped lookup would refuse every argument the SDK admits.
#[test]
fn a_page_declaration_of_another_kind_cannot_replace_an_sdk_alias() {
    let fixture = scope_fixture(SCOPE_KIND_PAGE_TEXT);
    let snapshot = fixture.host.snapshot();
    for call in ["t.fontColor(0)", "t.width('100%')"] {
        assert_eq!(
            call_answer_in(&snapshot, fixture.file, SCOPE_KIND_PAGE_TEXT, call),
            ("TextAttribute".to_string(), "selected"),
            "{call}: the SDK alias is expanded, not replaced by the page's other declaration"
        );
    }
}

/// **The page's own references keep resolving to the page's declarations**
/// The scope rule is "declaration text means
/// what its own file means", not "always the SDK": `SCOPE_SHADOWED_PAGE_TEXT`
/// declares `type Foo = number` and `type ResourceColor = boolean`, and the
/// environment reads the page's annotations in the **page's** scope — so
/// `pageFoo` is `number`, not the `string` the SDK declares for `Foo`, and
/// `pageColor` is `boolean`, not the SDK's `ResourceColor` union.
///
/// This is the regression the fix must not cause: closing the fail-open by
/// turning page shadowing off would change user code's correct TS behavior.
#[test]
fn a_page_declaration_still_shadows_for_the_pages_own_references() {
    let fixture = scope_fixture(SCOPE_SHADOWED_PAGE_TEXT);
    let snapshot = fixture.host.snapshot();
    let env = env_of_page(&snapshot, fixture.file, SCOPE_PAGE);
    let types = TyInterner::new();
    let display = |name: &str| {
        env.value(&types, name)
            .map(|ty| types.display(ty))
            .unwrap_or_else(|| panic!("the page declaration `{name}` has a type"))
    };
    assert_eq!(
        display("pageFoo"),
        "number",
        "the page's `type Foo = number` shadows the SDK's `type Foo = string` for the page's code"
    );
    assert_eq!(
        display("pageColor"),
        "boolean",
        "the page's `type ResourceColor = boolean` shadows the SDK's union for the page's code"
    );
    // The feature reading is the page's spelling, as before.
    assert_eq!(
        display_of_in(&snapshot, fixture.file, SCOPE_SHADOWED_PAGE_TEXT, "pageFoo"),
        "Foo",
        "the page's own annotation still names the page's declaration"
    );
}

/// **The unshadowed SDK keeps expanding**: the
/// cross-file aliases `ResourceColor` and `Length` are still published by the
/// alias closure and still intern as their unions, and a same-named alias in two
/// SDK files (`SameName`: `number` in `text.d.ts`, `string` in `units.d.ts`)
/// resolves per file instead of one ambient winner.
#[test]
fn sdk_declaration_text_keeps_expanding_in_its_own_scope() {
    let fixture = scope_fixture(SCOPE_PAGE_TEXT);
    let snapshot = fixture.host.snapshot();
    for (call, expected) in [
        ("t.fontColor(0)", "TextAttribute"),
        ("t.backgroundColor('#fff')", "TextAttribute"),
        ("t.width(100)", "TextAttribute"),
        // The second hop of the cross-file chain: `ChainedColor` -> `Palette`
        // (`palette.d.ts`) -> `Color`/`Resource` (`units.d.ts`).
        ("t.chain(0)", "TextAttribute"),
    ] {
        assert_eq!(
            call_answer_in(&snapshot, fixture.file, SCOPE_PAGE_TEXT, call),
            (expected.to_string(), "selected"),
            "{call}: the SDK alias expands"
        );
    }
    // Each file's own `SameName`: a query-page-scoped read answered one of these
    // with the other file's alias.
    assert_eq!(
        call_answer_in(&snapshot, fixture.file, SCOPE_PAGE_TEXT, "t.sameName(0)"),
        ("TextAttribute".to_string(), "selected"),
        "`text.d.ts`'s `SameName` is its own `number` alias"
    );
    assert_eq!(
        call_answer_in(
            &snapshot,
            fixture.file,
            SCOPE_PAGE_TEXT,
            "units.sameName('x')"
        ),
        ("UnitsAttribute".to_string(), "selected"),
        "`units.d.ts`'s `SameName` is its own `string` alias"
    );

    // The expansions themselves, on the nominal shape: the unions `units.d.ts`
    // declares and `text.d.ts` writes.
    let env = env_of_page(&snapshot, fixture.file, SCOPE_PAGE);
    let types = TyInterner::new();
    let shape = shape_of(&env, &types, "TextAttribute").expect("TextAttribute resolves");
    let parameter = |member: &str| {
        let member = shape
            .member(member)
            .unwrap_or_else(|| panic!("TextAttribute declares `{member}`"));
        let ty = member
            .overloads
            .first()
            .and_then(|signature| signature.params.first())
            .map_or(member.ty, |parameter| parameter.ty);
        types.display(ty)
    };
    assert_eq!(
        parameter("fontColor"),
        "number | string | Color | Resource",
        "the cross-file `ResourceColor` expands to its union"
    );
    assert_eq!(
        parameter("chain"),
        "number | Color | Resource",
        "a two-hop cross-file chain expands through both files"
    );
}

/// **The alias depth bound is pinned**: eight hops
/// expand, nine keep the reference and stay `unknown`. `Hop1 = number` and
/// `HopN = Hop(N-1)`, so `eight` walks eight aliases and `nine` walks nine —
/// one past [`SdkTypeEnv`](arkts_lsp::analysis::sdk_types::SdkTypeEnv)'s alias
/// bound.
#[test]
fn the_alias_depth_bound_is_pinned() {
    let fixture = scope_fixture(SCOPE_PAGE_TEXT);
    let snapshot = fixture.host.snapshot();
    assert_eq!(
        call_answer_in(&snapshot, fixture.file, SCOPE_PAGE_TEXT, "t.eight(0)"),
        ("TextAttribute".to_string(), "selected"),
        "eight hops is inside the bound and expands"
    );
    assert_eq!(
        call_answer_in(&snapshot, fixture.file, SCOPE_PAGE_TEXT, "t.nine(0)"),
        ("unknown".to_string(), "unsupported-shape"),
        "nine hops stops at the bound and keeps the fail-closed unknown"
    );
}
