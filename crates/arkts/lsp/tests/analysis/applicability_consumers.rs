//! Consumer-side API applicability over a hermetic SDK/project.
//!
//! # What this file pins
//!
//! * two projects over **one** SDK get different completion, resolve, hover,
//!   signature-help and diagnostic answers for the same source position;
//! * member, named-import and auto-import candidates all follow the same
//!   policy: a proved-unavailable API is excluded, a conditional one is kept
//!   with its since/device/atomic requirement;
//! * overloads are judged one by one in signature help;
//! * a partially supported multi-device module is conditional, never silently
//!   available;
//! * a recognised version guard and an in-scope `@SuppressWarnings` suppress
//!   the compatibility report, while an unguarded/wrong-form use still reports;
//! * missing product metadata and detached files produce no filtering and no
//!   definite error;
//! * a configuration switch changes the diagnostics result id and resolve
//!   re-reads the current context instead of reproducing the stamped one;
//! * the project-owned applicability cache is shared cold/warm within one
//!   snapshot and never crosses two contexts.
//!
//! # Fixture provenance
//!
//! The declaration shapes and requirement fields follow the pinned vendor
//! evidence recorded for (Huawei build-profile `apiCompatibilityCheck`,
//! `@since`/`@syscap`/`@atomicservice` in real `.d.ts` files, and the SDK
//! `device-define/*.json` SysCap mapping). The files are temporary fixtures
//! read through [`MemLoaderIo`]; this file makes no claim about a real IDE,
//! device or GUI session.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arkts_lsp::analysis::ModuleGraph;
use arkts_lsp::analysis::applicability::context_for_path;
use arkts_lsp::analysis::check::{
    CheckProfile, diagnostics as check_diagnostics, diagnostics_with_selection,
};
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::sdk_surface::{ApplicabilityContext, ApplicabilityVerdict, SdkSurface};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::{LoaderIo, MemLoaderIo};
use arkts_lsp::cancel::CancelToken;
use arkts_lsp::features::completion;
use arkts_lsp::features::definition;
use arkts_lsp::features::diagnostics;
use arkts_lsp::features::hover;
use arkts_lsp::features::signature_help;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{
    AppEffectiveContext, EffectiveProjectContext, ModuleEffectiveContext, ModuleModel,
    ProductEffectiveContext, ProductModel, ProjectModel,
};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri, uri_to_path};
use arkts_lsp_test_support::coords::position_of;
use hapx_project::config::SelectionRequest;

const ROOT: &str = "/consumer/project";
const ETS: &str = "/consumer/project/entry/src/main/ets";
const PAGE: &str = "/consumer/project/entry/src/main/ets/Index.ets";
const SDK_ROOT: &str = "/consumer/sdk";
const SDK_PKG: &str = "/consumer/sdk/sdk-pkg.json";
const SDK_DTS: &str = "/consumer/sdk/openharmony/ets/api/@ohos.app.d.ts";
const SDK_GLOBAL: &str = "/consumer/sdk/openharmony/ets/api/global/ambient.d.ts";
const PHONE_DEVICE: &str = "/consumer/sdk/openharmony/ets/api/device-define/phone.json";
const TABLET_DEVICE: &str = "/consumer/sdk/openharmony/ets/api/device-define/tablet.json";
const WATCH_DEVICE: &str = "/consumer/sdk/openharmony/ets/api/device-define/watch.json";
const USER_LIB: &str = "/consumer/project/entry/src/main/ets/user.ets";

fn completion_name(item: &lsp_types::CompletionItem) -> &str {
    item.filter_text.as_deref().unwrap_or(&item.label)
}

const SDK_PKG_TEXT: &str = "{\"meta\":{\"version\":\"1.0.0\"},\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}";

const SDK_DTS_TEXT: &str = "\
/**
 * @since 9
 * @syscap SystemCapability.Core
 */
export declare function core9(): void;
/**
 * @since 11
 * @syscap SystemCapability.Core
 */
export declare function core11(): void;
/**
 * @since 9
 * @syscap SystemCapability.PhoneOnly
 */
export declare function phoneOnly(): void;
export interface CallbackLocation {
  /**
   * @since 9
   * @syscap SystemCapability.PhoneOnly
   */
  latitude: number;
}
export interface CallbackAddress {
  /**
   * @since 9
   * @syscap SystemCapability.PhoneOnly
   */
  locality: string;
}
export declare function fetchLocation(): Promise<CallbackLocation>;
export declare function fetchAddresses(): Promise<CallbackAddress[]>;
export interface Profile {
  size: Size;
}
export interface Size {
  /**
   * @since 9
   * @syscap SystemCapability.PhoneOnly
   */
  height: number;
}
/**
 * @permission ohos.permission.CAMERA
 * @since 9
 * @syscap SystemCapability.Core
 */
export declare function permissionCamera(): void;
/**
 * @permission ohos.permission.READ_CALENDAR or ohos.permission.READ_WHOLE_CALENDAR
 * @since 9
 * @syscap SystemCapability.Core
 */
export declare function permissionChoice(): void;
/**
 * @permission ohos.permission.LOCATION and ohos.permission.APPROXIMATELY_LOCATION
 * @since 9
 * @syscap SystemCapability.Core
 */
export declare function permissionAll(): void;
/**
 * @permission ohos.permission.CAMERA
 * @since 9
 * @syscap SystemCapability.Core
 */
export declare function permissionEvent(type: 'camera'): void;
/**
 * @since 9
 * @syscap SystemCapability.Core
 */
export declare function permissionEvent(type: 'other'): void;
export declare class PermissionSurface {
  /**
   * @permission ohos.permission.READ_PASTEBOARD
   * @since 9
   * @syscap SystemCapability.Core
   */
  read(): void;
}
export declare class PermissionRequest {
  /**
   * @permission ohos.permission.READ_PASTEBOARD
   * @since 9
   * @syscap SystemCapability.Core
   */
  read(): void;
}
export declare class PermissionFactory {
  request(): PermissionRequest;
}
export declare class PermissionDevice {
  /**
   * @permission ohos.permission.READ_DEVICE_INFO
   * Reading this value requires the device-information permission.
   * @since 9
   * @syscap SystemCapability.Core
   */
  serial: string;
}
/**
 * @since 9
 * @syscap SystemCapability.Core
 */
export declare const permissionDevice: PermissionDevice;
/**
 * @since 9
 * @permission ohos.permission.MANAGE_LOCAL_ACCOUNTS [since 9 - 9]
 * @permission ohos.permission.MANAGE_LOCAL_ACCOUNTS or ohos.permission.GET_LOCAL_ACCOUNTS [since 10]
 * @syscap SystemCapability.Core
 */
export declare function versionedPermissionAccount(): void;
/**
 * @since 9
 * @deprecated since 18
 */
export declare function deprecatedCall(options: { value: string }): void;
/**
 * @since 9
 * @deprecated since 18
 */
export declare const deprecatedValue: string;
export declare class DeprecatedValues {
  /**
   * @since 9
   * @deprecated since 18
   */
  property: string;
}
export declare const deprecatedValues: DeprecatedValues;
/**
 * @since 9
 * @deprecated since 18
 */
export declare class DeprecatedType {}
/**
 * @since 9
 * @deprecated since 18
 */
export declare function deprecatedOverload(value: 'old'): void;
/**
 * @since 9
 */
export declare function deprecatedOverload(value: 'new'): void;
/**
 * @since 9
 * @syscap SystemCapability.Core
 */
export declare function permissionFactory(): PermissionFactory;
/**
 * @throws {BusinessError} 500 - service failure
 */
export declare function mayThrow(): void;
/**
 * @since 9
 * @atomicservice [since 11]
 * @syscap SystemCapability.Core
 */
export declare function atomic11(): void;
/**
 * @since 11
 * @syscap SystemCapability.Core
 */
export declare function overloaded(x: number): void;
/**
 * @since 9
 * @syscap SystemCapability.Core
 */
export declare function overloaded(x: string): void;
export declare class Surface {
  /**
   * @since 9
   * @syscap SystemCapability.Core
   */
  core9(): void;
  /**
   * @since 11
   * @syscap SystemCapability.Core
   */
  core11(): void;
}
/**
 * @since 11
 * @syscap SystemCapability.Core
 */
export declare function dual(): void;
/**
 * @since 10
 * @syscap SystemCapability.Core
 */
export declare function dual(): void;
export declare class Widget {
  /**
   * @since 11
   * @syscap SystemCapability.Core
   */
  run(value: number): void;
  /**
   * @since 9
   * @syscap SystemCapability.Core
   */
  run(value: string): void;
  handler: (value: number) => void;
}
export namespace Camera {
  export namespace SceneMode {
    /**
     * @since 9
     * @syscap SystemCapability.PhoneOnly
     */
    export const NORMAL_PHOTO: number;
    /**
     * @since 11
     * @syscap SystemCapability.PhoneOnly
     */
    export const NORMAL_PHOTO_NEW: number;
  }
}
";

const PHONE_TEXT: &str = "{\"SysCaps\":[\"SystemCapability.Core\",\"SystemCapability.PhoneOnly\"]}";
const TABLET_TEXT: &str = "{\"SysCaps\":[\"SystemCapability.Core\"]}";
const WATCH_TEXT: &str = "{\"SysCaps\":[]}";
const USER_TEXT: &str = "/** @since 12 */\nexport function userNew(): void {}\n\
     /** @deprecated since 12 */\nexport const userOld = 1;\n";

/// One project selection. The three SDK levels, device set, bundle type and
/// runtime OS are the dimensions the vendor build profile exposes.
#[derive(Clone)]
struct ProjectConfig {
    compile: Option<&'static str>,
    compatible: Option<&'static str>,
    target: Option<&'static str>,
    devices: &'static [&'static str],
    module_type: Option<&'static str>,
    request_permissions: Option<&'static [&'static str]>,
    bundle: Option<&'static str>,
    runtime: Option<&'static str>,
    compatibility: Option<&'static str>,
    digest: &'static str,
    products: bool,
}

