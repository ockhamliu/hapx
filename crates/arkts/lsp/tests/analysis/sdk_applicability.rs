//! Project-context API applicability over a hermetic SDK and project
//!
//! # What this file pins
//!
//! * the three SDK boundaries: `compileSdkVersion` is the existence boundary,
//!   `compatibleSdkVersion` is the minimum-runtime risk whose severity comes
//!   from `strictMode.apiCompatibilityCheck`, and `targetSdkVersion` is a
//!   behaviour baseline rather than an availability gate;
//! * the selected device set: all / partial / none / unknown are distinct, and
//!   a multi-device module never reports "one of two" as available;
//! * atomic-service composition: a normal application is never rejected by
//!   `@atomicservice`, an atomic service sees the set and its own start
//!   version, and the `@atomicservice` marker is support rather than
//!   exclusivity;
//! * protection: a version guard in the then branch suppresses the
//!   compatibility severity, `canIUse` guards a missing SysCap, and an
//!   unguarded/lost/unrecognised guard is explicitly not proof;
//! * context identity: every selected product/target/build mode/SDK level/
//!   bundle/device/compiler-option/capability-generation dimension moves the
//!   id, while identical facts agree;
//! * failure and cleanup: missing/ambiguous project facts are unknown (never a
//!   definite "not available"), a corrupt JSON5 project fails discovery, a
//!   repaired config recomputes, and A/B contexts do not borrow each other's
//!   cached answer.
//!
//! # Honesty
//!
//! Every input is a temporary `.d.ts`/`.json` fixture read through
//! [`MemLoaderIo`]; nothing here claims a real IDE, device or GUI session. The
//! real toolchain evidence is recorded in `docs/arkts-lsp-design.md` §11.10.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use arkts_lsp::analysis::ModuleGraph;
use arkts_lsp::analysis::host::AnalysisHost;
use arkts_lsp::analysis::sdk_surface::{
    ApiVersion, ApplicabilityCache, ApplicabilityContext, ApplicabilityProblemKind,
    ApplicabilityVerdict, CapabilityGuard, CompatibilityCheck, CompatibilityRisk,
    CompatibilitySeverity, CompileBoundary, DeviceAggregate, DeviceSupport, GuardReach,
    ProtectionFacts, ProtectionKind, SdkSurface, Suppression, TargetBehavior, VersionGuard,
};
use arkts_lsp::analysis::snapshot::AnalysisSnapshot;
use arkts_lsp::base_db::MemLoaderIo;
use arkts_lsp::project::SdkVersions;
use arkts_lsp::project::model::{
    AppEffectiveContext, EffectiveProjectContext, ModuleEffectiveContext, ModuleModel,
    ProductEffectiveContext, ProductModel, ProjectModel,
};
use arkts_lsp::resolution::sdk::SdkModel;
use arkts_lsp::text::{Document, LanguageKind, path_to_uri};
use hapx_project::config::SelectionRequest;

const ROOT: &str = "/applicability/project";
const ETS: &str = "/applicability/project/entry/src/main/ets";
const PAGE: &str = "/applicability/project/entry/src/main/ets/Index.ets";
const SDK_ROOT: &str = "/applicability/sdk";
const SDK_PKG: &str = "/applicability/sdk/sdk-pkg.json";
const SDK_DTS: &str = "/applicability/sdk/openharmony/ets/api/@ohos.app.d.ts";
const PHONE_DEVICE: &str = "/applicability/sdk/openharmony/ets/api/device-define/phone.json";
const TABLET_DEVICE: &str = "/applicability/sdk/openharmony/ets/api/device-define/tablet.json";
const WATCH_DEVICE: &str = "/applicability/sdk/openharmony/ets/api/device-define/watch.json";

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
/**
 * @since 9
 * @atomicservice [since 11]
 * @syscap SystemCapability.Core
 */
export declare function atomic11(): void;
/**
 * @since 9
 * @syscap SystemCapability.Core
 */
export declare function untagged(): void;
/**
 * @since 9
 * @syscap SystemCapability.Core
 * @reserved [\"tablet\"] [since 11]
 */
export declare function reservedTablet(): void;
/**
 * @since 9
 * @systemapi
 */
export declare function systemOnly(): void;
/**
 * @since 9
 * @syscap SystemCapability.Core
 * @unknownMarker something
 */
export declare function unknownMarker(): void;
";

const PHONE_TEXT: &str = "{\"SysCaps\":[\"SystemCapability.Core\",\"SystemCapability.PhoneOnly\"]}";
const TABLET_TEXT: &str = "{\"SysCaps\":[\"SystemCapability.Core\"]}";
const WATCH_TEXT: &str = "{\"SysCaps\":[]}";
const PAGE_TEXT: &str = "\
import { core9, core11, phoneOnly, atomic11, untagged, reservedTablet, systemOnly, unknownMarker } from '@ohos.app';
export const use = [core9, core11, phoneOnly, atomic11, untagged, reservedTablet, systemOnly, unknownMarker];
";

fn level(major: u32) -> arkts_lsp::analysis::sdk_surface::ApiVersion {
    arkts_lsp::analysis::sdk_surface::ApiVersion {
        major,
        minor: 0,
        patch: 0,
    }
}