impl ProjectConfig {
    fn a() -> ProjectConfig {
        ProjectConfig {
            compile: Some("5.0.0(12)"),
            compatible: Some("5.0.0(10)"),
            target: Some("5.0.0(11)"),
            devices: &["phone", "tablet"],
            module_type: Some("entry"),
            request_permissions: Some(&[]),
            bundle: Some("app"),
            runtime: Some("HarmonyOS"),
            compatibility: Some("warn"),
            digest: "consumer-config-a",
            products: true,
        }
    }

    fn c() -> ProjectConfig {
        ProjectConfig {
            compile: Some("5.0.0(23)"),
            compatible: Some("5.0.0(10)"),
            target: Some("5.0.0(11)"),
            devices: &["phone", "tablet"],
            module_type: Some("entry"),
            request_permissions: Some(&[]),
            bundle: Some("app"),
            runtime: Some("HarmonyOS"),
            compatibility: Some("warn"),
            digest: "consumer-config-c",
            products: true,
        }
    }

    fn atomic() -> ProjectConfig {
        ProjectConfig {
            compile: Some("5.0.0(12)"),
            compatible: Some("5.0.0(10)"),
            target: Some("5.0.0(11)"),
            devices: &["phone", "tablet"],
            module_type: Some("entry"),
            request_permissions: Some(&[]),
            bundle: Some("atomicService"),
            runtime: Some("HarmonyOS"),
            compatibility: Some("warn"),
            digest: "consumer-config-atomic",
            products: true,
        }
    }

    fn error() -> ProjectConfig {
        ProjectConfig {
            compatibility: Some("error"),
            digest: "consumer-config-error",
            ..ProjectConfig::a()
        }
    }

    fn b() -> ProjectConfig {
        ProjectConfig {
            compile: Some("5.0.0(10)"),
            compatible: Some("5.0.0(9)"),
            target: Some("5.0.0(9)"),
            devices: &["phone"],
            module_type: Some("entry"),
            request_permissions: Some(&[]),
            bundle: Some("app"),
            runtime: Some("HarmonyOS"),
            compatibility: Some("warn"),
            digest: "consumer-config-b",
            products: true,
        }
    }

    fn project(&self) -> Arc<ProjectModel> {
        let mut build_option = BTreeMap::new();
        if let Some(value) = self.compatibility {
            build_option.insert(
                "strictMode".to_owned(),
                format!("{{\"apiCompatibilityCheck\":\"{value}\"}}"),
            );
        }
        let product = ProductEffectiveContext {
            build_option,
            sdk: SdkVersions {
                compile: self.compile.map(str::to_owned),
                compatible: self.compatible.map(str::to_owned),
                target: self.target.map(str::to_owned),
            },
            bundle_type: self.bundle.map(str::to_owned),
            runtime_os: self.runtime.map(str::to_owned),
            compatible_stage: None,
            ark_ts_version: None,
        };
        let mut products = BTreeMap::new();
        if self.products {
            products.insert("default".to_owned(), product.clone());
        }
        let product_models = if self.products {
            vec![ProductModel {
                name: "default".to_owned(),
                modules: vec!["entry".to_owned()],
            }]
        } else {
            Vec::new()
        };
        let modules = vec![ModuleModel {
            name: "entry".to_owned(),
            root: PathBuf::from(ROOT).join("entry"),
            source_root: PathBuf::from(ETS),
            language: LanguageKind::ArkTs,
            dependencies: BTreeMap::new(),
            oh_modules_roots: Vec::new(),
            sdk: None,
        }];
        let mut module_contexts = BTreeMap::new();
        module_contexts.insert(
            "entry".to_owned(),
            ModuleEffectiveContext {
                device_types: self
                    .devices
                    .iter()
                    .map(|device| (*device).to_owned())
                    .collect(),
                module_type: self.module_type.map(str::to_owned),
                request_permissions: self.request_permissions.map(|permissions| {
                    permissions
                        .iter()
                        .map(|permission| (*permission).to_owned())
                        .collect()
                }),
                targets: [("default".to_owned(), None)].into_iter().collect(),
            },
        );
        Arc::new(ProjectModel {
            root: PathBuf::from(ROOT),
            workspace_uri: path_to_uri(Path::new(ROOT)),
            modules,
            products: product_models,
            effective: EffectiveProjectContext {
                modules: module_contexts,
                products,
                app: AppEffectiveContext::default(),
                build_modes: Vec::new(),
                language_mode_override: None,
            },
            sdk: product.sdk.clone(),
            issues: Vec::new(),
            config_digest: self.digest.to_owned(),
        })
    }
}

fn project_with_tablet_product(config: &ProjectConfig) -> Arc<ProjectModel> {
    let mut model = (*config.project()).clone();
    let mut build_option = BTreeMap::new();
    build_option.insert(
        "strictMode".to_owned(),
        "{\"apiCompatibilityCheck\":\"warn\"}".to_owned(),
    );
    model.effective.products.insert(
        "tablet".to_owned(),
        ProductEffectiveContext {
            build_option,
            sdk: SdkVersions {
                compile: Some("5.0.0(10)".to_owned()),
                compatible: Some("5.0.0(9)".to_owned()),
                target: Some("5.0.0(9)".to_owned()),
            },
            bundle_type: Some("app".to_owned()),
            runtime_os: Some("HarmonyOS".to_owned()),
            compatible_stage: None,
            ark_ts_version: None,
        },
    );
    model.products.push(ProductModel {
        name: "tablet".to_owned(),
        modules: Vec::new(),
    });
    Arc::new(model)
}

struct Sdk {
    io: Arc<MemLoaderIo>,
    sdk: Arc<SdkModel>,
}

fn sdk() -> Sdk {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(SDK_PKG, SDK_PKG_TEXT)
        .add_file(SDK_DTS, SDK_DTS_TEXT)
        .add_file(
            SDK_GLOBAL,
            "declare function ambientSdk(): AmbientResult;\n\
             interface AmbientResult {\n\
               /**\n\
                * @since 9\n\
                * @syscap SystemCapability.PhoneOnly\n\
                */\n\
               sdkOnly(): void;\n\
             }\n",
        )
        .add_file(PHONE_DEVICE, PHONE_TEXT)
        .add_file(TABLET_DEVICE, TABLET_TEXT)
        .add_file(WATCH_DEVICE, WATCH_TEXT);
    let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
    Sdk { io, sdk }
}

fn host(config: &ProjectConfig, sdk: &Sdk, page: &str) -> AnalysisHost {
    host_with_project(config.project(), sdk, page)
}

fn host_with_project(project: Arc<ProjectModel>, sdk: &Sdk, page: &str) -> AnalysisHost {
    sdk.io.add_file(PAGE, page);
    let io: Arc<dyn LoaderIo> = sdk.io.clone();
    let mut host = AnalysisHost::with_loader_io(project, Arc::clone(&sdk.sdk), io);
    let load = host.preload_project();
    assert!(
        load.report.failures.is_empty(),
        "the fixture preload reports no failure: {:?}",
        load.report.failures
    );
    host.open(Document::from_path(
        path_to_uri(Path::new(PAGE)),
        Path::new(PAGE),
        1,
        page,
    ));
    host
}

fn page_uri() -> String {
    path_to_uri(Path::new(PAGE))
}

fn page_diagnostics(
    snapshot: &AnalysisSnapshot,
) -> Vec<arkts_lsp::analysis::diagnostics::Diagnostic> {
    let uri = page_uri();
    let file_id = snapshot.file_id(&uri).expect("the page has a file id");
    check_diagnostics(snapshot, file_id, CheckProfile::Full)
}

fn codes_at(diagnostics: &[arkts_lsp::analysis::diagnostics::Diagnostic], start: u32) -> Vec<u32> {
    diagnostics
        .iter()
        .filter(|diagnostic| u32::from(diagnostic.range.start()) == start)
        .map(|diagnostic| diagnostic.code.number())
        .collect()
}

fn applicability_codes_at(
    diagnostics: &[arkts_lsp::analysis::diagnostics::Diagnostic],
    start: u32,
) -> Vec<u32> {
    codes_at(diagnostics, start)
        .into_iter()
        .filter(|code| (8001..=8004).contains(code) || *code == 28057)
        .collect()
}

#[test]
fn two_projects_over_one_sdk_get_different_completion_hover_and_diagnostics() {
    let sdk = sdk();
    let completion_page = "import { core } from '@ohos.app';\n";
    let use_page = "import { core11 } from '@ohos.app';\n\
                    export function run() {\n  core11();\n}\n";
    let a = host(&ProjectConfig::a(), &sdk, completion_page);
    let b = host(&ProjectConfig::b(), &sdk, completion_page);
    let uri = page_uri();
    let position = position_of(completion_page, "core", 0);
    let position = lsp_types::Position {
        line: position.line,
        character: position.character + "core".len() as u32,
    };

    let a_items = completion::completion(&a.snapshot(), &uri, position);
    let a_core11 = a_items
        .iter()
        .find(|item| label_head(&item.label) == "core11")
        .expect("config A (compatible 10) keeps the since-11 API as a conditional candidate");
    let a_detail = a_core11.detail.as_deref().unwrap_or_default();
    assert!(
        a_detail.contains("requires API 11"),
        "the conditional candidate says what it requires: {a_detail}"
    );

    let b_items = completion::completion(&b.snapshot(), &uri, position);
    assert!(
        !b_items
            .iter()
            .any(|item| label_head(&item.label) == "core11"),
        "config B (compile 10) excludes an API that does not exist in its SDK: {:?}",
        b_items.iter().map(|item| &item.label).collect::<Vec<_>>()
    );

    let a = host(&ProjectConfig::a(), &sdk, use_page);
    let b = host(&ProjectConfig::b(), &sdk, use_page);
    let offset = position_of(use_page, "core11();", 0);
    let a_hover = hover::hover(&a.snapshot(), &uri, offset).expect("hover answers");
    let a_text = match a_hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("the fixture uses markdown hover content: {other:?}"),
    };
    assert!(
        a_text.contains("API applicability"),
        "hover keeps the declaration and adds the context: {a_text}"
    );
    let b_hover = hover::hover(&b.snapshot(), &uri, offset).expect("hover answers");
    let b_text = match b_hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("the fixture uses markdown hover content: {other:?}"),
    };
    assert!(
        b_text.contains("not available") && b_text.contains("compileSdkVersion"),
        "config B explains the compile boundary: {b_text}"
    );
    // The declaration stays reachable even when the project cannot use it:
    // filtering is a completion policy, never a symbol-table deletion.
    let definition = definition::definition(&b.snapshot(), &uri, offset)
        .expect("definition still answers for an unavailable API");
    assert_eq!(
        uri_to_path(definition.uri.as_str()),
        Some(PathBuf::from(SDK_DTS)),
        "the real SDK declaration is the target: {:?}",
        definition.uri,
    );

    let a_diagnostics = page_diagnostics(&a.snapshot());
    let b_diagnostics = page_diagnostics(&b.snapshot());
    let use_start = u32::try_from(use_page.find("core11();").unwrap()).unwrap();
    // Both use sites (the import alias and the call callee) carry the rule.
    assert!(
        a_diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 8002),
        "config A reports the compatibility warning: {a_diagnostics:?}"
    );
    assert!(
        b_diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 8001),
        "config B reports the compile exclusion: {b_diagnostics:?}"
    );
    let compile_message = b_diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code.number() == 8001)
        .map(|diagnostic| diagnostic.message.clone())
        .expect("the compile exclusion is present");
    assert!(
        !compile_message.contains("compatibleSdkVersion"),
        "an 8001 message carries only the compile dimension: {compile_message}"
    );
    assert!(
        a_diagnostics.iter().any(|diagnostic| {
            diagnostic.range.start() == use_start.into() && diagnostic.code.number() == 8002
        }),
        "the warning anchors on the call's callee, not the whole file: {a_diagnostics:?}"
    );
    assert!(codes_at(&a_diagnostics, use_start).contains(&8002));
}

#[test]
fn module_member_auto_import_and_named_import_share_the_filter_policy() {
    let sdk = sdk();
    let member_page = "import { Surface } from '@ohos.app';\nlet surface: Surface;\nsurface.\n";
    let a = host(&ProjectConfig::a(), &sdk, member_page);
    let b = host(&ProjectConfig::b(), &sdk, member_page);
    let uri = page_uri();
    let position = position_of(member_page, "surface", 1);
    let position = lsp_types::Position {
        line: position.line,
        character: position.character + "surface.".len() as u32,
    };
    let a_items = completion::completion(&a.snapshot(), &uri, position);
    assert!(
        a_items.iter().any(|item| completion_name(item) == "core11"),
        "config A keeps the since-11 member: {:?}",
        a_items.iter().map(completion_name).collect::<Vec<_>>()
    );
    let b_items = completion::completion(&b.snapshot(), &uri, position);
    assert!(
        !b_items.iter().any(|item| completion_name(item) == "core11"),
        "config B excludes the member its compile SDK does not contain"
    );

    // Auto-import: the same name typed without an import clause.
    let auto_page = "import { core9 } from '@ohos.app';\nconst value = core11;\n";
    let a = host(&ProjectConfig::a(), &sdk, auto_page);
    let b = host(&ProjectConfig::b(), &sdk, auto_page);
    let position = position_of(auto_page, "core11", 0);
    let position = lsp_types::Position {
        line: position.line,
        character: position.character + "core11".len() as u32,
    };
    let a_items = completion::completion(&a.snapshot(), &uri, position);
    assert!(
        a_items.iter().any(|item| completion_name(item) == "core11"),
        "config A offers the auto-import: {:?}",
        a_items.iter().map(completion_name).collect::<Vec<_>>()
    );
    let b_items = completion::completion(&b.snapshot(), &uri, position);
    assert!(
        !b_items
            .iter()
            .any(|item| label_head(&item.label) == "core11"),
        "config B does not offer an auto-import its SDK cannot compile"
    );
}

#[test]
fn signature_help_marks_overloads_individually() {
    let sdk = sdk();
    let page = "import { overloaded } from '@ohos.app';\noverloaded(1);\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let uri = page_uri();
    let position = position_of(page, "overloaded(1)", 0);
    let position = lsp_types::Position {
        line: position.line,
        character: position.character + "overloaded(".len() as u32,
    };
    let help = signature_help::signature_help(&a.snapshot(), &uri, position)
        .expect("signature help answers for the SDK group");
    assert_eq!(
        help.signatures.len(),
        2,
        "both declared overloads are present"
    );
    let first = help.signatures[0]
        .documentation
        .as_ref()
        .map(|documentation| match documentation {
            lsp_types::Documentation::String(text) => text.clone(),
            lsp_types::Documentation::MarkupContent(content) => content.value.clone(),
        })
        .unwrap_or_default();
    let second = help.signatures[1]
        .documentation
        .as_ref()
        .map(|documentation| match documentation {
            lsp_types::Documentation::String(text) => text.clone(),
            lsp_types::Documentation::MarkupContent(content) => content.value.clone(),
        })
        .unwrap_or_default();
    assert!(
        first.contains("Conditionally available"),
        "the since-11 overload is conditional in config A: {first}"
    );
    assert!(
        second.is_empty(),
        "the since-9 overload is not marked: {second}"
    );
    assert_ne!(
        help.active_signature,
        Some(1),
        "the usable overload stays active"
    );
}

#[test]
fn a_partially_supported_device_set_is_conditional_not_available() {
    let sdk = sdk();
    let page = "import { phoneOnly } from '@ohos.app';\nexport function run() { phoneOnly(); }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let uri = page_uri();
    let snapshot = a.snapshot();
    let file_id = snapshot.file_id(&uri).unwrap();
    let graph = ModuleGraph::new(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = graph
        .load(Path::new(SDK_DTS))
        .expect("the SDK declaration module loads");
    let declaration = surface
        .resolve_name_in(&module, "phoneOnly")
        .expect("phoneOnly resolves");
    let context = ApplicabilityContext::from_project(
        &snapshot.project,
        &snapshot.sdk,
        "entry",
        &SelectionRequest::default(),
    );
    let answer = surface.decl_applicability(&declaration, &context, &Default::default());
    assert_eq!(
        answer.verdict,
        ApplicabilityVerdict::Conditional,
        "phone+tablet with a phone-only SysCap is conditional"
    );
    let diagnostics = check_diagnostics(&snapshot, file_id, CheckProfile::Full);
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.code.number() == 8003
                && diagnostic.severity == arkts_lsp::analysis::diagnostics::Severity::Warning
        }),
        "the use site gets the device warning: {diagnostics:?}"
    );
}

#[test]
fn promise_callbacks_keep_sdk_syscap_member_identity() {
    let sdk = sdk();
    let page = "import * as geo from '@ohos.app';\n\
                export function run() {\n\
                  geo.fetchLocation().then((result) => { return result?.latitude; });\n\
                  geo.fetchAddresses().then((data) => { return data[0].locality; });\n\
                }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let diagnostics = page_diagnostics(&snapshot);
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 28057),
        "an applicable 8003 leaves no 28057 duplicate: {diagnostics:?}"
    );
    assert_eq!(
        diagnostics
            .iter()
            .filter(|diagnostic| diagnostic.code.number() == 8003)
            .count(),
        2,
        "{diagnostics:?}"
    );
    assert_eq!(
        applicability_codes_at(
            &diagnostics,
            u32::try_from(page.find("latitude").unwrap()).unwrap()
        ),
        vec![8003]
    );
    assert_eq!(
        applicability_codes_at(
            &diagnostics,
            u32::try_from(page.find("locality").unwrap()).unwrap()
        ),
        vec![8003]
    );
}

#[test]
fn nested_members_resolve_unqualified_types_in_their_declaring_sdk_module() {
    let sdk = sdk();
    let page = "import * as sdk from '@ohos.app';\n\
                interface Size { height: number }\n\
                export function run(profiles: sdk.Profile[]) {\n\
                  profiles.find((profile: sdk.Profile) => profile.size.height === 1);\n\
                }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let diagnostics = page_diagnostics(&snapshot);
    let member = u32::try_from(page.rfind("height").unwrap()).unwrap();
    assert!(
        codes_at(&diagnostics, member).contains(&8003),
        "the SDK Size must not be replaced by the ambient Size: {diagnostics:?}"
    );
}

#[test]
fn a_known_and_an_unknown_device_do_not_form_a_partial_syscap_result() {
    let sdk = sdk();
    let page = "import * as geo from '@ohos.app';\n\
                export function run() {\n\
                  geo.fetchLocation().then((result) => { return result.latitude; });\n\
                }\n";
    let mut config = ProjectConfig::a();
    config.devices = &["phone", "car"];
    let a = host(&config, &sdk, page);
    let snapshot = a.snapshot();
    let diagnostics = page_diagnostics(&snapshot);
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| matches!(diagnostic.code.number(), 8003 | 28057)),
        "an undeclared selected device keeps the aggregate unknown: {diagnostics:?}"
    );
}

#[test]
fn a_local_binding_that_shadows_an_import_is_not_scanned_as_that_module() {
    let sdk = sdk();
    let page = "import * as geo from '@ohos.app';\n\
                interface LocalLocation { latitude: number }\n\
                interface LocalGeo { fetchLocation(): Promise<LocalLocation> }\n\
                export function run(geo: LocalGeo) {\n\
                  geo.fetchLocation().then((result) => { return result.latitude; });\n\
                }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let diagnostics = page_diagnostics(&snapshot);
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| matches!(diagnostic.code.number(), 8003 | 28057)),
        "the parameter shadows the module binding: {diagnostics:?}"
    );
}

#[test]
fn an_unshadowed_module_receiver_keeps_its_projected_sdk_member() {
    let sdk = sdk();
    let page = "import { CallbackLocation } from '@ohos.app';\n\
                let moduleLocation: CallbackLocation;\n\
                export function run() { return moduleLocation.latitude; }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let diagnostics = page_diagnostics(&snapshot);
    let member = u32::try_from(page.find("latitude;").unwrap()).unwrap();
    assert!(
        codes_at(&diagnostics, member).contains(&8003),
        "scope checking must not suppress an unambiguous local: {diagnostics:?}"
    );
}