fn versions(compile: Option<&str>, compatible: Option<&str>, target: Option<&str>) -> SdkVersions {
    SdkVersions {
        compile: compile.map(str::to_owned),
        compatible: compatible.map(str::to_owned),
        target: target.map(str::to_owned),
    }
}

/// The facts a test project can vary without touching the filesystem.
#[derive(Clone)]
struct ProjectFacts {
    devices: Vec<String>,
    targets: BTreeMap<String, Option<Vec<String>>>,
    compile: Option<String>,
    compatible: Option<String>,
    target_sdk: Option<String>,
    bundle: Option<String>,
    runtime: Option<String>,
    compatibility: Option<String>,
    extra_options: BTreeMap<String, String>,
    config_digest: String,
    modules: bool,
    extra_products: BTreeMap<String, ProductEffectiveContext>,
}

impl ProjectFacts {
    fn new() -> ProjectFacts {
        ProjectFacts::default()
    }
}

impl Default for ProjectFacts {
    fn default() -> ProjectFacts {
        ProjectFacts {
            devices: vec!["phone".to_owned(), "tablet".to_owned()],
            targets: [("default".to_owned(), None)].into_iter().collect(),
            compile: Some("5.0.0(12)".to_owned()),
            compatible: Some("5.0.0(10)".to_owned()),
            target_sdk: Some("5.0.0(11)".to_owned()),
            bundle: Some("app".to_owned()),
            runtime: Some("HarmonyOS".to_owned()),
            compatibility: Some("warn".to_owned()),
            extra_options: BTreeMap::new(),
            config_digest: "applicability-config".to_owned(),
            modules: true,
            extra_products: BTreeMap::new(),
        }
    }
}

impl ProjectFacts {
    fn product(&self) -> ProductEffectiveContext {
        let mut build_option = self.extra_options.clone();
        if let Some(value) = &self.compatibility {
            build_option.insert(
                "strictMode".to_owned(),
                format!("{{\"apiCompatibilityCheck\":\"{value}\"}}"),
            );
        }
        ProductEffectiveContext {
            build_option,
            sdk: versions(
                self.compile.as_deref(),
                self.compatible.as_deref(),
                self.target_sdk.as_deref(),
            ),
            bundle_type: self.bundle.clone(),
            runtime_os: self.runtime.clone(),
            compatible_stage: None,
            ark_ts_version: None,
        }
    }

    fn project(&self) -> Arc<ProjectModel> {
        let default_product = self.product();
        let project_sdk = default_product.sdk.clone();
        let mut products = BTreeMap::new();
        products.insert("default".to_owned(), default_product);
        for (name, product) in &self.extra_products {
            products.insert(name.clone(), product.clone());
        }
        let mut product_models: Vec<ProductModel> = products
            .keys()
            .map(|name| ProductModel {
                name: name.clone(),
                modules: Vec::new(),
            })
            .collect();
        product_models.sort_by(|a, b| a.name.cmp(&b.name));
        let modules = if self.modules {
            vec![ModuleModel {
                name: "entry".to_owned(),
                root: PathBuf::from(ROOT).join("entry"),
                source_root: PathBuf::from(ETS),
                language: LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: Vec::new(),
                sdk: None,
            }]
        } else {
            Vec::new()
        };
        let mut module_contexts = BTreeMap::new();
        if self.modules {
            module_contexts.insert(
                "entry".to_owned(),
                ModuleEffectiveContext {
                    device_types: self.devices.clone(),
                    module_type: Some("entry".to_owned()),
                    request_permissions: Some(Vec::new()),
                    targets: self.targets.clone(),
                },
            );
        }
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
            sdk: project_sdk,
            issues: Vec::new(),
            config_digest: self.config_digest.clone(),
        })
    }
}

struct Fixture {
    host: AnalysisHost,
    io: Arc<MemLoaderIo>,
}

impl Fixture {
    fn new(project: Arc<ProjectModel>) -> Fixture {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(PAGE, PAGE_TEXT)
            .add_file(SDK_PKG, SDK_PKG_TEXT)
            .add_file(SDK_DTS, SDK_DTS_TEXT)
            .add_file(PHONE_DEVICE, PHONE_TEXT)
            .add_file(TABLET_DEVICE, TABLET_TEXT)
            .add_file(WATCH_DEVICE, WATCH_TEXT);
        let sdk = Arc::new(SdkModel::load(io.as_ref(), PathBuf::from(SDK_ROOT)));
        let mut host = AnalysisHost::with_loader_io(project, sdk, io.clone());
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
            PAGE_TEXT,
        ));
        Fixture { host, io }
    }

    fn snapshot(&self) -> AnalysisSnapshot {
        self.host.snapshot()
    }

    fn context(&self, facts: &ProjectFacts, selection: &SelectionRequest) -> ApplicabilityContext {
        let snapshot = self.snapshot();
        let project = facts.project();
        ApplicabilityContext::from_project(&project, &snapshot.sdk, "entry", selection)
    }

    fn evaluate(
        &self,
        name: &str,
        context: &ApplicabilityContext,
        protection: &ProtectionFacts,
    ) -> arkts_lsp::analysis::sdk_surface::DeclarationApplicability {
        let snapshot = self.snapshot();
        let graph = ModuleGraph::new(&snapshot);
        let surface = SdkSurface::new(&snapshot, &graph);
        let module = graph
            .load(Path::new(SDK_DTS))
            .expect("the SDK declaration module loads");
        let declaration = surface
            .resolve_name_in(&module, name)
            .unwrap_or_else(|| panic!("`{name}` resolves in the fixture SDK"));
        surface.decl_applicability(&declaration, context, protection)
    }
}