#[test]
fn a_local_value_that_shadows_an_ambient_sdk_name_stays_local() {
    let sdk = sdk();
    let page = "interface LocalAmbient { own: number }\n\
                let ambientSdk: LocalAmbient;\n\
                export function run() { ambientSdk.sdkOnly(); }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let diagnostics = page_diagnostics(&snapshot);
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| matches!(diagnostic.code.number(), 8003 | 28057)),
        "a local binder hides the ambient name from SDK projection: {diagnostics:?}"
    );
}

#[test]
fn sdk_permission_requirements_report_missing_entry_module_grants() {
    let sdk = sdk();
    let page = "import { PermissionSurface, permissionAll, permissionCamera, permissionChoice } from '@ohos.app';\n\
                let surface: PermissionSurface;\n\
                export function run() {\n\
                  permissionCamera();\n\
                  permissionChoice();\n\
                  permissionAll();\n\
                  surface.read();\n\
                }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let diagnostics = page_diagnostics(&snapshot);
    let permission = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.number() == 28079)
        .collect::<Vec<_>>();
    assert_eq!(permission.len(), 4, "{diagnostics:?}");
    let expected = [
        (
            "permissionCamera();",
            "To use this API, you need to apply for the permissions: ohos.permission.CAMERA",
        ),
        (
            "permissionChoice();",
            "To use this API, you need to apply for the permissions: ohos.permission.READ_CALENDAR or ohos.permission.READ_WHOLE_CALENDAR",
        ),
        (
            "permissionAll();",
            "To use this API, you need to apply for the permissions: ohos.permission.LOCATION and ohos.permission.APPROXIMATELY_LOCATION",
        ),
        (
            "read();",
            "To use this API, you need to apply for the permissions: ohos.permission.READ_PASTEBOARD",
        ),
    ];
    for (needle, message) in expected {
        let start = u32::try_from(page.find(needle).unwrap()).unwrap();
        assert!(
            permission.iter().any(|diagnostic| {
                u32::from(diagnostic.range.start()) == start && diagnostic.message == message
            }),
            "{needle} has the exact reference message: {diagnostics:?}"
        );
    }
}

#[test]
fn permission_alternatives_and_conjunctions_use_the_entry_grant_set() {
    let sdk = sdk();
    let choice_page = "import { permissionChoice } from '@ohos.app';\nexport function run() { permissionChoice(); }\n";
    let choice = ProjectConfig {
        request_permissions: Some(&["ohos.permission.READ_WHOLE_CALENDAR"]),
        ..ProjectConfig::a()
    };
    let choice_host = host(&choice, &sdk, choice_page);
    assert!(
        !page_diagnostics(&choice_host.snapshot())
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 28079),
        "either calendar permission satisfies the reference alternative"
    );

    let all_page =
        "import { permissionAll } from '@ohos.app';\nexport function run() { permissionAll(); }\n";
    let partial = ProjectConfig {
        request_permissions: Some(&["ohos.permission.LOCATION"]),
        ..ProjectConfig::a()
    };
    let partial_host = host(&partial, &sdk, all_page);
    assert!(
        page_diagnostics(&partial_host.snapshot())
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 28079),
        "both sides of the conjunction are required"
    );
    let complete = ProjectConfig {
        request_permissions: Some(&[
            "ohos.permission.LOCATION",
            "ohos.permission.APPROXIMATELY_LOCATION",
        ]),
        ..ProjectConfig::a()
    };
    let complete_host = host(&complete, &sdk, all_page);
    assert!(
        !page_diagnostics(&complete_host.snapshot())
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 28079),
        "both conjunction terms satisfy the requirement"
    );
}

#[test]
fn permission_overloads_are_selected_by_the_literal_argument() {
    let sdk = sdk();
    let page = "import { permissionEvent } from '@ohos.app';\n\
                export function run() {\n\
                  permissionEvent('camera');\n\
                  permissionEvent('other');\n\
                }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let diagnostics = page_diagnostics(&a.snapshot());
    let permissions = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.number() == 28079)
        .collect::<Vec<_>>();
    assert_eq!(
        permissions.len(),
        1,
        "only the selected literal overload requires a permission: {diagnostics:?}"
    );
    let camera = u32::try_from(page.find("permissionEvent('camera')").unwrap()).unwrap();
    assert_eq!(u32::from(permissions[0].range.start()), camera);
    assert_eq!(
        permissions[0].message,
        "To use this API, you need to apply for the permissions: ohos.permission.CAMERA"
    );
}

#[test]
fn permission_properties_report_at_the_member_name() {
    let sdk = sdk();
    let page = "import { permissionDevice } from '@ohos.app';\n\
                export const serial = permissionDevice.serial;\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let diagnostics = page_diagnostics(&a.snapshot());
    let permissions = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.number() == 28079)
        .collect::<Vec<_>>();
    assert_eq!(permissions.len(), 1, "{diagnostics:?}");
    let serial = u32::try_from(page.rfind("serial;").unwrap()).unwrap();
    assert_eq!(u32::from(permissions[0].range.start()), serial);
    assert_eq!(
        permissions[0].message,
        "To use this API, you need to apply for the permissions: ohos.permission.READ_DEVICE_INFO",
        "continuation prose belongs to documentation, not the permission expression"
    );
}

#[test]
fn permission_requirements_follow_the_compile_level() {
    let sdk = sdk();
    let page = "import { versionedPermissionAccount } from '@ohos.app';\n\
                export function run() { versionedPermissionAccount(); }\n";

    let compile9 = ProjectConfig {
        compile: Some("5.0.0(9)"),
        compatible: Some("5.0.0(9)"),
        request_permissions: Some(&["ohos.permission.GET_LOCAL_ACCOUNTS"]),
        ..ProjectConfig::a()
    };
    let old_host = host(&compile9, &sdk, page);
    let old = page_diagnostics(&old_host.snapshot());
    assert!(
        old.iter().any(|diagnostic| {
            diagnostic.code.number() == 28079
                && diagnostic
                    .message
                    .contains("ohos.permission.MANAGE_LOCAL_ACCOUNTS")
        }),
        "GET_LOCAL_ACCOUNTS cannot satisfy the API 9 requirement: {old:?}"
    );

    let compile10 = ProjectConfig {
        compile: Some("5.0.0(10)"),
        compatible: Some("5.0.0(10)"),
        request_permissions: Some(&["ohos.permission.GET_LOCAL_ACCOUNTS"]),
        ..ProjectConfig::a()
    };
    let new_host = host(&compile10, &sdk, page);
    let new = page_diagnostics(&new_host.snapshot());
    assert!(
        !new.iter()
            .any(|diagnostic| diagnostic.code.number() == 28079),
        "the active API 10 alternative satisfies the requirement: {new:?}"
    );
}

#[test]
fn deprecated_sdk_calls_and_reads_report_once_at_the_use_site() {
    let sdk = sdk();
    let page = "import { deprecatedCall, deprecatedValue, deprecatedOverload } from '@ohos.app';\n\
                export function run() {\n\
                  deprecatedCall({ value: 'x' });\n\
                  const value = deprecatedValue;\n\
                  deprecatedOverload('old');\n\
                  deprecatedOverload('new');\n\
                }\n";
    let config = ProjectConfig {
        compile: Some("5.0.0(22)"),
        compatible: Some("5.0.0(22)"),
        target: Some("5.0.0(22)"),
        ..ProjectConfig::a()
    };
    let a = host(&config, &sdk, page);
    let diagnostics = page_diagnostics(&a.snapshot());
    let deprecated = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.number() == 6387)
        .collect::<Vec<_>>();
    assert_eq!(deprecated.len(), 3, "{diagnostics:?}");
    assert_eq!(
        deprecated[0].severity,
        arkts_lsp::analysis::diagnostics::Severity::Information
    );
    assert_eq!(
        deprecated[0].message,
        "The signature '(options: { value: string }): void' of 'deprecatedCall' is deprecated."
    );
    let hover = hover::hover(
        &a.snapshot(),
        &path_to_uri(Path::new(PAGE)),
        position_of(page, "deprecatedCall({", 0),
    )
    .expect("the deprecated SDK use has hover");
    let markdown = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("expected markdown hover: {other:?}"),
    };
    assert!(
        markdown.contains("@deprecated since 18"),
        "diagnostic and hover read the same deprecated annotation: {markdown}"
    );

    for needle in [
        "deprecatedCall",
        "deprecatedValue",
        "deprecatedOverload('old')",
    ] {
        let offset = u32::try_from(page.rfind(needle).unwrap()).unwrap();
        assert!(
            deprecated
                .iter()
                .any(|diagnostic| u32::from(diagnostic.range.start()) == offset),
            "{needle}: {deprecated:?}"
        );
    }
    let new = u32::try_from(page.find("deprecatedOverload('new')").unwrap()).unwrap();
    assert!(
        !deprecated
            .iter()
            .any(|diagnostic| u32::from(diagnostic.range.start()) == new),
        "an undeprecated overload stays silent"
    );

    let before = ProjectConfig {
        compile: Some("5.0.0(12)"),
        compatible: Some("5.0.0(12)"),
        target: Some("5.0.0(12)"),
        ..ProjectConfig::a()
    };
    let before_host = host(&before, &sdk, page);
    assert!(
        !page_diagnostics(&before_host.snapshot())
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 6387),
        "a use below the declaration's deprecation level stays silent"
    );
}

#[test]
fn deprecated_sdk_calls_cover_recovered_arkui_callbacks() {
    let sdk = sdk();
    let page = "import { deprecatedCall, deprecatedValue, deprecatedValues } from '@ohos.app';\n\
                @Component\n\
                struct DeprecatedPage {\n\
                  build() {\n\
                    Button('x').onClick(() => {\n\
                      deprecatedCall({ value: 'x' });\n\
                      const value = deprecatedValue;\n\
                      const property = deprecatedValues.property;\n\
                      return value + property;\n\
                    });\n\
                  }\n\
                }\n";
    let config = ProjectConfig {
        compile: Some("5.0.0(22)"),
        compatible: Some("5.0.0(22)"),
        target: Some("5.0.0(22)"),
        ..ProjectConfig::a()
    };
    let a = host(&config, &sdk, page);
    let diagnostics = page_diagnostics(&a.snapshot());
    let deprecated = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.number() == 6387)
        .collect::<Vec<_>>();
    assert_eq!(deprecated.len(), 3, "{diagnostics:?}");
    assert_eq!(
        deprecated[0].message,
        "The signature '(options: { value: string }): void' of 'deprecatedCall' is deprecated."
    );
}

#[test]
fn deprecated_sdk_types_in_type_positions_stay_silent() {
    let sdk = sdk();
    let page = "import { DeprecatedType } from '@ohos.app';\n\
                import * as sdk from '@ohos.app';\n\
                let value: DeprecatedType;\n\
                let qualified: sdk.DeprecatedType;\n\
                export type Alias = DeprecatedType;\n\
                export type QualifiedAlias = sdk.DeprecatedType;\n";
    let config = ProjectConfig {
        compile: Some("5.0.0(22)"),
        compatible: Some("5.0.0(22)"),
        target: Some("5.0.0(22)"),
        ..ProjectConfig::a()
    };
    let a = host(&config, &sdk, page);
    let diagnostics = page_diagnostics(&a.snapshot());
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 6387),
        "type-only references are not value deprecation uses: {diagnostics:?}"
    );
}

#[test]
fn permission_calls_cover_recovered_callbacks_construction_chains_and_this_fields() {
    let sdk = sdk();
    let page = "import { PermissionRequest, permissionFactory } from '@ohos.app';\n\
                @Component\n\
                struct PermissionPage {\n\
                  request?: PermissionRequest;\n\
                  build() {\n\
                    Button('x').onClick(() => {\n\
                      let made = new PermissionRequest();\n\
                      made.read();\n\
                      permissionFactory().request().read();\n\
                      this.request?.read();\n\
                    });\n\
                  }\n\
                }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let diagnostics = page_diagnostics(&a.snapshot());
    let permissions = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.number() == 28079)
        .collect::<Vec<_>>();
    assert_eq!(
        permissions.len(),
        3,
        "each recovered callback shape reports once: {diagnostics:?}"
    );
    assert!(
        permissions.iter().all(|diagnostic| {
            diagnostic.message
                == "To use this API, you need to apply for the permissions: ohos.permission.READ_PASTEBOARD"
        }),
        "{permissions:?}"
    );
}

#[test]
fn an_unreadable_permission_manifest_fails_closed() {
    let sdk = sdk();
    let page = "import { permissionCamera } from '@ohos.app';\nexport function run() { permissionCamera(); }\n";
    let config = ProjectConfig {
        request_permissions: None,
        ..ProjectConfig::a()
    };
    let a = host(&config, &sdk, page);
    assert!(
        !page_diagnostics(&a.snapshot())
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 28079),
        "an unknown grant set makes no definite permission claim"
    );
}

#[test]
fn promise_and_typed_callback_member_uses_respect_nested_shadowing() {
    let sdk = sdk();
    let page = "import * as geo from '@ohos.app';\n\
                import { CallbackLocation } from '@ohos.app';\n\
                export function run() {\n\
                  geo.fetchLocation().then((result) => {\n\
                    const outer = result.latitude;\n\
                    { const result = { latitude: 1 }; return result.latitude; }\n\
                  });\n\
                }\n\
                export const callback = (location: CallbackLocation) => {\n\
                  const outer = location.latitude;\n\
                  { const location = { latitude: 1 }; return location.latitude; }\n\
                };\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let diagnostics = page_diagnostics(&snapshot);
    let syscap = diagnostics
        .iter()
        .filter(|diagnostic| diagnostic.code.number() == 8003)
        .collect::<Vec<_>>();
    assert_eq!(
        syscap.len(),
        2,
        "only the two unshadowed callback members report: {diagnostics:?}"
    );
    assert!(
        !syscap.iter().any(|diagnostic| {
            let start = usize::from(diagnostic.range.start());
            page[start..].starts_with("latitude: 1")
        }),
        "the nested object-literal members stay silent: {diagnostics:?}"
    );
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 28057),
        "callback fallbacks do not duplicate their 8003 selections: {diagnostics:?}"
    );
}

#[test]
fn namespace_chains_report_only_the_syscap_leaf_and_prefer_compile_codes() {
    let sdk = sdk();
    let page = "import * as camera from '@ohos.app';\n\
                export function run() {\n\
                  const partial = camera.Camera.SceneMode.NORMAL_PHOTO;\n\
                  const excluded = camera.Camera.SceneMode.NORMAL_PHOTO_NEW;\n\
                }\n";
    let config = ProjectConfig {
        compile: Some("5.0.0(10)"),
        compatible: Some("5.0.0(9)"),
        target: Some("5.0.0(9)"),
        devices: &["phone", "tablet"],
        ..ProjectConfig::a()
    };
    let a = host(&config, &sdk, page);
    let snapshot = a.snapshot();
    let diagnostics = page_diagnostics(&snapshot);
    let normal = u32::try_from(page.find("NORMAL_PHOTO;").unwrap()).unwrap();
    let newer = u32::try_from(page.find("NORMAL_PHOTO_NEW;").unwrap()).unwrap();
    assert!(
        codes_at(&diagnostics, normal).contains(&8003),
        "the supported but partial leaf reports the device rule: {diagnostics:?}"
    );
    assert!(
        !diagnostics.iter().any(|diagnostic| {
            u32::from(diagnostic.range.start()) == normal && diagnostic.code.number() != 8003
        }),
        "the qualifier chain does not add another rule at the same leaf: {diagnostics:?}"
    );
    assert!(
        codes_at(&diagnostics, newer).contains(&8001),
        "the compile exclusion outranks the device warning: {diagnostics:?}"
    );
    assert!(
        !codes_at(&diagnostics, newer).contains(&8003),
        "one leaf never reports both 8001 and 8003: {diagnostics:?}"
    );
}

#[test]
fn struct_body_gate_accepts_legal_trivia_after_the_struct_keyword() {
    let sdk = sdk();
    let page = "import { mayThrow } from '@ohos.app';\n\
                @Entry\n\
                @Component\n\
                struct\n\
                /** documentation is trivia here */\n\
                Page {\n\
                  build() { mayThrow(); }\n\
                }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let diagnostics = page_diagnostics(&snapshot);
    assert!(
        diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 8005),
        "struct methods retain SDK-exception checking: {diagnostics:?}"
    );
}

#[test]
fn phone_without_a_reference_profile_stays_unknown() {
    let sdk = sdk();
    let page = "import { phoneOnly } from '@ohos.app';\nexport function run() { phoneOnly(); }\n";
    let mut config = ProjectConfig::a();
    config.devices = &["phone"];
    let a = host(&config, &sdk, page);
    let snapshot = a.snapshot();
    let diagnostics = page_diagnostics(&snapshot);
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 28057),
        "a missing OpenHarmony phone/default profile must not borrow HMS evidence: {diagnostics:?}"
    );
}

#[test]
fn a_guard_and_a_suppression_remove_the_compatibility_report() {
    let sdk = sdk();
    let page = "import { core11 } from '@ohos.app';\n\
                export function guarded() {\n\
                  if (deviceInfo.sdkApiVersion >= 11) {\n\
                    core11();\n\
                  }\n\
                }\n\
                @SuppressWarnings(\"COMPATIBILITY\")\n\
                export function suppressed() {\n\
                  core11();\n\
                }\n\
                export function bare() { core11(); }\n";
    let a = host(&ProjectConfig::c(), &sdk, page);
    let snapshot = a.snapshot();
    let diagnostics = page_diagnostics(&snapshot);
    // The three call sites: guarded, suppressed, bare. The first two must not
    // produce 8002; the bare one must.
    let call_starts: Vec<u32> = page
        .match_indices("core11();")
        .map(|(offset, _)| u32::try_from(offset).unwrap())
        .collect();
    assert_eq!(call_starts.len(), 3, "three call sites");
    let guarded = call_starts[0];
    let suppressed = call_starts[1];
    let bare = call_starts[2];
    assert!(
        !codes_at(&diagnostics, guarded).contains(&8002),
        "the then-branch guard suppresses the compatibility report"
    );
    assert!(
        !codes_at(&diagnostics, suppressed).contains(&8002),
        "the in-scope @SuppressWarnings suppresses the report"
    );
    assert!(
        codes_at(&diagnostics, bare).contains(&8002),
        "an unguarded use still reports: {:?}",
        codes_at(&diagnostics, bare)
    );
}

#[test]
fn missing_metadata_and_detached_files_make_no_definite_claim() {
    let sdk = sdk();
    let mut no_products = ProjectConfig::a();
    no_products.products = false;
    let page = "import { core } from '@ohos.app';\nexport function run() { core11(); }\n";
    let a = host(&no_products, &sdk, page);
    let snapshot = a.snapshot();
    let uri = page_uri();
    let position = position_of(page, "core", 0);
    let position = lsp_types::Position {
        line: position.line,
        character: position.character + "core".len() as u32,
    };
    let items = completion::completion(&snapshot, &uri, position);
    assert!(
        items.iter().any(|item| label_head(&item.label) == "core11"),
        "without product facts the candidate is not excluded"
    );
    assert!(
        !page_diagnostics(&snapshot)
            .iter()
            .any(|diagnostic| (8001..=8004).contains(&diagnostic.code.number())),
        "and no definite applicability error is invented"
    );
    let hover_page = "import { core11 } from '@ohos.app';\nexport function run() { core11(); }\n";
    let hover_host = host(&no_products, &sdk, hover_page);
    let hover = hover::hover(
        &hover_host.snapshot(),
        &uri,
        position_of(hover_page, "core11();", 0),
    )
    .expect("hover");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("markdown: {other:?}"),
    };
    assert!(
        !text.contains("API applicability"),
        "a context that cannot decide stays silent: {text}"
    );
}