fn selection() -> SelectionRequest {
    SelectionRequest::default()
}

#[test]
fn the_compile_boundary_is_numeric_and_distinct_from_compatibility() {
    let fixture = Fixture::new(ProjectFacts::new().project());
    let context = fixture.context(&ProjectFacts::new(), &selection());

    let core9 = fixture.evaluate("core9", &context, &ProtectionFacts::default());
    assert_eq!(core9.verdict, ApplicabilityVerdict::Available);
    assert_eq!(
        core9.compile,
        CompileBoundary::Satisfied { since: level(9) }
    );

    let mut old_compile = ProjectFacts::new();
    old_compile.compile = Some("10".to_owned());
    old_compile.compatible = Some("9".to_owned());
    let old_context = fixture.context(&old_compile, &selection());
    let core11 = fixture.evaluate("core11", &old_context, &ProtectionFacts::default());
    assert_eq!(core11.verdict, ApplicabilityVerdict::NotAvailable);
    assert_eq!(
        core11.compile,
        CompileBoundary::Excluded {
            since: level(11),
            compile: level(10),
        },
        "10 sorts below 11 numerically, not by string prefix"
    );
    assert!(matches!(
        core11.compatibility,
        CompatibilityRisk::Risk {
            severity: CompatibilitySeverity::Warning,
            ..
        } | CompatibilityRisk::None { .. }
    ));
}

#[test]
fn the_compatibility_setting_changes_the_build_outcome() {
    let fixture = Fixture::new(ProjectFacts::new().project());
    let warn_context = fixture.context(&ProjectFacts::new(), &selection());
    let mut absent = ProjectFacts::new();
    absent.compatibility = None;
    let absent_context = fixture.context(&absent, &selection());
    assert_eq!(
        absent_context.compatibility_check,
        CompatibilityCheck::Default,
        "an absent field takes the vendor-documented warn default"
    );
    assert_eq!(
        absent_context.compatibility_check.severity(),
        Some(CompatibilitySeverity::Warning)
    );

    let core11 = fixture.evaluate("core11", &warn_context, &ProtectionFacts::default());
    assert_eq!(core11.verdict, ApplicabilityVerdict::Conditional);
    assert!(matches!(
        core11.compatibility,
        CompatibilityRisk::Risk {
            severity: CompatibilitySeverity::Warning,
            ..
        }
    ));

    let mut error = ProjectFacts::new();
    error.compatibility = Some("error".to_owned());
    let error_context = fixture.context(&error, &selection());
    let core11 = fixture.evaluate("core11", &error_context, &ProtectionFacts::default());
    assert_eq!(core11.verdict, ApplicabilityVerdict::NotAvailable);
    assert!(matches!(
        core11.compatibility,
        CompatibilityRisk::Risk {
            severity: CompatibilitySeverity::Error,
            guarded: false,
            suppressed: false,
            ..
        }
    ));

    let mut invalid = ProjectFacts::new();
    invalid.compatibility = Some("fatal".to_owned());
    let invalid_context = fixture.context(&invalid, &selection());
    assert!(
        invalid_context
            .problems
            .iter()
            .any(|problem| { problem.kind == ApplicabilityProblemKind::InvalidCompatibilityCheck })
    );
    let core9 = fixture.evaluate("core9", &invalid_context, &ProtectionFacts::default());
    assert_eq!(core9.verdict, ApplicabilityVerdict::Unknown);
}

#[test]
fn target_is_a_behaviour_baseline_not_an_availability_gate() {
    let fixture = Fixture::new(ProjectFacts::new().project());
    let context = fixture.context(&ProjectFacts::new(), &selection());
    let core11 = fixture.evaluate("core11", &context, &ProtectionFacts::default());
    assert_eq!(core11.verdict, ApplicabilityVerdict::Conditional);
    assert!(matches!(
        core11.target,
        TargetBehavior::AtOrAfter {
            since,
            target,
            derived: false
        } if since == level(11) && target == level(11)
    ));

    let mut before_target = ProjectFacts::new();
    before_target.target_sdk = Some("5.0.0(10)".to_owned());
    let before_context = fixture.context(&before_target, &selection());
    let core11 = fixture.evaluate("core11", &before_context, &ProtectionFacts::default());
    assert!(matches!(
        core11.target,
        TargetBehavior::Before {
            since,
            target,
            derived: false,
        } if since == level(11) && target == level(10)
    ));

    let mut no_target = ProjectFacts::new();
    no_target.target_sdk = None;
    let no_target_context = fixture.context(&no_target, &selection());
    let core9 = fixture.evaluate("core9", &no_target_context, &ProtectionFacts::default());
    assert!(matches!(
        core9.target,
        TargetBehavior::AtOrAfter {
            target,
            derived: true,
            ..
        } if target == level(12)
    ));
}