#[test]
fn a_configuration_switch_moves_the_diagnostic_identity_and_resolve_context() {
    let sdk = sdk();
    let page = "import { core } from '@ohos.app';\nexport function run() { core11(); }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let b = host(&ProjectConfig::b(), &sdk, page);
    let uri = page_uri();
    let a_snapshot = a.snapshot();
    let b_snapshot = b.snapshot();
    assert_ne!(
        diagnostics::result_id_for(&a_snapshot, &uri),
        diagnostics::result_id_for(&b_snapshot, &uri),
        "the same text under two selections does not share a result id"
    );

    let position = position_of(page, "core11", 0);
    let position = lsp_types::Position {
        line: position.line,
        character: position.character + "core11".len() as u32,
    };
    let item = completion::completion(&a_snapshot, &uri, position)
        .into_iter()
        .find(|item| label_head(&item.label) == "core11")
        .expect("config A offers core11");
    let initial_detail = item.detail.clone();
    let resolved_a = completion::resolve(&a_snapshot, item.clone());
    let resolved_b = completion::resolve(&b_snapshot, item);
    assert_eq!(
        resolved_a.detail, initial_detail,
        "resolve in the item's own context answers the same verdict as completion"
    );
    let text_a = resolved_a.detail.unwrap_or_default();
    let text_b = resolved_b.detail.unwrap_or_default();
    assert!(
        text_a.contains("requires API 11"),
        "resolve re-derives the current conditional note: {text_a}"
    );
    assert!(
        text_b.contains("not available in the current configuration"),
        "a stale envelope does not reproduce the old context: {text_b}"
    );
}

#[test]
fn cold_and_warm_cache_are_shared_within_one_context_and_isolated_across_two() {
    let sdk = sdk();
    let page = "import { core11 } from '@ohos.app';\nconst x = core11;\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = graph.load(Path::new(SDK_DTS)).unwrap();
    let declaration = surface.resolve_name_in(&module, "core11").unwrap();
    let context = ApplicabilityContext::from_project(
        &snapshot.project,
        &snapshot.sdk,
        "entry",
        &SelectionRequest::default(),
    );
    let cache = snapshot.applicability_cache();
    let cold =
        surface.decl_applicability_cached(cache, &declaration, &context, &Default::default());
    let warm =
        surface.decl_applicability_cached(cache, &declaration, &context, &Default::default());
    assert!(
        Arc::ptr_eq(&cold, &warm),
        "a warm request reuses the one computed answer"
    );
    assert_eq!(cache.len(), 1);

    let b = host(&ProjectConfig::b(), &sdk, page);
    let b_snapshot = b.snapshot();
    let b_graph = ModuleGraph::new(&b_snapshot);
    let b_surface = SdkSurface::new(&b_snapshot, &b_graph);
    let b_module = b_graph.load(Path::new(SDK_DTS)).unwrap();
    let b_declaration = b_surface.resolve_name_in(&b_module, "core11").unwrap();
    let b_context = ApplicabilityContext::from_project(
        &b_snapshot.project,
        &b_snapshot.sdk,
        "entry",
        &SelectionRequest::default(),
    );
    let b_answer = b_surface.decl_applicability(&b_declaration, &b_context, &Default::default());
    assert_eq!(b_answer.verdict, ApplicabilityVerdict::NotAvailable);
    assert_eq!(
        cache.len(),
        1,
        "the second project's context never reaches the first snapshot's cache"
    );
}

#[test]
fn concurrent_cold_misses_compute_one_answer_per_context() {
    let sdk = sdk();
    let page = "import { core11 } from '@ohos.app';\nconst x = core11;\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let cache = Arc::new(arkts_lsp::analysis::sdk_surface::ApplicabilityCache::new(8));
    let context = ApplicabilityContext::from_project(
        &snapshot.project,
        &snapshot.sdk,
        "entry",
        &SelectionRequest::default(),
    );
    let graph = ModuleGraph::new(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = graph.load(Path::new(SDK_DTS)).unwrap();
    let declaration = Arc::new(surface.resolve_name_in(&module, "core11").unwrap());
    let computed = Arc::new(AtomicUsize::new(0));
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..4 {
            let cache = Arc::clone(&cache);
            let context = context.clone();
            let declaration = Arc::clone(&declaration);
            let computed = Arc::clone(&computed);
            handles.push(scope.spawn(move || {
                let _ = cache.get_or_compute(
                    &arkts_lsp::analysis::sdk_surface::DeclIdentity::of(&declaration),
                    &context,
                    &Default::default(),
                    || {
                        computed.fetch_add(1, Ordering::SeqCst);
                        arkts_lsp::analysis::sdk_surface::DeclarationApplicability {
                            declaration: arkts_lsp::analysis::sdk_surface::DeclIdentity::of(
                                &declaration,
                            ),
                            verdict: ApplicabilityVerdict::Unknown,
                            compile: arkts_lsp::analysis::sdk_surface::CompileBoundary::Unknown(
                                arkts_lsp::analysis::sdk_surface::ApplicabilityUnknown::FactsIncomplete,
                            ),
                            compatibility:
                                arkts_lsp::analysis::sdk_surface::CompatibilityRisk::Unknown(
                                    arkts_lsp::analysis::sdk_surface::ApplicabilityUnknown::FactsIncomplete,
                                ),
                            target: arkts_lsp::analysis::sdk_surface::TargetBehavior::Unknown(
                                arkts_lsp::analysis::sdk_surface::ApplicabilityUnknown::FactsIncomplete,
                            ),
                            devices: arkts_lsp::analysis::sdk_surface::DeviceApplicability {
                                selected: Vec::new(),
                                outcomes: Vec::new(),
                                aggregate: arkts_lsp::analysis::sdk_surface::DeviceAggregate::Unknown,
                            },
                            atomic_service: arkts_lsp::analysis::sdk_surface::AtomicServiceAssessment {
                                compile:
                                    arkts_lsp::analysis::sdk_surface::AtomicServiceEligibility::NotApplicable,
                                compatible: None,
                            },
                            protection: Default::default(),
                            reasons: Vec::new(),
                        }
                    },
                );
            }));
        }
        for handle in handles {
            handle.join().expect("the cache computation does not panic");
        }
    });
    assert_eq!(computed.load(Ordering::SeqCst), 1, "single-flight");
    assert_eq!(cache.len(), 1);
}

#[test]
fn corrupt_device_metadata_stays_unknown() {
    let io = Arc::new(MemLoaderIo::new());
    io.add_file(SDK_PKG, SDK_PKG_TEXT)
        .add_file(SDK_DTS, SDK_DTS_TEXT)
        .add_file(PHONE_DEVICE, PHONE_TEXT)
        .add_file(TABLET_DEVICE, "{ not json")
        .add_file(WATCH_DEVICE, WATCH_TEXT);
    let sdk = Sdk {
        io: io.clone(),
        sdk: Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT))),
    };
    let page = "import { phoneOnly } from '@ohos.app';\nexport function run() { phoneOnly(); }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let file_id = snapshot.file_id(&page_uri()).unwrap();
    let graph = ModuleGraph::new(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = graph.load(Path::new(SDK_DTS)).unwrap();
    let declaration = surface.resolve_name_in(&module, "phoneOnly").unwrap();
    let context = ApplicabilityContext::from_project(
        &snapshot.project,
        &snapshot.sdk,
        "entry",
        &SelectionRequest::default(),
    );
    let answer = surface.decl_applicability(&declaration, &context, &Default::default());
    assert_eq!(
        answer.verdict,
        ApplicabilityVerdict::Unknown,
        "a device whose define file is corrupt is unknown, not unsupported"
    );
    assert!(
        !check_diagnostics(&snapshot, file_id, CheckProfile::Full)
            .iter()
            .any(|diagnostic| (8001..=8004).contains(&diagnostic.code.number())),
        "corrupt metadata produces no definite applicability error"
    );
}

#[test]
fn overload_groups_keep_an_available_candidate() {
    let sdk = sdk();
    let auto_page = "import { core9 } from '@ohos.app';\nconst value = overloaded;\n";
    let b = host(&ProjectConfig::b(), &sdk, auto_page);
    let uri = page_uri();
    let position = position_of(auto_page, "overloaded", 0);
    let position = lsp_types::Position {
        line: position.line,
        character: position.character + "overloaded".len() as u32,
    };
    let items = completion::completion(&b.snapshot(), &uri, position);
    let overloaded = items
        .iter()
        .find(|item| completion_name(item) == "overloaded")
        .expect("the since-9 overload keeps the group available at compile 10");
    assert!(
        !overloaded
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("not available"),
        "an available overload is not annotated as unavailable"
    );

    let member_page = "import { Widget } from '@ohos.app';\nlet widget: Widget;\nwidget.\n";
    let b = host(&ProjectConfig::b(), &sdk, member_page);
    let position = position_of(member_page, "widget", 1);
    let position = lsp_types::Position {
        line: position.line,
        character: position.character + "widget.".len() as u32,
    };
    let items = completion::completion(&b.snapshot(), &uri, position);
    assert!(
        items.iter().any(|item| completion_name(item) == "run"),
        "the since-9 Widget.run overload keeps the member available: {:?}",
        items.iter().map(completion_name).collect::<Vec<_>>()
    );
    assert!(
        items.iter().any(|item| completion_name(item) == "handler"),
        "the function-typed field is still offered"
    );

    let use_page = "import { Widget } from '@ohos.app';\nlet widget: Widget;\nwidget.run(1);\n";
    let b = host(&ProjectConfig::b(), &sdk, use_page);
    let hover = hover::hover(&b.snapshot(), &uri, position_of(use_page, "run", 0))
        .expect("hover answers for the member");
    let text = match hover.contents {
        lsp_types::HoverContents::Markup(markup) => markup.value,
        other => panic!("the fixture uses markdown hover content: {other:?}"),
    };
    assert!(
        !text.contains("not available"),
        "an available overload is not reported as unavailable in hover: {text}"
    );
}

#[test]
fn signature_help_synthesizes_a_function_typed_field_signature() {
    let sdk = sdk();
    let page = "import { Widget } from '@ohos.app';\nlet widget: Widget;\nwidget.handler(1);\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let uri = page_uri();
    let position = position_of(page, "handler(1)", 0);
    let position = lsp_types::Position {
        line: position.line,
        character: position.character + "handler(".len() as u32,
    };
    let help = signature_help::signature_help(&a.snapshot(), &uri, position)
        .expect("a function-typed field still answers signature help");
    assert!(
        !help.signatures.is_empty(),
        "the synthesized field signature is present"
    );
    assert!(
        help.signatures[0].label.contains("number"),
        "the declared parameter type is rendered: {}",
        help.signatures[0].label
    );
}

#[test]
fn a_user_library_declaration_is_never_judged_by_sdk_rules() {
    let sdk = sdk();
    sdk.io.add_file(USER_LIB, USER_TEXT);
    let page = "import { userNew, userOld } from './user';\n\
                export function run() { userNew(); return userOld; }\n";
    let c = host(&ProjectConfig::c(), &sdk, page);
    let diagnostics = page_diagnostics(&c.snapshot());
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| (8001..=8004).contains(&diagnostic.code.number())),
        "a user declaration's @since is not an SDK applicability verdict: {diagnostics:?}"
    );
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 6387),
        "a user declaration's @deprecated is not an SDK deprecation verdict: {diagnostics:?}"
    );
}

#[test]
fn syscap_suppression_and_caniuse_cover_the_device_report() {
    let sdk = sdk();
    let page = "import { core11, phoneOnly } from '@ohos.app';\n\
                @SuppressWarnings(\"SYSCAP\")\n\
                export function suppressed() { phoneOnly(); }\n\
                export function probed() {\n\
                  if (canIUse(\"SystemCapability.PhoneOnly\")) { phoneOnly(); }\n\
                }\n\
                @SuppressWarnings(\"COMPATIBILITY_EXTRA\")\n\
                export function extra() { core11(); }\n";
    let c = host(&ProjectConfig::c(), &sdk, page);
    let diagnostics = page_diagnostics(&c.snapshot());
    let phone_starts: Vec<u32> = page
        .match_indices("phoneOnly();")
        .map(|(offset, _)| u32::try_from(offset).unwrap())
        .collect();
    let core_start = u32::try_from(page.find("core11();").unwrap()).unwrap();
    assert_eq!(phone_starts.len(), 2);
    assert!(
        applicability_codes_at(&diagnostics, phone_starts[0]).is_empty(),
        "SYSCAP suppression covers the device warning"
    );
    assert!(
        applicability_codes_at(&diagnostics, phone_starts[1]).is_empty(),
        "the canIUse probe covers the device warning"
    );
    assert!(
        codes_at(&diagnostics, core_start).contains(&8002),
        "a non-matching suppression string does not suppress the compatibility report"
    );

    // The same suppression also covers the "no selected device supports it"
    // case, not just the partial one.
    let watch = ProjectConfig {
        devices: &["watch"],
        ..ProjectConfig::c()
    };
    let watch_page = "import { phoneOnly } from '@ohos.app';\n\
                      @SuppressWarnings(\"SYSCAP\")\n\
                      export function suppressed() { phoneOnly(); }\n";
    let watch_host = host(&watch, &sdk, watch_page);
    let watch_report = page_diagnostics(&watch_host.snapshot());
    let watch_call = u32::try_from(watch_page.find("phoneOnly();").unwrap()).unwrap();
    assert!(
        applicability_codes_at(&watch_report, watch_call).is_empty(),
        "SYSCAP suppression covers an all-devices-unsupported use: {watch_report:?}"
    );
}

#[test]
fn an_atomic_service_bundle_reports_the_runtime_risk() {
    let sdk = sdk();
    let completion_page = "import { atom } from '@ohos.app';\n";
    let a = host(&ProjectConfig::atomic(), &sdk, completion_page);
    let uri = page_uri();
    let position = position_of(completion_page, "atom", 0);
    let position = lsp_types::Position {
        line: position.line,
        character: position.character + "atom".len() as u32,
    };
    let items = completion::completion(&a.snapshot(), &uri, position);
    let atomic = items
        .iter()
        .find(|item| label_head(&item.label) == "atomic11")
        .expect("the atomic-service candidate is kept with its requirement");
    assert!(
        atomic
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("atomic service"),
        "the candidate states the atomic-service start: {:?}",
        atomic.detail
    );

    let page = "import { atomic11 } from '@ohos.app';\nexport function run() { atomic11(); }\n";
    let a = host(&ProjectConfig::atomic(), &sdk, page);
    let diagnostics = page_diagnostics(&a.snapshot());
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.code.number() == 8004
                && diagnostic.severity == arkts_lsp::analysis::diagnostics::Severity::Warning
        }),
        "the atomic-service runtime risk is reported once: {diagnostics:?}"
    );
}

#[test]
fn api_compatibility_check_error_makes_the_risk_an_error() {
    let sdk = sdk();
    let page = "import { core11 } from '@ohos.app';\nexport function run() { core11(); }\n";
    let e = host(&ProjectConfig::error(), &sdk, page);
    let diagnostics = page_diagnostics(&e.snapshot());
    let risk = diagnostics
        .iter()
        .find(|diagnostic| diagnostic.code.number() == 8002)
        .expect("the compatibility risk is reported");
    assert_eq!(
        risk.severity,
        arkts_lsp::analysis::diagnostics::Severity::Error,
        "apiCompatibilityCheck=error maps to an error diagnostic: {risk:?}"
    );
}

#[test]
fn a_re_export_is_anchored_on_its_published_alias() {
    let sdk = sdk();
    let page = "export { core11 as renamed } from '@ohos.app';\n";
    let b = host(&ProjectConfig::b(), &sdk, page);
    let diagnostics = page_diagnostics(&b.snapshot());
    let published = u32::try_from(page.find("renamed").unwrap()).unwrap();
    let imported = u32::try_from(page.find("core11").unwrap()).unwrap();
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.code.number() == 8001 && u32::from(diagnostic.range.start()) == published
        }),
        "the re-export diagnostic anchors on the published alias: {diagnostics:?}"
    );
    assert!(
        !diagnostics.iter().any(|diagnostic| {
            diagnostic.code.number() == 8001 && u32::from(diagnostic.range.start()) == imported
        }),
        "the imported name is not the anchor when an alias is published"
    );
}

#[test]
fn re_export_overload_groups_agree_with_the_call_site() {
    let sdk = sdk();

    let direct = "export { overloaded } from '@ohos.app';\n";
    let b = host(&ProjectConfig::b(), &sdk, direct);
    assert!(
        !page_diagnostics(&b.snapshot())
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 8001),
        "a since-9 overload keeps the direct re-export available"
    );

    let local = "import { overloaded } from '@ohos.app';\nexport { overloaded };\n";
    let b = host(&ProjectConfig::b(), &sdk, local);
    assert!(
        !page_diagnostics(&b.snapshot())
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 8001),
        "the import-forwarded re-export keeps the same group available"
    );

    let used = "import { overloaded } from '@ohos.app';\n\
                overloaded(1);\n\
                export { overloaded };\n";
    let b = host(&ProjectConfig::b(), &sdk, used);
    let diagnostics = page_diagnostics(&b.snapshot());
    let call = u32::try_from(used.find("overloaded(1)").unwrap()).unwrap();
    assert!(
        !diagnostics
            .iter()
            .any(|diagnostic| (8001..=8004).contains(&diagnostic.code.number())),
        "the re-export, binding and call site share one group verdict: {diagnostics:?}"
    );
    assert!(
        !codes_at(&diagnostics, call).contains(&8001),
        "the call site does not contradict the re-export"
    );
}

#[test]
fn an_all_unavailable_re_export_group_still_reports() {
    let sdk = sdk();
    let page = "export { core11 } from '@ohos.app';\n";
    let b = host(&ProjectConfig::b(), &sdk, page);
    let diagnostics = page_diagnostics(&b.snapshot());
    let published = u32::try_from(page.find("core11").unwrap()).unwrap();
    assert!(
        diagnostics.iter().any(|diagnostic| {
            diagnostic.code.number() == 8001 && u32::from(diagnostic.range.start()) == published
        }),
        "the single unavailable declaration still reports the compile exclusion: {diagnostics:?}"
    );

    // A real overload group: compile 8 excludes both `@since 11` and `@since 9`,
    // so the re-export must report even though the group is merged.
    let mut old = ProjectConfig::b();
    old.compile = Some("5.0.0(8)");
    old.compatible = Some("5.0.0(8)");
    let group_page = "export { overloaded } from '@ohos.app';\n";
    let b = host(&old, &sdk, group_page);
    let group_diagnostics = page_diagnostics(&b.snapshot());
    let group_published = u32::try_from(group_page.find("overloaded").unwrap()).unwrap();
    assert!(
        group_diagnostics.iter().any(|diagnostic| {
            diagnostic.code.number() == 8001
                && u32::from(diagnostic.range.start()) == group_published
        }),
        "an all-unavailable overload group still reports: {group_diagnostics:?}"
    );
}

#[test]
fn check_selection_changes_the_applicability_report() {
    let sdk = sdk();
    let page = "import { core11 } from '@ohos.app';\nexport function run() { core11(); }\n";
    let project = project_with_tablet_product(&ProjectConfig::a());
    let a = host_with_project(project, &sdk, page);
    let snapshot = a.snapshot();
    let file_id = snapshot.file_id(&page_uri()).unwrap();
    let default_selection = SelectionRequest::default();
    let tablet_selection = SelectionRequest {
        product: Some("tablet".to_owned()),
        ..SelectionRequest::default()
    };
    let default_report =
        diagnostics_with_selection(&snapshot, file_id, CheckProfile::Full, &default_selection);
    let tablet_report =
        diagnostics_with_selection(&snapshot, file_id, CheckProfile::Full, &tablet_selection);
    assert!(
        default_report
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 8002),
        "the default product sees a compatibility warning"
    );
    assert!(
        tablet_report
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 8001),
        "the tablet product compiles at API 10 and sees the compile exclusion: {tablet_report:?}"
    );
}