#[test]
fn devices_are_all_partial_none_or_unknown_never_a_union() {
    let fixture = Fixture::new(ProjectFacts::new().project());
    let context = fixture.context(&ProjectFacts::new(), &selection());
    let phone_only = fixture.evaluate("phoneOnly", &context, &ProtectionFacts::default());
    assert_eq!(phone_only.devices.aggregate, DeviceAggregate::Partial);
    assert_eq!(phone_only.verdict, ApplicabilityVerdict::Conditional);
    assert_eq!(phone_only.devices.outcomes.len(), 2);
    assert!(phone_only.devices.outcomes.iter().any(|outcome| {
        outcome.device == "phone" && matches!(outcome.support, DeviceSupport::Available { .. })
    }));
    assert!(phone_only.devices.outcomes.iter().any(|outcome| {
        outcome.device == "tablet" && matches!(outcome.support, DeviceSupport::Unavailable(_))
    }));

    let reserved = fixture.evaluate("reservedTablet", &context, &ProtectionFacts::default());
    assert_eq!(reserved.devices.aggregate, DeviceAggregate::Partial);
    assert!(reserved.devices.outcomes.iter().any(|outcome| {
        outcome.device == "tablet"
            && matches!(
                outcome.support,
                DeviceSupport::Unavailable(
                    arkts_lsp::analysis::sdk_surface::Unsupported::ReservedDevice { .. }
                )
            )
    }));
    let mut before_reservation = ProjectFacts::new();
    before_reservation.compile = Some("10".to_owned());
    before_reservation.compatible = Some("9".to_owned());
    let before_context = fixture.context(&before_reservation, &selection());
    let reserved = fixture.evaluate(
        "reservedTablet",
        &before_context,
        &ProtectionFacts::default(),
    );
    assert_eq!(
        reserved.devices.aggregate,
        DeviceAggregate::All,
        "an @reserved [since 11] entry does not exclude the device at compile 10"
    );

    let mut phone = ProjectFacts::new();
    phone.devices = vec!["phone".to_owned()];
    let phone_context = fixture.context(&phone, &selection());
    let phone_only = fixture.evaluate("phoneOnly", &phone_context, &ProtectionFacts::default());
    assert_eq!(phone_only.devices.aggregate, DeviceAggregate::All);
    assert_eq!(phone_only.verdict, ApplicabilityVerdict::Available);

    let mut tablet = ProjectFacts::new();
    tablet.devices = vec!["tablet".to_owned()];
    let tablet_context = fixture.context(&tablet, &selection());
    let phone_only = fixture.evaluate("phoneOnly", &tablet_context, &ProtectionFacts::default());
    assert_eq!(phone_only.devices.aggregate, DeviceAggregate::None);
    assert_eq!(phone_only.verdict, ApplicabilityVerdict::NotAvailable);

    let mut unknown = ProjectFacts::new();
    unknown.devices = vec!["unlisted".to_owned()];
    let unknown_context = fixture.context(&unknown, &selection());
    let core9 = fixture.evaluate("core9", &unknown_context, &ProtectionFacts::default());
    assert_eq!(core9.devices.aggregate, DeviceAggregate::Unknown);
    assert_eq!(core9.verdict, ApplicabilityVerdict::Unknown);

    let mut no_devices = ProjectFacts::new();
    no_devices.devices.clear();
    let no_devices_context = fixture.context(&no_devices, &selection());
    let core9 = fixture.evaluate("core9", &no_devices_context, &ProtectionFacts::default());
    assert_eq!(core9.devices.aggregate, DeviceAggregate::Unknown);
    assert_eq!(core9.verdict, ApplicabilityVerdict::Unknown);
    assert!(
        no_devices_context
            .problems
            .iter()
            .any(|problem| problem.kind == ApplicabilityProblemKind::MissingDeviceTypes)
    );
}

#[test]
fn atomic_service_composes_without_rejecting_normal_applications() {
    let fixture = Fixture::new(ProjectFacts::new().project());
    let app_context = fixture.context(&ProjectFacts::new(), &selection());
    let atomic = fixture.evaluate("atomic11", &app_context, &ProtectionFacts::default());
    assert_eq!(atomic.verdict, ApplicabilityVerdict::Available);
    assert_eq!(
        atomic.atomic_service.compile,
        arkts_lsp::analysis::sdk_surface::AtomicServiceEligibility::NotApplicable
    );

    let mut atomic_service = ProjectFacts::new();
    atomic_service.bundle = Some("atomicService".to_owned());
    atomic_service.compatible = Some("5.0.0(11)".to_owned());
    let atomic_context = fixture.context(&atomic_service, &selection());
    let tagged = fixture.evaluate("atomic11", &atomic_context, &ProtectionFacts::default());
    assert_eq!(tagged.verdict, ApplicabilityVerdict::Available);
    assert_eq!(
        tagged.atomic_service.compile,
        arkts_lsp::analysis::sdk_surface::AtomicServiceEligibility::Supported { since: level(11) }
    );

    let untagged = fixture.evaluate("untagged", &atomic_context, &ProtectionFacts::default());
    assert_eq!(untagged.verdict, ApplicabilityVerdict::NotAvailable);
    assert!(matches!(
        untagged.atomic_service.compile,
        arkts_lsp::analysis::sdk_surface::AtomicServiceEligibility::NotSupported(
            arkts_lsp::analysis::sdk_surface::AtomicServiceRefusal::MarkerAbsent
        )
    ));

    let mut below_epoch = atomic_service.clone();
    below_epoch.compile = Some("10".to_owned());
    below_epoch.compatible = Some("9".to_owned());
    let below_context = fixture.context(&below_epoch, &selection());
    let tagged = fixture.evaluate("atomic11", &below_context, &ProtectionFacts::default());
    assert_eq!(tagged.verdict, ApplicabilityVerdict::NotAvailable);
    assert!(
        matches!(
            tagged.atomic_service.compile,
            arkts_lsp::analysis::sdk_surface::AtomicServiceEligibility::SupportedSince { since }
                if since == level(11)
        ),
        "the atomic-service start is 11 even though the API's own @since is 9"
    );
    let untagged = fixture.evaluate("untagged", &below_context, &ProtectionFacts::default());
    assert_eq!(untagged.verdict, ApplicabilityVerdict::Unknown);
    assert!(matches!(
        untagged.atomic_service.compile,
        arkts_lsp::analysis::sdk_surface::AtomicServiceEligibility::Unknown(
            arkts_lsp::analysis::sdk_surface::AtomicServiceUnknown::RuleEpochNotReached { .. }
        )
    ));

    let mut compatible = atomic_service.clone();
    compatible.compatible = Some("5.0.0(10)".to_owned());
    let compatible_context = fixture.context(&compatible, &selection());
    let tagged = fixture.evaluate("atomic11", &compatible_context, &ProtectionFacts::default());
    assert_eq!(tagged.verdict, ApplicabilityVerdict::Conditional);
    assert!(tagged.reasons.iter().any(|reason| matches!(
        reason,
        arkts_lsp::analysis::sdk_surface::ApplicabilityReason::AtomicServiceRuntimeRisk { .. }
    )));
}

#[test]
fn version_guards_cover_true_branches_and_lost_guards_are_not_proof() {
    let fixture = Fixture::new(ProjectFacts::new().project());
    let mut error = ProjectFacts::new();
    error.compatibility = Some("error".to_owned());
    let context = fixture.context(&error, &selection());

    let guarded = ProtectionFacts {
        version_guards: vec![VersionGuard {
            level: level(11),
            reach: GuardReach::Guarded,
        }],
        ..ProtectionFacts::default()
    };
    let core11 = fixture.evaluate("core11", &context, &guarded);
    assert_eq!(core11.verdict, ApplicabilityVerdict::Conditional);
    assert!(core11.protection.version_guarded);

    let unguarded = ProtectionFacts {
        version_guards: vec![VersionGuard {
            level: level(11),
            reach: GuardReach::Unguarded,
        }],
        ..ProtectionFacts::default()
    };
    let core11 = fixture.evaluate("core11", &context, &unguarded);
    assert_eq!(core11.verdict, ApplicabilityVerdict::NotAvailable);
    assert!(!core11.protection.version_guarded);
    assert!(core11.reasons.iter().any(|reason| matches!(
        reason,
        arkts_lsp::analysis::sdk_surface::ApplicabilityReason::ProtectionIgnored { .. }
    )));

    let lost = ProtectionFacts {
        version_guards: vec![VersionGuard {
            level: level(11),
            reach: GuardReach::Lost,
        }],
        ..ProtectionFacts::default()
    };
    let core11 = fixture.evaluate("core11", &context, &lost);
    assert_eq!(core11.verdict, ApplicabilityVerdict::NotAvailable);
    assert!(!core11.protection.version_guarded);

    let too_low = ProtectionFacts {
        version_guards: vec![VersionGuard {
            level: level(10),
            reach: GuardReach::Guarded,
        }],
        ..ProtectionFacts::default()
    };
    let core11 = fixture.evaluate("core11", &context, &too_low);
    assert_eq!(core11.verdict, ApplicabilityVerdict::NotAvailable);
    assert!(!core11.protection.version_guarded);
}