#[test]
fn a_real_reload_replaces_the_report_and_keeps_the_old_snapshot() {
    let sdk = sdk();
    let page = "import { core11 } from '@ohos.app';\nexport function run() { core11(); }\n";
    let mut a = host(&ProjectConfig::a(), &sdk, page);
    let old = a.snapshot();
    let old_report = page_diagnostics(&old);
    assert!(
        old_report
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 8002)
    );
    a.reload_project(ProjectConfig::b().project(), Arc::clone(&sdk.sdk))
        .expect("the reload publishes");
    let new = a.snapshot();
    let new_report = page_diagnostics(&new);
    assert!(
        new_report
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 8001),
        "the reloaded selection reports the compile exclusion: {new_report:?}"
    );
    assert!(
        old_report
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 8002),
        "the old snapshot keeps its own generation's answer"
    );
    assert_ne!(
        diagnostics::result_id_for(&old, &page_uri()),
        diagnostics::result_id_for(&new, &page_uri()),
        "the reload moves the diagnostic identity"
    );
}

#[test]
fn a_detached_buffer_makes_no_applicability_claim() {
    let sdk = sdk();
    let page = "import { core11 } from '@ohos.app';\nexport function run() { core11(); }\n";
    let mut a = host(&ProjectConfig::a(), &sdk, page);
    let detached = "file:///detached/scratch.ets";
    a.open(Document::from_path(
        detached.to_owned(),
        Path::new("/detached/scratch.ets"),
        1,
        "const local = 1;\n",
    ));
    let snapshot = a.snapshot();
    let file_id = snapshot
        .file_id(detached)
        .expect("the detached file is open");
    assert!(
        !check_diagnostics(&snapshot, file_id, CheckProfile::Full)
            .iter()
            .any(|diagnostic| (8001..=8004).contains(&diagnostic.code.number())),
        "a detached buffer is not judged against a project context"
    );
}

#[test]
fn resolve_rejects_reversed_and_unpublished_sites_without_panicking() {
    let sdk = sdk();
    let page = "import { core } from '@ohos.app';\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let uri = page_uri();
    let position = position_of(page, "core", 0);
    let position = lsp_types::Position {
        line: position.line,
        character: position.character + "core".len() as u32,
    };
    let item = completion::completion(&a.snapshot(), &uri, position)
        .into_iter()
        .find(|item| label_head(&item.label) == "core11")
        .expect("config A offers core11");
    let base = item
        .data
        .as_ref()
        .and_then(|data| data.get("base_detail"))
        .and_then(serde_json::Value::as_str)
        .expect("the envelope carries the unannotated detail")
        .to_owned();

    let mut reversed = item.clone();
    if let Some(data) = reversed.data.as_mut() {
        data["sites"][0]["start"] = serde_json::Value::from(20);
        data["sites"][0]["end"] = serde_json::Value::from(10);
    }
    let resolved = completion::resolve(&a.snapshot(), reversed);
    assert_eq!(
        resolved.detail.as_deref(),
        Some(base.as_str()),
        "a reversed range falls back to the unannotated item"
    );

    let mut unpublished = item;
    if let Some(data) = unpublished.data.as_mut() {
        data["sites"][0]["path"] = serde_json::Value::from("/etc/passwd");
    }
    let resolved = completion::resolve(&a.snapshot(), unpublished);
    assert_eq!(
        resolved.detail.as_deref(),
        Some(base.as_str()),
        "an unpublished path is not read"
    );
}

#[test]
fn target_and_bundle_switches_move_the_context_identity() {
    let sdk = sdk();
    let page = "import { atomic11 } from '@ohos.app';\nexport function run() { atomic11(); }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let base = context_for_path(&snapshot, Path::new(PAGE), &SelectionRequest::default())
        .expect("the default context exists");
    let target = context_for_path(
        &snapshot,
        Path::new(PAGE),
        &SelectionRequest {
            target: Some("default".to_owned()),
            ..SelectionRequest::default()
        },
    )
    .expect("the target context exists");
    assert_ne!(
        base.id(),
        target.id(),
        "requesting an explicit target is part of the context identity"
    );
    let app_report = page_diagnostics(&snapshot);
    assert!(
        !app_report
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 8004),
        "an application bundle does not get the atomic-service rule"
    );
    let atomic = host(&ProjectConfig::atomic(), &sdk, page);
    assert!(
        page_diagnostics(&atomic.snapshot())
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 8004),
        "the same source under an atomic-service bundle gets the 8004 runtime risk"
    );
}

#[test]
fn non_dominating_guards_are_recorded_as_unrecognized() {
    let sdk = sdk();
    let page = "import { core11 } from '@ohos.app';\n\
                export function early() {\n\
                  if (deviceInfo.sdkApiVersion < 11) return;\n\
                  core11();\n\
                }\n\
                export function ternary(flag: boolean) {\n\
                  deviceInfo.sdkApiVersion >= 11 ? core11() : core11();\n\
                }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let parsed = snapshot
        .parse_id(snapshot.file_id(&page_uri()).unwrap())
        .unwrap();
    let body_map = arkts_lsp::analysis::body::BodyMap::lower(&parsed.output);
    let early_call = u32::try_from(page.find("core11();").unwrap()).unwrap();
    let facts = arkts_lsp::analysis::applicability::protection_facts_at(
        &parsed.output,
        &body_map,
        page,
        early_call,
    );
    assert!(
        facts
            .unrecognized
            .iter()
            .any(|entry| entry.contains("outside the use's dominating path")),
        "an early-return guard is documented as unrecognized, not proof: {facts:?}"
    );
    assert!(
        facts.version_guards.is_empty(),
        "the early-return comparison is not promoted to a then-branch guard"
    );
    let ternary_call = u32::try_from(page.find("? core11()").unwrap() + "? ".len()).unwrap();
    let ternary = arkts_lsp::analysis::applicability::protection_facts_at(
        &parsed.output,
        &body_map,
        page,
        ternary_call,
    );
    assert!(
        ternary
            .unrecognized
            .iter()
            .any(|entry| entry.contains("outside the use's dominating path")),
        "a ternary guard is recorded as unrecognized: {ternary:?}"
    );
}

#[test]
fn a_conditional_overload_group_carries_and_resolves_every_site() {
    let sdk = sdk();
    let page = "import { core9 } from '@ohos.app';\nconst value = dual;\n";
    let mut config = ProjectConfig::a();
    config.compatible = Some("5.0.0(9)");
    let a = host(&config, &sdk, page);
    let uri = page_uri();
    let position = position_of(page, "dual", 0);
    let position = lsp_types::Position {
        line: position.line,
        character: position.character + "dual".len() as u32,
    };
    let item = completion::completion(&a.snapshot(), &uri, position)
        .into_iter()
        .find(|item| label_head(&item.label) == "dual")
        .expect("the conditional overload group is offered");
    let data = item.data.as_ref().expect("the group carries an envelope");
    let envelope = &data["applicability"];
    let sites = envelope["sites"].as_array().expect("sites are recorded");
    assert_eq!(sites.len(), 2, "both overloads are in the envelope");
    let resolved = completion::resolve(&a.snapshot(), item.clone());
    assert!(
        resolved
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("requires API 11"),
        "resolve recomputes the group note: {:?}",
        resolved.detail
    );

    let mut partial = item;
    if let Some(data) = partial.data.as_mut() {
        data["applicability"]["sites"][1]["start"] = serde_json::Value::from(30);
        data["applicability"]["sites"][1]["end"] = serde_json::Value::from(20);
    }
    let resolved = completion::resolve(&a.snapshot(), partial);
    assert!(
        !resolved
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains("requires API 11"),
        "one invalid site drops the whole group annotation: {:?}",
        resolved.detail
    );
}

#[test]
fn a_cancelled_request_answers_no_applicability_report() {
    let sdk = sdk();
    let page = "import { core11 } from '@ohos.app';\nexport function run() { core11(); }\n";
    let a = host(&ProjectConfig::a(), &sdk, page);
    let snapshot = a.snapshot();
    let uri = page_uri();
    let file_id = snapshot.file_id(&uri).unwrap();
    assert!(
        check_diagnostics(&snapshot, file_id, CheckProfile::Full)
            .iter()
            .any(|diagnostic| diagnostic.code.number() == 8002),
        "the uncancelled snapshot reports the risk"
    );
    let token = CancelToken::new();
    token.cancel();
    let cancelled = snapshot.with_cancellation(token);
    assert!(
        check_diagnostics(&cancelled, file_id, CheckProfile::Full).is_empty(),
        "a cancelled request returns no prefix of the report"
    );
}

#[test]
fn a_corrupt_or_missing_device_mapping_stays_unknown() {
    let sdk = sdk();
    let page = "import { phoneOnly } from '@ohos.app';\nexport function run() { phoneOnly(); }\n";
    let config = ProjectConfig {
        devices: &["unknownDevice"],
        ..ProjectConfig::a()
    };
    let a = host(&config, &sdk, page);
    let snapshot = a.snapshot();
    let file_id = snapshot.file_id(&page_uri()).unwrap();
    let graph = ModuleGraph::new(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = graph.load(Path::new(SDK_DTS)).unwrap();
    let declaration = surface.resolve_name_in(&module, "phoneOnly").unwrap();
    let context = ApplicabilityContext::from_project(
        &snapshot.project,
        &snapshot.sdk,
        "entry",
        &SelectionRequest::default(),
    );
    let answer = surface.decl_applicability(&declaration, &context, &Default::default());
    assert_eq!(
        answer.verdict,
        ApplicabilityVerdict::Unknown,
        "an undeclared device is unknown, not unsupported"
    );
    assert!(
        !check_diagnostics(&snapshot, file_id, CheckProfile::Full)
            .iter()
            .any(|diagnostic| (8001..=8004).contains(&diagnostic.code.number())),
        "unknown facts produce no definite applicability error"
    );
}

/// The declaration name an item's label starts with: a rendered label keeps
/// the plain name first (`core11(): void`).
fn label_head(label: &str) -> &str {
    let end = label.find([':', '(', '<']).unwrap_or(label.len());
    &label[..end]
}