#[test]
fn capability_and_annotation_protection_stays_narrow() {
    let fixture = Fixture::new(ProjectFacts::new().project());
    let mut tablet = ProjectFacts::new();
    tablet.devices = vec!["tablet".to_owned()];
    let context = fixture.context(&tablet, &selection());

    let guarded = ProtectionFacts {
        capability_guards: vec![CapabilityGuard {
            capability: "SystemCapability.PhoneOnly".to_owned(),
            reach: GuardReach::Guarded,
        }],
        ..ProtectionFacts::default()
    };
    let phone_only = fixture.evaluate("phoneOnly", &context, &guarded);
    assert_eq!(phone_only.devices.aggregate, DeviceAggregate::Partial);
    assert_eq!(phone_only.verdict, ApplicabilityVerdict::Conditional);
    assert!(
        phone_only
            .devices
            .outcomes
            .iter()
            .any(|outcome| matches!(outcome.support, DeviceSupport::Guarded(_)))
    );

    let mismatched = ProtectionFacts {
        capability_guards: vec![CapabilityGuard {
            capability: "SystemCapability.Core".to_owned(),
            reach: GuardReach::Guarded,
        }],
        ..ProtectionFacts::default()
    };
    let phone_only = fixture.evaluate("phoneOnly", &context, &mismatched);
    assert_eq!(phone_only.verdict, ApplicabilityVerdict::NotAvailable);
    assert!(phone_only.protection.capability_guarded.is_empty());

    let mut modern = ProjectFacts::new();
    modern.compile = Some("23".to_owned());
    modern.compatible = Some("10".to_owned());
    modern.compatibility = Some("error".to_owned());
    let modern_context = fixture.context(&modern, &selection());
    let suppressed = ProtectionFacts {
        suppressions: vec![Suppression {
            kind: ProtectionKind::CompatibilitySuppression,
            available_since: level(23),
            reach: GuardReach::Guarded,
        }],
        ..ProtectionFacts::default()
    };
    let core11 = fixture.evaluate("core11", &modern_context, &suppressed);
    assert_eq!(
        core11.verdict,
        ApplicabilityVerdict::NotAvailable,
        "an annotation suppresses the diagnostic, not the configured error build result"
    );
    assert!(core11.protection.compatibility_suppressed);

    let mut old = ProjectFacts::new();
    old.compile = Some("22".to_owned());
    old.compatible = Some("10".to_owned());
    old.compatibility = Some("error".to_owned());
    let old_context = fixture.context(&old, &selection());
    let core11 = fixture.evaluate("core11", &old_context, &suppressed);
    assert_eq!(core11.verdict, ApplicabilityVerdict::NotAvailable);
    assert!(!core11.protection.compatibility_suppressed);

    let unrecognized = ProtectionFacts {
        unrecognized: vec!["if (someOtherCondition())".to_owned()],
        ..ProtectionFacts::default()
    };
    let core9 = fixture.evaluate("core9", &context, &unrecognized);
    assert!(core9.reasons.iter().any(|reason| matches!(
        reason,
        arkts_lsp::analysis::sdk_surface::ApplicabilityReason::ProtectionIgnored { .. }
    )));
}

#[test]
fn switching_product_or_target_moves_the_answer_and_context() {
    let facts = ProjectFacts::new();
    let fixture = Fixture::new(facts.project());
    let default_context = fixture.context(&facts, &selection());
    let core11 = fixture.evaluate("core11", &default_context, &ProtectionFacts::default());
    assert_eq!(core11.verdict, ApplicabilityVerdict::Conditional);

    let mut product = facts.clone();
    product.extra_products.insert(
        "tablet".to_owned(),
        ProductEffectiveContext {
            build_option: BTreeMap::new(),
            sdk: versions(Some("5.0.0(10)"), Some("5.0.0(9)"), None),
            bundle_type: Some("app".to_owned()),
            runtime_os: Some("HarmonyOS".to_owned()),
            compatible_stage: None,
            ark_ts_version: None,
        },
    );
    let mut product_selection = selection();
    product_selection.product = Some("tablet".to_owned());
    let product_context = fixture.context(&product, &product_selection);
    let core11 = fixture.evaluate("core11", &product_context, &ProtectionFacts::default());
    assert_eq!(core11.verdict, ApplicabilityVerdict::NotAvailable);
    assert_eq!(
        core11.compile,
        CompileBoundary::Excluded {
            since: level(11),
            compile: level(10),
        }
    );
    assert_ne!(default_context.id(), product_context.id());

    let mut target = facts.clone();
    target
        .targets
        .insert("tablet".to_owned(), Some(vec!["tablet".to_owned()]));
    let mut target_selection = selection();
    target_selection.target = Some("tablet".to_owned());
    let target_context = fixture.context(&target, &target_selection);
    assert_eq!(target_context.targets, ["tablet"]);
    assert_ne!(default_context.id(), target_context.id());
    let core11 = fixture.evaluate("core11", &target_context, &ProtectionFacts::default());
    assert_eq!(
        core11.verdict,
        ApplicabilityVerdict::Conditional,
        "a target switch changes the context and source selection, not the API level"
    );
}

#[test]
fn context_identity_covers_every_selected_dimension() {
    let fixture = Fixture::new(ProjectFacts::new().project());
    let base_facts = ProjectFacts::new();
    let base = fixture.context(&base_facts, &selection());
    let same = fixture.context(&base_facts, &selection());
    assert_eq!(base.id(), same.id(), "identical facts share one id");

    let mut variants = Vec::new();

    let mut product = base_facts.clone();
    let mut tablet_product = product.product();
    tablet_product.sdk = versions(Some("5.0.0(12)"), Some("5.0.0(11)"), None);
    product
        .extra_products
        .insert("tablet".to_owned(), tablet_product);
    let mut product_selection = selection();
    product_selection.product = Some("tablet".to_owned());
    variants.push(fixture.context(&product, &product_selection));

    let mut target = base_facts.clone();
    target
        .targets
        .insert("tablet".to_owned(), Some(vec!["tablet".to_owned()]));
    let mut target_selection = selection();
    target_selection.target = Some("tablet".to_owned());
    variants.push(fixture.context(&target, &target_selection));

    let mut build_mode = selection();
    build_mode.build_mode = Some("release".to_owned());
    variants.push(fixture.context(&base_facts, &build_mode));

    for mutate in [
        |facts: &mut ProjectFacts| facts.compile = Some("14".to_owned()),
        |facts: &mut ProjectFacts| facts.compatible = Some("9".to_owned()),
        |facts: &mut ProjectFacts| facts.target_sdk = Some("10".to_owned()),
        |facts: &mut ProjectFacts| facts.bundle = Some("atomicService".to_owned()),
        |facts: &mut ProjectFacts| facts.runtime = Some("OpenHarmony".to_owned()),
        |facts: &mut ProjectFacts| {
            facts.extra_products.insert("default".to_owned(), {
                let mut product = facts.product();
                product.compatible_stage = Some("beta2".to_owned());
                product
            });
        },
        |facts: &mut ProjectFacts| facts.devices = vec!["phone".to_owned()],
        |facts: &mut ProjectFacts| facts.compatibility = Some("error".to_owned()),
        |facts: &mut ProjectFacts| {
            facts.extra_options.insert(
                "arkOptions".to_owned(),
                "{\"autoLazyImport\":true}".to_owned(),
            );
        },
        |facts: &mut ProjectFacts| facts.config_digest = "repaired".to_owned(),
    ] {
        let mut facts = base_facts.clone();
        mutate(&mut facts);
        variants.push(fixture.context(&facts, &selection()));
    }

    let sdk_other = {
        let io = Arc::new(MemLoaderIo::new());
        io.add_file(SDK_PKG, SDK_PKG_TEXT)
            .add_file(SDK_DTS, SDK_DTS_TEXT)
            .add_file(PHONE_DEVICE, PHONE_TEXT)
            .add_file(TABLET_DEVICE, TABLET_TEXT)
            .add_file(WATCH_DEVICE, WATCH_TEXT);
        SdkModel::load(io.as_ref(), PathBuf::from("/applicability/other-sdk"))
    };
    let snapshot = fixture.snapshot();
    variants.push(ApplicabilityContext::from_project(
        &snapshot.project,
        &sdk_other,
        "entry",
        &selection(),
    ));

    for (index, variant) in variants.iter().enumerate() {
        assert_ne!(
            base.id(),
            variant.id(),
            "a selected-dimension change at index {index} must move the context id; base compile {:?}, variant compile {:?}, variant {variant:?}",
            base.compile,
            variant.compile
        );
    }
}

#[test]
fn cache_is_single_flight_and_does_not_cross_contexts() {
    let facts = ProjectFacts::new();
    let fixture = Fixture::new(facts.project());
    let context_a = fixture.context(&facts, &selection());
    let mut tablet = facts.clone();
    tablet.devices = vec!["tablet".to_owned()];
    let context_b = fixture.context(&tablet, &selection());

    let cache = ApplicabilityCache::new(8);
    let snapshot = fixture.snapshot();
    let graph = ModuleGraph::new(&snapshot);
    let surface = SdkSurface::new(&snapshot, &graph);
    let module = graph
        .load(Path::new(SDK_DTS))
        .expect("the SDK module loads");
    let phone_only = surface
        .resolve_name_in(&module, "phoneOnly")
        .expect("phoneOnly resolves");

    let first = surface.decl_applicability_cached(
        &cache,
        &phone_only,
        &context_a,
        &ProtectionFacts::default(),
    );
    let second = surface.decl_applicability_cached(
        &cache,
        &phone_only,
        &context_a,
        &ProtectionFacts::default(),
    );
    assert!(Arc::ptr_eq(&first, &second), "a hot answer is reused");
    assert_eq!(cache.len(), 1);
    assert_eq!(first.verdict, ApplicabilityVerdict::Conditional);

    let other = surface.decl_applicability_cached(
        &cache,
        &phone_only,
        &context_b,
        &ProtectionFacts::default(),
    );
    assert!(!Arc::ptr_eq(&first, &other));
    assert_eq!(cache.len(), 2);
    assert_eq!(other.verdict, ApplicabilityVerdict::NotAvailable);

    let sample = first.clone();
    let computed = Arc::new(AtomicUsize::new(0));
    let identity = first.declaration.clone();
    let context_c = {
        let mut facts = facts.clone();
        facts.config_digest = "concurrent".to_owned();
        fixture.context(&facts, &selection())
    };
    std::thread::scope(|scope| {
        let mut handles = Vec::new();
        for _ in 0..8 {
            let cache = &cache;
            let identity = identity.clone();
            let context = context_c.clone();
            let sample = sample.clone();
            let computed = Arc::clone(&computed);
            handles.push(scope.spawn(move || {
                cache.get_or_compute(&identity, &context, &ProtectionFacts::default(), || {
                    computed.fetch_add(1, Ordering::SeqCst);
                    (*sample).clone()
                })
            }));
        }
        let answers: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().expect("the cache worker joins"))
            .collect();
        for answer in &answers {
            assert!(Arc::ptr_eq(answer, &answers[0]));
        }
        assert_eq!(
            computed.load(Ordering::SeqCst),
            1,
            "a concurrent cold miss computes once"
        );
    });
}

#[test]
fn missing_facts_are_unknown_and_repair_recomputes() {
    let facts = ProjectFacts::new();
    let fixture = Fixture::new(facts.project());
    let snapshot = fixture.snapshot();
    let detached = ProjectModel::detached(Path::new(ROOT));
    let detached_context =
        ApplicabilityContext::from_project(&detached, &snapshot.sdk, "entry", &selection());
    assert!(detached_context.has_blocking_problem());
    let core9 = fixture.evaluate("core9", &detached_context, &ProtectionFacts::default());
    assert_eq!(
        core9.verdict,
        ApplicabilityVerdict::Unknown,
        "detached context is insufficient, not definitely unavailable"
    );
    let mut missing = facts.clone();
    missing.compatible = None;
    let missing_context = fixture.context(&missing, &selection());
    let core9 = fixture.evaluate("core9", &missing_context, &ProtectionFacts::default());
    assert_eq!(core9.verdict, ApplicabilityVerdict::Unknown);
    assert!(
        missing_context
            .problems
            .iter()
            .any(|problem| problem.kind == ApplicabilityProblemKind::MissingCompatibleSdk)
    );

    let mut missing_compile = facts.clone();
    missing_compile.compile = None;
    let missing_compile_context = fixture.context(&missing_compile, &selection());
    let core9 = fixture.evaluate(
        "core9",
        &missing_compile_context,
        &ProtectionFacts::default(),
    );
    assert_eq!(
        core9.verdict,
        ApplicabilityVerdict::Available,
        "the loaded SDK metadata supplies the compile level DevEco uses"
    );
    assert_eq!(
        core9.compile,
        CompileBoundary::Satisfied {
            since: ApiVersion {
                major: 9,
                minor: 0,
                patch: 0
            }
        }
    );
    let empty_context = ApplicabilityContext::from_project(
        &missing_compile.project(),
        &SdkModel::empty(),
        "entry",
        &selection(),
    );
    assert!(
        empty_context
            .problems
            .iter()
            .any(|problem| problem.kind == ApplicabilityProblemKind::MissingCompileSdk)
    );

    let repaired = fixture.context(&facts, &selection());
    let core9 = fixture.evaluate("core9", &repaired, &ProtectionFacts::default());
    assert_eq!(core9.verdict, ApplicabilityVerdict::Available);
    assert_eq!(
        missing_compile_context.id(),
        repaired.id(),
        "the SDK-derived level and the explicit identical level are one context"
    );
    assert_ne!(empty_context.id(), repaired.id());

    let mut unknown_product = selection();
    unknown_product.product = Some("does-not-exist".to_owned());
    let unknown = fixture.context(&facts, &unknown_product);
    assert!(
        unknown
            .problems
            .iter()
            .any(|problem| problem.kind == ApplicabilityProblemKind::UnknownProduct)
    );
    let core9 = fixture.evaluate("core9", &unknown, &ProtectionFacts::default());
    assert_eq!(core9.verdict, ApplicabilityVerdict::Unknown);

    let mut ambiguous = facts.clone();
    ambiguous
        .extra_products
        .insert("default".to_owned(), facts.product());
    let ambiguous_project = ambiguous.project();
    let mut duplicate_products = (*ambiguous_project).clone();
    duplicate_products.products.push(ProductModel {
        name: "default".to_owned(),
        modules: Vec::new(),
    });
    let snapshot = fixture.snapshot();
    let ambiguous_context = ApplicabilityContext::from_project(
        &duplicate_products,
        &snapshot.sdk,
        "entry",
        &selection(),
    );
    assert!(
        ambiguous_context
            .problems
            .iter()
            .any(|problem| { problem.kind == ApplicabilityProblemKind::AmbiguousProduct })
    );
    let core9 = fixture.evaluate("core9", &ambiguous_context, &ProtectionFacts::default());
    assert_eq!(core9.verdict, ApplicabilityVerdict::Unknown);
}

#[test]
fn a_corrupt_project_manifest_fails_discovery_instead_of_guessing() {
    let temp = tempfile::tempdir().expect("a temporary project");
    let root = temp.path();
    fs::create_dir_all(root.join("entry/src/main/ets")).expect("the module tree");
    fs::write(
        root.join("entry/src/main/module.json5"),
        "{ module: { name: 'entry', deviceTypes: ['phone'] } }",
    )
    .expect("the module manifest");
    fs::write(root.join("build-profile.json5"), "{ modules: [").expect("a corrupt profile");
    let result = ProjectModel::discover(root);
    assert!(
        result.is_err(),
        "a corrupt build-profile must fail discovery, not become an empty context"
    );
}

#[test]
fn evaluation_reads_no_new_input_after_the_snapshot_exists() {
    let fixture = Fixture::new(ProjectFacts::new().project());
    let context = fixture.context(&ProjectFacts::new(), &selection());
    let before = fixture.io.read_count();
    let core9 = fixture.evaluate("core9", &context, &ProtectionFacts::default());
    assert_eq!(core9.verdict, ApplicabilityVerdict::Available);
    assert_eq!(
        fixture.io.read_count(),
        before,
        "a preloaded snapshot answers applicability without provider reads"
    );
}
