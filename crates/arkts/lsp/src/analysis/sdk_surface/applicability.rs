//! Project-context **API applicability** for one SDK declaration.
//!
//! # What this module owns
//!
//! [`DeclAnnotations`](super::DeclAnnotations) keeps the SDK's raw marker facts
//! and [`DeclAnnotations::support`](super::DeclAnnotations::support) answers one
//! question for one declaration, API level and device. It deliberately knows
//! nothing about the project. This module owns the missing half: the selected
//! module/product/target context, the compile / minimum-compatible / target SDK
//! boundaries, the module's whole device set, the atomic-service rule from
//! and the control-flow protection facts a consumer
//! passes in.
//!
//! The output is [`DeclarationApplicability`]: protocol-free data with one
//! dimension per decision and a combined [`ApplicabilityVerdict`]. It is
//! neither an LSP type nor a diagnostic; completion, hover and diagnostics
//! consume it later.
//!
//! # Three SDK levels, three different meanings
//!
//! * `compileSdkVersion` is the **existence/compile boundary**. A declaration
//!   whose selected block starts above the compile level does not exist in the
//!   SDK being compiled. An unreadable level is [`ApplicabilityVerdict::Unknown`],
//!   never "not available".
//! * `compatibleSdkVersion` is the **minimum runtime** boundary. A declaration
//!   starting above it is a compatibility risk. The vendor documents
//!   `strictMode.apiCompatibilityCheck` as `warn` (the default) or `error`;
//!   `warn` keeps the API conditionally usable, `error` makes the build fail.
//!   The setting is the only source of that severity; an unknown value is a
//!   context problem, never silently `warn`.
//! * `targetSdkVersion` is the **behaviour baseline**, not an existence gate.
//!   An API that starts after the target level still exists; its newer
//!   behaviour contract is simply not selected. The result records
//!   [`TargetBehavior::Before`] instead of pretending the API is unavailable.
//!
//! Version comparison reuses [`ApiVersion`](super::ApiVersion) and its
//! `(major, minor, patch)` ordering, so `5.0.0(9)` sorts below `5.0.0(10)` and
//! `12` is not a prefix of `1`.
//!
//! # Devices are a set, never a union
//!
//! A module's `deviceTypes` selects several devices. The SDK's own
//! `api/device-define/*.json` mapping decides each device's SysCaps, and
//! [`DeclAnnotations::support`](super::DeclAnnotations::support) decides the
//! declaration for that device. The aggregate distinguishes
//! [`DeviceAggregate::All`], [`DeviceAggregate::Partial`],
//! [`DeviceAggregate::None`] and [`DeviceAggregate::Unknown`]; "available on
//! one of two" is never reported as available. A device the SDK does not
//! declare and a missing mapping are unknown, not unsupported.
//!
//! # Context identity
//!
//! [`ApplicabilityContextId`] is a SHA-256 over every project fact the answer
//! depends on: module, product, target(s), build mode, the three SDK levels,
//! the compatible-SDK stage, bundle type, runtime OS, the selected device set,
//! app model, the compatibility-check setting, the product's canonical compiler
//! options, the SDK model's identity, the device capability mapping's content
//! generation and the project's config digest. It is **not** keyed by the project root or the
//! SDK path alone. [`ApplicabilityCache`] is a bounded, project-owned cache
//! keyed by that id, the declaration identity and the protection fingerprint;
//! raw annotation facts stay shareable, while a
//! project-filtered answer never crosses a context.
//!
//! # Protection is narrow by design
//!
//! Only the forms the pinned vendor checker actually understands are
//! recognised:
//!
//! * a version comparison in the **then** branch of an `if`, comparing a
//!   device-info field with a numeric version using `>`, `>=`, `==` or `===`;
//! * a `canIUse("<syscap>")` condition in the **then** branch;
//! * an `@SuppressWarnings` annotation carrying
//!   `SuppressWarningsType.COMPATIBILITY` or `SuppressWarningsType.SYSCAP`
//!   (the annotation itself exists from API 23).
//!
//! The caller states the control-flow reach it proved:
//! [`GuardReach::Guarded`] means every path to the use goes through the true
//! branch, [`GuardReach::Unguarded`] means the use is in the opposite branch,
//! and [`GuardReach::Lost`] means the guard does not dominate the use. Any
//! other shape is listed in [`ProtectionFacts::unrecognized`] and never treated
//! as proof. A guard mitigates a runtime risk; it never moves the compile
//! boundary and never turns an unknown fact into a positive one. `@SuppressWarnings`
//! suppresses the vendor diagnostic/severity; it is not runtime proof either.
//!
//! # No IO
//!
//! Context construction reads only the already-discovered [`ProjectModel`], the
//! already-loaded [`SdkModel`] and the request. Evaluation reads the snapshot's
//! parsed declarations and device mapping. No query-time filesystem read is
//! introduced, and the same frozen inputs produce the same id and answer.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};

use sha2::Digest;

use hapx_project::config::{ProductSelection, SelectionRequest};
use hapx_project::target_selection;

use crate::project::model::{ModuleEffectiveContext, ProjectModel};
use crate::resolution::sdk::{DeviceCapabilityMap, DeviceLookup, SdkModel};

use super::SdkSurface;
use super::annotations::{ApiVersion, AppModel, DeclIdentity, Support, Unknown, Unsupported};
use super::atomic::{
    AtomicServiceAssessment, AtomicServiceBundle, AtomicServiceEligibility, AtomicServiceProject,
    AtomicServiceRefusal, AtomicServiceRuntime, AtomicServiceUnknown,
};
use super::model::SurfaceDecl;

/// The build-profile field that sets the compatibility-check severity.
pub const API_COMPATIBILITY_CHECK_FIELD: &str = "strictMode.apiCompatibilityCheck";

/// The vendor-documented default severity when the field is absent.
pub const DEFAULT_API_COMPATIBILITY_CHECK: CompatibilitySeverity = CompatibilitySeverity::Warning;

/// The severity the vendor build emits for an API whose start is above
/// `compatibleSdkVersion`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CompatibilitySeverity {
    /// `warn`: the call builds, with a warning.
    Warning,
    /// `error`: the call fails the build.
    Error,
}

impl CompatibilitySeverity {
    /// Read the one documented spelling; `None` for anything else.
    pub fn parse(text: &str) -> Option<CompatibilitySeverity> {
        match text {
            "warn" => Some(CompatibilitySeverity::Warning),
            "error" => Some(CompatibilitySeverity::Error),
            _ => None,
        }
    }

    /// The spelling the build profile uses.
    pub fn as_str(self) -> &'static str {
        match self {
            CompatibilitySeverity::Warning => "warn",
            CompatibilitySeverity::Error => "error",
        }
    }
}

/// The project's `strictMode.apiCompatibilityCheck` value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompatibilityCheck {
    /// The field is absent: the vendor default applies.
    Default,
    /// The field states a recognised value.
    Configured(CompatibilitySeverity),
    /// The field is present but unreadable; a context problem is recorded.
    Unknown {
        value: Option<String>,
        reason: String,
    },
}

impl CompatibilityCheck {
    /// The severity a build would use, when the setting is readable.
    pub fn severity(&self) -> Option<CompatibilitySeverity> {
        match self {
            CompatibilityCheck::Default => Some(DEFAULT_API_COMPATIBILITY_CHECK),
            CompatibilityCheck::Configured(severity) => Some(*severity),
            CompatibilityCheck::Unknown { .. } => None,
        }
    }
}

/// Why a project's applicability context is incomplete.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ApplicabilityProblemKind {
    UnknownModule,
    UnknownProduct,
    AmbiguousProduct,
    UnknownTarget,
    /// The request names a build mode `app.buildModeSet` does not declare.
    UnknownBuildMode,
    NoProducts,
    MissingProductFacts,
    MissingCompileSdk,
    MissingCompatibleSdk,
    InvalidSdkVersion,
    MissingDeviceTypes,
    InvalidCompatibilityCheck,
}

impl ApplicabilityProblemKind {
    /// A stable machine-readable code the future diagnostic layer can adopt.
    pub fn code(self) -> &'static str {
        match self {
            ApplicabilityProblemKind::UnknownModule => "applicability-unknown-module",
            ApplicabilityProblemKind::UnknownProduct => "applicability-unknown-product",
            ApplicabilityProblemKind::AmbiguousProduct => "applicability-ambiguous-product",
            ApplicabilityProblemKind::UnknownTarget => "applicability-unknown-target",
            ApplicabilityProblemKind::UnknownBuildMode => "applicability-unknown-build-mode",
            ApplicabilityProblemKind::NoProducts => "applicability-no-products",
            ApplicabilityProblemKind::MissingProductFacts => "applicability-missing-product-facts",
            ApplicabilityProblemKind::MissingCompileSdk => "applicability-missing-compile-sdk",
            ApplicabilityProblemKind::MissingCompatibleSdk => {
                "applicability-missing-compatible-sdk"
            }
            ApplicabilityProblemKind::InvalidSdkVersion => "applicability-invalid-sdk-version",
            ApplicabilityProblemKind::MissingDeviceTypes => "applicability-missing-device-types",
            ApplicabilityProblemKind::InvalidCompatibilityCheck => {
                "applicability-invalid-compatibility-check"
            }
        }
    }

    /// Whether this problem prevents a definite answer.
    pub fn is_blocking(self) -> bool {
        true
    }
}

/// One specific reason the context cannot decide.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplicabilityProblem {
    pub kind: ApplicabilityProblemKind,
    pub detail: String,
}

impl ApplicabilityProblem {
    fn new(kind: ApplicabilityProblemKind, detail: impl Into<String>) -> ApplicabilityProblem {
        ApplicabilityProblem {
            kind,
            detail: detail.into(),
        }
    }
}

/// A stable identity for one project applicability context.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ApplicabilityContextId(String);

impl ApplicabilityContextId {
    /// The hex digest.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ApplicabilityContextId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// The project facts one applicability answer is computed against.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplicabilityContext {
    pub module: String,
    pub product: Option<String>,
    /// The explicitly requested target, when the caller named one.
    pub requested_target: Option<String>,
    /// The targets the selected product activates, sorted.
    pub targets: Vec<String>,
    pub build_mode: Option<String>,
    pub compile: Option<ApiVersion>,
    pub compatible: Option<ApiVersion>,
    /// `products[].compatibleSdkVersionStage`, kept verbatim. It is part of the
    /// context identity; the shared model has no vendor stage-ordering table,
    /// so this layer never invents a stage comparison.
    pub compatible_stage: Option<String>,
    pub target_sdk: Option<ApiVersion>,
    pub bundle: AtomicServiceBundle,
    pub runtime_os: AtomicServiceRuntime,
    /// The selected module's `deviceTypes`, sorted and deduplicated.
    pub devices: Vec<String>,
    pub app_model: Option<AppModel>,
    pub compatibility_check: CompatibilityCheck,
    /// The selected product's declared `buildOption`, canonical JSON per key.
    pub compiler_options: BTreeMap<String, String>,
    pub sdk_identity: String,
    pub capability_generation: String,
    pub config_digest: String,
    pub problems: Vec<ApplicabilityProblem>,
    id: ApplicabilityContextId,
}

impl ApplicabilityContext {
    /// Build the context for `module` from an already-discovered project and an
    /// already-loaded SDK. No IO is performed and every missing fact is named
    /// in [`problems`](Self::problems).
    pub fn from_project(
        project: &ProjectModel,
        sdk: &SdkModel,
        module: &str,
        selection: &SelectionRequest,
    ) -> ApplicabilityContext {
        let mut problems = Vec::new();
        let declared_products: Vec<String> = project
            .products
            .iter()
            .map(|product| product.name.clone())
            .collect();
        let product_selection =
            ProductSelection::resolve(&declared_products, selection.product.as_deref());
        if let Some(error) = &product_selection.error {
            problems.push(ApplicabilityProblem::new(
                match error {
                    hapx_project::config::SelectionError::UnknownProduct { .. } => {
                        ApplicabilityProblemKind::UnknownProduct
                    }
                    hapx_project::config::SelectionError::AmbiguousProduct { .. } => {
                        ApplicabilityProblemKind::AmbiguousProduct
                    }
                    _ => ApplicabilityProblemKind::UnknownProduct,
                },
                error.message(),
            ));
        }
        let product = product_selection.selected().map(str::to_owned);
        let product_facts = product
            .as_ref()
            .and_then(|name| project.effective.products.get(name));
        if product.is_some() && product_facts.is_none() {
            problems.push(ApplicabilityProblem::new(
                ApplicabilityProblemKind::MissingProductFacts,
                format!(
                    "the selected product `{}` has no retained effective facts",
                    product.as_deref().unwrap_or_default()
                ),
            ));
        }
        let product_sdk = product_facts
            .map(|facts| &facts.sdk)
            .unwrap_or(&project.sdk);
        let project_compile = read_sdk_level(
            product_sdk.compile.as_deref(),
            "compileSdkVersion",
            &mut problems,
        );
        // DevEco's project setup owns the selected SDK and derives the compile
        // level from its `sdk-pkg.json`. A project may omit the redundant
        // `compileSdkVersion` field. The loaded SDK is the frozen fallback the
        // reference server's project setup uses; without SDK metadata the
        // answer remains unknown.
        let compile = project_compile.or_else(|| {
            sdk.compile_sdk_level().map(|major| ApiVersion {
                major,
                minor: 0,
                patch: 0,
            })
        });
        if compile.is_none() {
            problems.push(ApplicabilityProblem::new(
                ApplicabilityProblemKind::MissingCompileSdk,
                "neither the project nor the loaded SDK states a readable compile SDK level",
            ));
        }
        let compatible = read_sdk_level(
            product_sdk.compatible.as_deref(),
            "compatibleSdkVersion",
            &mut problems,
        );
        if compatible.is_none() {
            problems.push(ApplicabilityProblem::new(
                ApplicabilityProblemKind::MissingCompatibleSdk,
                "the project states no readable compatibleSdkVersion",
            ));
        }
        let target_sdk = read_sdk_level(
            product_sdk.target.as_deref(),
            "targetSdkVersion",
            &mut problems,
        );
        let bundle = bundle_type(
            product_facts.and_then(|facts| facts.bundle_type.as_deref()),
            project.effective.app.bundle_type.as_deref(),
        );
        let runtime_os = runtime_os(product_facts.and_then(|facts| facts.runtime_os.as_deref()));
        let compatibility_check =
            compatibility_check(product_facts.map(|facts| &facts.build_option));
        if let CompatibilityCheck::Unknown { value, reason } = &compatibility_check {
            problems.push(ApplicabilityProblem::new(
                ApplicabilityProblemKind::InvalidCompatibilityCheck,
                format!(
                    "`{API_COMPATIBILITY_CHECK_FIELD}` = {} is not readable: {reason}",
                    value.as_deref().unwrap_or("<missing>")
                ),
            ));
        }
        let module_facts = project.effective.modules.get(module);
        if module_facts.is_none() {
            problems.push(ApplicabilityProblem::new(
                ApplicabilityProblemKind::UnknownModule,
                format!("the project declares no module `{module}`"),
            ));
        }
        let device_types = module_facts
            .map(|facts| facts.device_types.clone())
            .unwrap_or_default();
        if device_types.is_empty() && module_facts.is_some() {
            problems.push(ApplicabilityProblem::new(
                ApplicabilityProblemKind::MissingDeviceTypes,
                format!("module `{module}` states no deviceTypes"),
            ));
        }
        let requested_target = selection.target.clone();
        let targets = select_targets(
            module_facts,
            product.as_deref(),
            requested_target.as_deref(),
            &mut problems,
        );
        if let Some(build_mode) = selection.build_mode.clone()
            && !project
                .effective
                .build_modes
                .iter()
                .any(|declared| declared == &build_mode)
        {
            // A build mode is a declared vocabulary, not a free-form string:
            // the model now retains `app.buildModeSet[].name`, so a selection
            // either names one of those declarations or is an explicit,
            // blocking unknown. The model reads no analysis fact from a mode
            // (the vendor binds build options to it, not SDK availability), so
            // a declared mode changes identity — never content.
            let declared = if project.effective.build_modes.is_empty() {
                "the project declares no app.buildModeSet".to_owned()
            } else {
                format!(
                    "declared build modes: {}",
                    project.effective.build_modes.join(", ")
                )
            };
            problems.push(ApplicabilityProblem::new(
                ApplicabilityProblemKind::UnknownBuildMode,
                format!("build mode `{build_mode}` is not declared ({declared})"),
            ));
        }
        let compiler_options = product_facts
            .map(|facts| facts.build_option.clone())
            .unwrap_or_default();
        let mut context = ApplicabilityContext {
            module: module.to_owned(),
            product,
            requested_target,
            targets,
            build_mode: selection.build_mode.clone(),
            compile,
            compatible,
            compatible_stage: product_facts.and_then(|facts| facts.compatible_stage.clone()),
            target_sdk,
            bundle,
            runtime_os,
            devices: device_types,
            app_model: None,
            compatibility_check,
            compiler_options,
            sdk_identity: sdk.identity().to_owned(),
            capability_generation: sdk.device_capabilities().generation().to_owned(),
            config_digest: project.config_digest.clone(),
            problems,
            id: ApplicabilityContextId(String::new()),
        };
        context.id = context.compute_id();
        context
    }

    /// The context's stable identity (see the module docs).
    pub fn id(&self) -> &ApplicabilityContextId {
        &self.id
    }

    /// Whether any context problem prevents a definite answer.
    pub fn has_blocking_problem(&self) -> bool {
        self.problems
            .iter()
            .any(|problem| problem.kind.is_blocking())
    }

    /// The atomic-service project facts derived from this context.
    pub fn atomic_project(&self) -> AtomicServiceProject {
        AtomicServiceProject {
            bundle: self.bundle,
            runtime_os: self.runtime_os,
            compile_level: self.compile,
            compatible_level: self.compatible,
        }
    }

    fn compute_id(&self) -> ApplicabilityContextId {
        let mut hasher = sha2::Sha256::new();
        hasher.update(b"arkts-lsp:applicability-context:v1\0");
        push_text(&mut hasher, &self.module);
        match self.product.as_deref() {
            Some(value) => {
                push_text(&mut hasher, "\u{1}");
                push_text(&mut hasher, value);
            }
            None => push_text(&mut hasher, "\u{0}"),
        }
        match self.requested_target.as_deref() {
            Some(value) => {
                push_text(&mut hasher, "\u{1}");
                push_text(&mut hasher, value);
            }
            None => push_text(&mut hasher, "\u{0}"),
        }
        hasher.update((self.targets.len() as u64).to_le_bytes());
        for target in &self.targets {
            push_text(&mut hasher, target);
        }
        match self.build_mode.as_deref() {
            Some(value) => {
                push_text(&mut hasher, "\u{1}");
                push_text(&mut hasher, value);
            }
            None => push_text(&mut hasher, "\u{0}"),
        }
        push_version(&mut hasher, self.compile);
        push_version(&mut hasher, self.compatible);
        match self.compatible_stage.as_deref() {
            Some(value) => {
                push_text(&mut hasher, "\u{1}");
                push_text(&mut hasher, value);
            }
            None => push_text(&mut hasher, "\u{0}"),
        }
        push_version(&mut hasher, self.target_sdk);
        push_text(&mut hasher, &format!("{:?}", self.bundle));
        push_text(&mut hasher, &format!("{:?}", self.runtime_os));
        hasher.update((self.devices.len() as u64).to_le_bytes());
        for device in &self.devices {
            push_text(&mut hasher, device);
        }
        push_text(&mut hasher, &format!("{:?}", self.app_model));
        push_text(&mut hasher, &format!("{:?}", self.compatibility_check));
        hasher.update((self.compiler_options.len() as u64).to_le_bytes());
        for (key, value) in &self.compiler_options {
            push_text(&mut hasher, key);
            push_text(&mut hasher, value);
        }
        push_text(&mut hasher, &self.sdk_identity);
        push_text(&mut hasher, &self.capability_generation);
        push_text(&mut hasher, &self.config_digest);
        ApplicabilityContextId(format!("{:x}", hasher.finalize()))
    }
}

fn push_text(hasher: &mut sha2::Sha256, value: &str) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

fn push_version(hasher: &mut sha2::Sha256, value: Option<ApiVersion>) {
    match value {
        Some(version) => push_text(
            hasher,
            &format!("{}.{}.{}", version.major, version.minor, version.patch),
        ),
        None => push_text(hasher, "\u{0}"),
    }
}

fn read_sdk_level(
    text: Option<&str>,
    field: &str,
    problems: &mut Vec<ApplicabilityProblem>,
) -> Option<ApiVersion> {
    let text = text?;
    match ApiVersion::parse(text) {
        Some(version) => Some(version),
        None => {
            problems.push(ApplicabilityProblem::new(
                ApplicabilityProblemKind::InvalidSdkVersion,
                format!("`{field}` = `{text}` is not a readable SDK version"),
            ));
            None
        }
    }
}

fn bundle_type(product: Option<&str>, app: Option<&str>) -> AtomicServiceBundle {
    let value = product.or(app);
    match value {
        Some("atomicService") => AtomicServiceBundle::AtomicService,
        Some("app" | "shared" | "appService" | "appPlugin" | "skill") => {
            AtomicServiceBundle::Application
        }
        Some(_) => AtomicServiceBundle::Unknown("bundleType is not a recognised value"),
        None => AtomicServiceBundle::Unknown("the project states no bundleType"),
    }
}

fn runtime_os(product: Option<&str>) -> AtomicServiceRuntime {
    match product {
        Some("HarmonyOS") => AtomicServiceRuntime::HarmonyOs,
        Some("OpenHarmony") => AtomicServiceRuntime::OpenHarmony,
        Some(_) => AtomicServiceRuntime::Unknown("runtimeOS is not a recognised value"),
        None => AtomicServiceRuntime::Unknown("the project states no runtimeOS"),
    }
}

fn compatibility_check(build_option: Option<&BTreeMap<String, String>>) -> CompatibilityCheck {
    let Some(strict_mode) = build_option.and_then(|options| options.get("strictMode")) else {
        return CompatibilityCheck::Default;
    };
    let value: serde_json::Value = match serde_json::from_str(strict_mode) {
        Ok(value) => value,
        Err(error) => {
            return CompatibilityCheck::Unknown {
                value: Some(strict_mode.clone()),
                reason: format!("strictMode is not readable JSON: {error}"),
            };
        }
    };
    let Some(setting) = value.get("apiCompatibilityCheck") else {
        return CompatibilityCheck::Default;
    };
    let Some(text) = setting.as_str() else {
        return CompatibilityCheck::Unknown {
            value: Some(setting.to_string()),
            reason: "apiCompatibilityCheck is not a string".to_owned(),
        };
    };
    match CompatibilitySeverity::parse(text) {
        Some(severity) => CompatibilityCheck::Configured(severity),
        None => CompatibilityCheck::Unknown {
            value: Some(text.to_owned()),
            reason: format!("apiCompatibilityCheck must be `warn` or `error`, found `{text}`"),
        },
    }
}

fn select_targets(
    module: Option<&ModuleEffectiveContext>,
    product: Option<&str>,
    requested: Option<&str>,
    problems: &mut Vec<ApplicabilityProblem>,
) -> Vec<String> {
    let Some(module) = module else {
        return Vec::new();
    };
    if let Some(requested) = requested {
        if module.targets.contains_key(requested) {
            return vec![requested.to_owned()];
        }
        problems.push(ApplicabilityProblem::new(
            ApplicabilityProblemKind::UnknownTarget,
            format!(
                "the selected module declares no target `{requested}` (declared: [{}])",
                module
                    .targets
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ));
        return Vec::new();
    }
    let product = product.unwrap_or(target_selection::DEFAULT_PRODUCT);
    module
        .targets
        .iter()
        .filter(|(target, binding)| {
            target_selection::target_selected(target, binding.as_deref(), product, None)
        })
        .map(|(target, _)| target.clone())
        .collect()
}

/// Why one declaration cannot be used, produced by the compile boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompileBoundary {
    /// The declaration exists at the compile level.
    Satisfied { since: ApiVersion },
    /// No readable block exists at the compile level while every block states a
    /// version above it.
    Excluded {
        since: ApiVersion,
        compile: ApiVersion,
    },
    /// The facts cannot answer.
    Unknown(ApplicabilityUnknown),
}

/// Why the compatibility risk cannot be decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplicabilityUnknown {
    /// The declaration's annotation facts were truncated or corrupt.
    FactsIncomplete,
    /// The declaration has no leading documentation block.
    NoAnnotations,
    /// No block states a readable version at the asked level.
    NoBlockVersion { level: ApiVersion },
    /// The project states no readable compile level.
    CompileSdkMissing,
    /// The project states no readable compatible level.
    CompatibleSdkMissing,
    /// The compatibility-check setting is present but unreadable.
    CompatibilityCheckUnknown { reason: String },
    /// The project's device mapping does not declare one selected device.
    DeviceUndeclared { device: String },
    /// The project's device mapping is absent.
    NoDeviceMapping,
    /// A device's own mapping files were only partly read.
    DeviceIncomplete { device: String },
    /// The stage/FA marker needs an application model the context does not hold.
    AppModelUndeclared,
    /// The context has a blocking project-configuration problem.
    ContextProblem { detail: String },
}

impl fmt::Display for ApplicabilityUnknown {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApplicabilityUnknown::FactsIncomplete => {
                formatter.write_str("annotation facts incomplete")
            }
            ApplicabilityUnknown::NoAnnotations => {
                formatter.write_str("declaration has no annotation block")
            }
            ApplicabilityUnknown::NoBlockVersion { level } => {
                write!(
                    formatter,
                    "no readable block version at {}",
                    version_label(*level)
                )
            }
            ApplicabilityUnknown::CompileSdkMissing => {
                formatter.write_str("compileSdkVersion is missing")
            }
            ApplicabilityUnknown::CompatibleSdkMissing => {
                formatter.write_str("compatibleSdkVersion is missing")
            }
            ApplicabilityUnknown::CompatibilityCheckUnknown { reason } => {
                write!(formatter, "apiCompatibilityCheck is unreadable: {reason}")
            }
            ApplicabilityUnknown::DeviceUndeclared { device } => {
                write!(formatter, "the SDK does not declare device `{device}`")
            }
            ApplicabilityUnknown::NoDeviceMapping => {
                formatter.write_str("the SDK publishes no device mapping")
            }
            ApplicabilityUnknown::DeviceIncomplete { device } => {
                write!(
                    formatter,
                    "device `{device}` has unreadable device-define files"
                )
            }
            ApplicabilityUnknown::AppModelUndeclared => {
                formatter.write_str("the application model is not stated")
            }
            ApplicabilityUnknown::ContextProblem { detail } => formatter.write_str(detail),
        }
    }
}

/// The minimum-runtime compatibility assessment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CompatibilityRisk {
    /// The declaration starts at or below the minimum-compatible level.
    None {
        since: ApiVersion,
        compatible: ApiVersion,
    },
    /// The declaration starts above the minimum-compatible level.
    Risk {
        since: ApiVersion,
        compatible: ApiVersion,
        severity: CompatibilitySeverity,
        /// A recognised version guard covers the use.
        guarded: bool,
        /// A recognised `@SuppressWarnings` annotation suppresses the severity.
        suppressed: bool,
    },
    /// The risk cannot be decided from the available facts.
    Unknown(ApplicabilityUnknown),
}

/// The target-level behaviour baseline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetBehavior {
    /// The target level includes the declaration's own start.
    AtOrAfter {
        since: ApiVersion,
        target: ApiVersion,
        /// The target level was derived from `compileSdkVersion` because the
        /// project states none (the vendor-documented default).
        derived: bool,
    },
    /// The declaration exists but its newer behaviour contract is not the
    /// target's baseline. This is not an availability failure.
    Before {
        since: ApiVersion,
        target: ApiVersion,
        derived: bool,
    },
    /// The target level is not readable.
    Unknown(ApplicabilityUnknown),
}

/// One device's outcome.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceSupport {
    Available {
        since: ApiVersion,
    },
    Unavailable(Unsupported),
    Unknown(Unknown),
    /// A recognised `canIUse` guard covers the unavailable/unknown case; the
    /// use is conditional on the runtime probe.
    Guarded(Unsupported),
}

/// The whole selected device set's outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceAggregate {
    /// Every selected device supports the declaration.
    All,
    /// At least one selected device supports it and at least one does not (or
    /// is supported only under a probe).
    Partial,
    /// No selected device supports it.
    None,
    /// At least one selected device's fact is unknown and nothing proves any
    /// device unavailable.
    Unknown,
}

/// Per-device results for one declaration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceApplicability {
    pub selected: Vec<String>,
    pub outcomes: Vec<DeviceOutcome>,
    pub aggregate: DeviceAggregate,
}

impl DeviceApplicability {
    fn empty() -> DeviceApplicability {
        DeviceApplicability {
            selected: Vec::new(),
            outcomes: Vec::new(),
            aggregate: DeviceAggregate::Unknown,
        }
    }
}

/// One selected device and its answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceOutcome {
    pub device: String,
    pub support: DeviceSupport,
}

/// The combined verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApplicabilityVerdict {
    /// Usable on every selected device with no unresolved risk.
    Available,
    /// Usable only under a stated condition (a guard, a warning-level
    /// compatibility risk, a partial device set, or an atomic-service runtime
    /// risk).
    Conditional,
    /// Proved unusable.
    NotAvailable,
    /// The available facts cannot decide.
    Unknown,
}

/// One structured explanation of a dimension.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplicabilityReason {
    Available {
        since: ApiVersion,
        compile: ApiVersion,
    },
    CompileExcluded {
        since: ApiVersion,
        compile: ApiVersion,
    },
    CompileUnknown(ApplicabilityUnknown),
    CompatibilityRisk {
        since: ApiVersion,
        compatible: ApiVersion,
        severity: CompatibilitySeverity,
        guarded: bool,
        suppressed: bool,
    },
    CompatibilityUnknown(ApplicabilityUnknown),
    TargetBefore {
        since: ApiVersion,
        target: ApiVersion,
    },
    TargetUnknown(ApplicabilityUnknown),
    DeviceUnsupported {
        device: String,
        reason: Unsupported,
    },
    DeviceUnknown {
        device: String,
        reason: Unknown,
    },
    DeviceGuarded {
        device: String,
        reason: Unsupported,
    },
    AtomicServiceNotSupported(AtomicServiceRefusal),
    AtomicServiceSupportedSince {
        since: ApiVersion,
    },
    AtomicServiceUnknown(AtomicServiceUnknown),
    AtomicServiceRuntimeRisk {
        since: ApiVersion,
        compatible: ApiVersion,
    },
    NoSelectedDevices,
    ContextProblem {
        code: &'static str,
        detail: String,
    },
    ProtectionApplied {
        kind: ProtectionKind,
    },
    ProtectionIgnored {
        detail: String,
    },
}

/// The recognised protection forms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProtectionKind {
    VersionGuard,
    CapabilityGuard,
    CompatibilitySuppression,
    SysCapSuppression,
}

/// How a guard relates to the use the consumer is asking about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardReach {
    /// Every path to the use goes through the guard's true branch.
    Guarded,
    /// The use is reached when the guard is false, or outside the guarded
    /// branch.
    Unguarded,
    /// Control flow cannot prove the guard dominates the use.
    Lost,
}

/// A recognised version comparison around the use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionGuard {
    pub level: ApiVersion,
    pub reach: GuardReach,
}

/// A recognised `canIUse` probe around the use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapabilityGuard {
    pub capability: String,
    pub reach: GuardReach,
}

/// A recognised `@SuppressWarnings` annotation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Suppression {
    pub kind: ProtectionKind,
    /// The annotation's own start version (`@SuppressWarnings` is API 23).
    pub available_since: ApiVersion,
    pub reach: GuardReach,
}

/// The protection facts a consumer proved about one use.
///
/// The language server does not parse the source here: builds this
/// from the syntax and control-flow model and passes it in. An empty value is
/// the honest "no protection was found".
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProtectionFacts {
    pub version_guards: Vec<VersionGuard>,
    pub capability_guards: Vec<CapabilityGuard>,
    pub suppressions: Vec<Suppression>,
    /// Forms the consumer saw but could not classify; never treated as proof.
    pub unrecognized: Vec<String>,
}

impl ProtectionFacts {
    fn fingerprint(&self) -> String {
        let mut hasher = sha2::Sha256::new();
        hasher.update(b"arkts-lsp:applicability-protection:v1\0");
        for guard in &self.version_guards {
            hasher.update(
                format!(
                    "v:{:?}:{}.{}.{}",
                    guard.reach, guard.level.major, guard.level.minor, guard.level.patch
                )
                .as_bytes(),
            );
        }
        for guard in &self.capability_guards {
            hasher.update(format!("c:{:?}:{}", guard.reach, guard.capability).as_bytes());
        }
        for suppression in &self.suppressions {
            hasher.update(
                format!(
                    "s:{:?}:{:?}:{}.{}.{}",
                    suppression.kind,
                    suppression.reach,
                    suppression.available_since.major,
                    suppression.available_since.minor,
                    suppression.available_since.patch
                )
                .as_bytes(),
            );
        }
        for text in &self.unrecognized {
            hasher.update(format!("u:{text}").as_bytes());
        }
        format!("{:x}", hasher.finalize())
    }
}

/// What the protection facts did to the base answer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProtectionOutcome {
    /// True when a guarded version comparison covers the declaration's start.
    pub version_guarded: bool,
    /// The capability probes that cover a missing/unknown SysCap.
    pub capability_guarded: BTreeSet<String>,
    /// A compatibility suppression is in scope at the compile level.
    pub compatibility_suppressed: bool,
    /// A SysCap suppression is in scope at the compile level.
    pub syscap_suppressed: bool,
    /// Guard/suppression forms that were seen but not applied.
    pub ignored: Vec<String>,
}

/// The complete protocol-free answer for one declaration in one context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeclarationApplicability {
    pub declaration: DeclIdentity,
    pub verdict: ApplicabilityVerdict,
    pub compile: CompileBoundary,
    pub compatibility: CompatibilityRisk,
    pub target: TargetBehavior,
    pub devices: DeviceApplicability,
    pub atomic_service: AtomicServiceAssessment,
    pub protection: ProtectionOutcome,
    pub reasons: Vec<ApplicabilityReason>,
}

impl SdkSurface<'_, '_> {
    /// Compute the applicability of `decl` for `context`.
    ///
    /// All inputs are frozen project/SDK facts; this method performs no IO.
    pub fn decl_applicability(
        &self,
        decl: &SurfaceDecl,
        context: &ApplicabilityContext,
        protection: &ProtectionFacts,
    ) -> DeclarationApplicability {
        let declaration = DeclIdentity::of(decl);
        let atomic_service = self.decl_atomic_service_eligibility(decl, &context.atomic_project());
        let Some(facts) = self.decl_annotations(decl) else {
            return unavailable_result(
                declaration,
                ApplicabilityUnknown::FactsIncomplete,
                atomic_service,
            );
        };
        let mut reasons = Vec::new();
        for problem in &context.problems {
            reasons.push(ApplicabilityReason::ContextProblem {
                code: problem.kind.code(),
                detail: problem.detail.clone(),
            });
        }
        let compile = compile_boundary(&facts, context.compile);
        let api_since = match &compile {
            CompileBoundary::Satisfied { since } => Some(*since),
            CompileBoundary::Excluded { since, .. } => Some(*since),
            CompileBoundary::Unknown(_) => None,
        };
        let protection_outcome = protect(context, protection, &facts, api_since);
        let compatibility = compatibility_risk(context, &protection_outcome, api_since);
        let target = target_behavior(&facts, context);
        let devices = device_applicability(
            self.snapshot.sdk.device_capabilities(),
            &facts,
            context,
            protection,
        );
        let verdict = verdict(
            context,
            &compile,
            &compatibility,
            &target,
            &devices,
            &atomic_service,
        );
        explain(
            &mut reasons,
            context,
            Explanation {
                compile: &compile,
                compatibility: &compatibility,
                target: &target,
                devices: &devices,
                atomic: &atomic_service,
                protection: &protection_outcome,
            },
        );
        DeclarationApplicability {
            declaration,
            verdict,
            compile,
            compatibility,
            target,
            devices,
            atomic_service,
            protection: protection_outcome,
            reasons,
        }
    }

    /// [`decl_applicability`](Self::decl_applicability) through a project-owned
    /// cache. The cache key includes the context id and the protection
    /// fingerprint, so two projects, products, devices or guards never share a
    /// result; raw annotation facts remain shared by the snapshot.
    pub fn decl_applicability_cached(
        &self,
        cache: &ApplicabilityCache,
        decl: &SurfaceDecl,
        context: &ApplicabilityContext,
        protection: &ProtectionFacts,
    ) -> Arc<DeclarationApplicability> {
        let identity = DeclIdentity::of(decl);
        cache.get_or_compute(&identity, context, protection, || {
            self.decl_applicability(decl, context, protection)
        })
    }
}

fn unavailable_result(
    declaration: DeclIdentity,
    unknown: ApplicabilityUnknown,
    atomic_service: AtomicServiceAssessment,
) -> DeclarationApplicability {
    DeclarationApplicability {
        declaration,
        verdict: ApplicabilityVerdict::Unknown,
        compile: CompileBoundary::Unknown(unknown.clone()),
        compatibility: CompatibilityRisk::Unknown(unknown.clone()),
        target: TargetBehavior::Unknown(unknown.clone()),
        devices: DeviceApplicability::empty(),
        atomic_service,
        protection: ProtectionOutcome::default(),
        reasons: vec![
            ApplicabilityReason::CompileUnknown(unknown.clone()),
            ApplicabilityReason::CompatibilityUnknown(unknown.clone()),
            ApplicabilityReason::TargetUnknown(unknown),
        ],
    }
}

fn compile_boundary(
    facts: &super::DeclAnnotations,
    compile: Option<ApiVersion>,
) -> CompileBoundary {
    let Some(compile) = compile else {
        return CompileBoundary::Unknown(ApplicabilityUnknown::CompileSdkMissing);
    };
    if !facts.complete {
        return CompileBoundary::Unknown(ApplicabilityUnknown::FactsIncomplete);
    }
    if facts.blocks.is_empty() {
        return CompileBoundary::Unknown(ApplicabilityUnknown::NoAnnotations);
    }
    match facts.block_at(compile) {
        Some(index) => match facts.blocks[index].version {
            Some(since) => CompileBoundary::Satisfied { since },
            None => {
                CompileBoundary::Unknown(ApplicabilityUnknown::NoBlockVersion { level: compile })
            }
        },
        None => {
            let every_block_versioned = facts.blocks.iter().all(|block| block.version.is_some());
            if every_block_versioned {
                CompileBoundary::Excluded {
                    since: facts
                        .blocks
                        .iter()
                        .filter_map(|block| block.version)
                        .min()
                        .unwrap_or(compile),
                    compile,
                }
            } else {
                CompileBoundary::Unknown(ApplicabilityUnknown::NoBlockVersion { level: compile })
            }
        }
    }
}

fn compatibility_risk(
    context: &ApplicabilityContext,
    protection: &ProtectionOutcome,
    api_since: Option<ApiVersion>,
) -> CompatibilityRisk {
    let Some(compatible) = context.compatible else {
        return CompatibilityRisk::Unknown(ApplicabilityUnknown::CompatibleSdkMissing);
    };
    let Some(since) = api_since else {
        return CompatibilityRisk::Unknown(ApplicabilityUnknown::FactsIncomplete);
    };
    let severity = match context.compatibility_check.severity() {
        Some(severity) => severity,
        None => {
            return CompatibilityRisk::Unknown(ApplicabilityUnknown::CompatibilityCheckUnknown {
                reason: "the value is not `warn` or `error`".to_owned(),
            });
        }
    };
    if since <= compatible {
        return CompatibilityRisk::None { since, compatible };
    }
    let suppressed = protection.compatibility_suppressed;
    CompatibilityRisk::Risk {
        since,
        compatible,
        severity,
        guarded: protection.version_guarded,
        suppressed,
    }
}

fn target_behavior(
    facts: &super::DeclAnnotations,
    context: &ApplicabilityContext,
) -> TargetBehavior {
    let Some(since) = facts.blocks.iter().filter_map(|block| block.version).min() else {
        return TargetBehavior::Unknown(ApplicabilityUnknown::NoBlockVersion {
            level: context.compile.unwrap_or(ApiVersion {
                major: 0,
                minor: 0,
                patch: 0,
            }),
        });
    };
    let (target, derived) = match (context.target_sdk, context.compile) {
        (Some(target), _) => (target, false),
        (None, Some(compile)) => (compile, true),
        (None, None) => return TargetBehavior::Unknown(ApplicabilityUnknown::CompileSdkMissing),
    };
    if target < since {
        TargetBehavior::Before {
            since,
            target,
            derived,
        }
    } else {
        TargetBehavior::AtOrAfter {
            since,
            target,
            derived,
        }
    }
}

fn device_applicability(
    mapping: &DeviceCapabilityMap,
    facts: &super::DeclAnnotations,
    context: &ApplicabilityContext,
    protection: &ProtectionFacts,
) -> DeviceApplicability {
    let selected = context.devices.clone();
    if selected.is_empty() {
        return DeviceApplicability {
            selected,
            outcomes: Vec::new(),
            aggregate: DeviceAggregate::Unknown,
        };
    }
    let active_syscaps = active_syscaps(facts, context.compile);
    let guarded_syscaps: BTreeSet<&str> = protection
        .capability_guards
        .iter()
        .filter(|guard| guard.reach == GuardReach::Guarded)
        .map(|guard| guard.capability.as_str())
        .collect();
    let mut outcomes = Vec::with_capacity(selected.len());
    for device in &selected {
        let facts_for_device = match mapping.lookup(device) {
            DeviceLookup::Known(capabilities) => super::annotations::DeviceFacts::Known {
                device: device.as_str(),
                syscaps: capabilities.syscaps(),
            },
            DeviceLookup::Incomplete(capabilities) => super::annotations::DeviceFacts::Incomplete {
                device: device.as_str(),
                syscaps: capabilities.syscaps(),
            },
            DeviceLookup::Undeclared => {
                outcomes.push(DeviceOutcome {
                    device: device.clone(),
                    support: DeviceSupport::Unknown(Unknown::DeviceUndeclared {
                        device: device.clone(),
                    }),
                });
                continue;
            }
            DeviceLookup::NoMapping => {
                outcomes.push(DeviceOutcome {
                    device: device.clone(),
                    support: DeviceSupport::Unknown(Unknown::NoDeviceMapping),
                });
                continue;
            }
        };
        let query = super::annotations::SupportQuery {
            api_level: context.compile.unwrap_or(ApiVersion {
                major: 0,
                minor: 0,
                patch: 0,
            }),
            model: context.app_model,
            device: facts_for_device,
        };
        let support = facts.support(&query);
        let support = guard_support(support, &active_syscaps, &guarded_syscaps);
        outcomes.push(DeviceOutcome {
            device: device.clone(),
            support,
        });
    }
    let aggregate = aggregate_devices(&outcomes);
    DeviceApplicability {
        selected,
        outcomes,
        aggregate,
    }
}

/// The capability intersection DevEco uses for the `canIUse` warning. A
/// HarmonyOS project configures all device names, which this layer maps to a
/// set of names. The reference checker reads the OpenHarmony device file
/// (phone reads `default.json`). Every selected profile must be known before a
/// partial result is valid.
pub(crate) fn partially_supported_syscap(
    map: &DeviceCapabilityMap,
    context: &ApplicabilityContext,
    facts: &super::DeclAnnotations,
    protection: &ProtectionFacts,
) -> Option<String> {
    if protection.suppressions.iter().any(|suppression| {
        suppression.kind == ProtectionKind::SysCapSuppression
            && suppression.reach == GuardReach::Guarded
            && context
                .compile
                .is_some_and(|compile| compile >= suppression.available_since)
    }) {
        return None;
    }
    let compile = context.compile?;
    let guarded: BTreeSet<&str> = protection
        .capability_guards
        .iter()
        .filter(|guard| guard.reach == GuardReach::Guarded)
        .map(|guard| guard.capability.as_str())
        .collect();
    let claims: BTreeSet<_> = facts
        .syscaps()
        .into_iter()
        .filter(|claim| claim.range.contains(compile))
        .filter(|claim| !guarded.contains(claim.capability.as_str()))
        .map(|claim| claim.capability)
        .collect();
    for capability in claims {
        let mut present = 0usize;
        let mut total = 0usize;
        for device in &context.devices {
            total += 1;
            let openharmony_name = if device == "phone" { "default" } else { device };
            let DeviceLookup::Known(capabilities) = map.reference_lookup(openharmony_name) else {
                return None;
            };
            if capabilities.syscaps().contains(&capability) {
                present += 1;
            }
        }
        if present > 0 && present < total {
            return Some(capability);
        }
    }
    None
}

fn active_syscaps(facts: &super::DeclAnnotations, compile: Option<ApiVersion>) -> BTreeSet<String> {
    let Some(compile) = compile else {
        return BTreeSet::new();
    };
    facts
        .syscaps()
        .into_iter()
        .filter(|claim| claim.range.contains(compile))
        .map(|claim| claim.capability)
        .collect()
}

fn guard_support(
    support: Support,
    active_syscaps: &BTreeSet<String>,
    guarded_syscaps: &BTreeSet<&str>,
) -> DeviceSupport {
    match support {
        Support::Supported(supported) => DeviceSupport::Available {
            since: supported.since,
        },
        Support::Unsupported(unsupported) => {
            let guarded = match &unsupported {
                Unsupported::SysCapMissing { capability, .. } => {
                    guarded_syscaps.contains(capability.as_str())
                        || (!active_syscaps.is_empty()
                            && active_syscaps
                                .iter()
                                .all(|active| guarded_syscaps.contains(active.as_str())))
                }
                // A capability probe does not lift a model/system/reservation
                // restriction or the absence of a block at the compile level.
                Unsupported::NoBlockAtLevel
                | Unsupported::ModelMismatch { .. }
                | Unsupported::SystemApiOnly
                | Unsupported::ReservedDevice { .. } => false,
            };
            if guarded {
                DeviceSupport::Guarded(unsupported)
            } else {
                DeviceSupport::Unavailable(unsupported)
            }
        }
        Support::Unknown(unknown) => DeviceSupport::Unknown(unknown),
    }
}

fn aggregate_devices(outcomes: &[DeviceOutcome]) -> DeviceAggregate {
    let mut available = 0usize;
    let mut conditional = 0usize;
    let mut unavailable = 0usize;
    let mut unknown = 0usize;
    for outcome in outcomes {
        match outcome.support {
            DeviceSupport::Available { .. } => available += 1,
            DeviceSupport::Guarded(_) => conditional += 1,
            DeviceSupport::Unavailable(_) => unavailable += 1,
            DeviceSupport::Unknown(_) => unknown += 1,
        }
    }
    if available == outcomes.len() {
        return DeviceAggregate::All;
    }
    if unavailable > 0 && available + conditional == 0 {
        return DeviceAggregate::None;
    }
    if unavailable > 0 || conditional > 0 {
        return DeviceAggregate::Partial;
    }
    if unknown > 0 {
        return DeviceAggregate::Unknown;
    }
    DeviceAggregate::Unknown
}

fn protect(
    context: &ApplicabilityContext,
    protection: &ProtectionFacts,
    facts: &super::DeclAnnotations,
    api_since: Option<ApiVersion>,
) -> ProtectionOutcome {
    let mut outcome = ProtectionOutcome::default();
    let mut ignored = Vec::new();
    let compile = context.compile;
    let guarded_levels: Vec<ApiVersion> = protection
        .version_guards
        .iter()
        .filter(|guard| guard.reach == GuardReach::Guarded)
        .map(|guard| guard.level)
        .collect();
    if let Some(since) = api_since {
        if guarded_levels.iter().any(|level| *level >= since) {
            outcome.version_guarded = true;
        } else if !guarded_levels.is_empty() {
            ignored.push(format!(
                "a version guard starts below the declaration's {}",
                version_label(since)
            ));
        }
    }
    for guard in &protection.version_guards {
        if guard.reach != GuardReach::Guarded {
            ignored.push(format!(
                "version guard {} is {} relative to the use",
                version_label(guard.level),
                reach_label(guard.reach)
            ));
        }
    }
    let active_syscaps = active_syscaps(facts, compile);
    for guard in &protection.capability_guards {
        if guard.reach != GuardReach::Guarded {
            ignored.push(format!(
                "canIUse({}) is {} relative to the use",
                guard.capability,
                reach_label(guard.reach)
            ));
            continue;
        }
        if active_syscaps.is_empty() || !active_syscaps.contains(&guard.capability) {
            ignored.push(format!(
                "canIUse({}) does not match an active @syscap claim",
                guard.capability
            ));
            continue;
        }
        outcome.capability_guarded.insert(guard.capability.clone());
    }
    for suppression in &protection.suppressions {
        let in_scope = compile.is_some_and(|compile| compile >= suppression.available_since);
        if suppression.reach != GuardReach::Guarded || !in_scope {
            ignored.push(format!(
                "{:?} suppression is not in scope at the compile level",
                suppression.kind
            ));
            continue;
        }
        match suppression.kind {
            ProtectionKind::CompatibilitySuppression => {
                outcome.compatibility_suppressed = true;
            }
            ProtectionKind::SysCapSuppression => outcome.syscap_suppressed = true,
            ProtectionKind::VersionGuard | ProtectionKind::CapabilityGuard => {}
        }
    }
    ignored.extend(protection.unrecognized.iter().cloned());
    outcome.ignored = ignored;
    outcome
}

fn verdict(
    context: &ApplicabilityContext,
    compile: &CompileBoundary,
    compatibility: &CompatibilityRisk,
    _target: &TargetBehavior,
    devices: &DeviceApplicability,
    atomic: &AtomicServiceAssessment,
) -> ApplicabilityVerdict {
    if context.has_blocking_problem() {
        return ApplicabilityVerdict::Unknown;
    }
    if matches!(compile, CompileBoundary::Unknown(_)) {
        return ApplicabilityVerdict::Unknown;
    }
    if matches!(compile, CompileBoundary::Excluded { .. }) {
        return ApplicabilityVerdict::NotAvailable;
    }
    match &atomic.compile {
        AtomicServiceEligibility::NotApplicable | AtomicServiceEligibility::Supported { .. } => {}
        AtomicServiceEligibility::SupportedSince { .. }
        | AtomicServiceEligibility::NotSupported(_) => return ApplicabilityVerdict::NotAvailable,
        AtomicServiceEligibility::Unknown(_) => return ApplicabilityVerdict::Unknown,
    }
    let compatibility_risk = match compatibility {
        CompatibilityRisk::Unknown(_) => return ApplicabilityVerdict::Unknown,
        CompatibilityRisk::None { .. } => false,
        CompatibilityRisk::Risk {
            severity, guarded, ..
        } => {
            // A recognised version guard suppresses the vendor's since check
            // itself, so it also removes the configured build error. An
            // annotation suppression hides a diagnostic/severity but is not
            // evidence that the `error` build result is lifted, so it does not
            // override the error branch here.
            if *severity == CompatibilitySeverity::Error && !guarded {
                return ApplicabilityVerdict::NotAvailable;
            }
            true
        }
    };
    let atomic_runtime_risk = matches!(
        atomic.compatible,
        Some(
            AtomicServiceEligibility::SupportedSince { .. }
                | AtomicServiceEligibility::NotSupported(_)
        )
    );
    match devices.aggregate {
        DeviceAggregate::None => ApplicabilityVerdict::NotAvailable,
        DeviceAggregate::Unknown => ApplicabilityVerdict::Unknown,
        DeviceAggregate::Partial => ApplicabilityVerdict::Conditional,
        DeviceAggregate::All => {
            if compatibility_risk || atomic_runtime_risk {
                ApplicabilityVerdict::Conditional
            } else {
                ApplicabilityVerdict::Available
            }
        }
    }
}

struct Explanation<'a> {
    compile: &'a CompileBoundary,
    compatibility: &'a CompatibilityRisk,
    target: &'a TargetBehavior,
    devices: &'a DeviceApplicability,
    atomic: &'a AtomicServiceAssessment,
    protection: &'a ProtectionOutcome,
}

fn explain(
    reasons: &mut Vec<ApplicabilityReason>,
    context: &ApplicabilityContext,
    explanation: Explanation<'_>,
) {
    let Explanation {
        compile,
        compatibility,
        target,
        devices,
        atomic,
        protection,
    } = explanation;
    match compile {
        CompileBoundary::Satisfied { since } => {
            if let Some(compile) = context.compile {
                reasons.push(ApplicabilityReason::Available {
                    since: *since,
                    compile,
                });
            }
        }
        CompileBoundary::Excluded { since, compile } => {
            reasons.push(ApplicabilityReason::CompileExcluded {
                since: *since,
                compile: *compile,
            });
        }
        CompileBoundary::Unknown(unknown) => {
            reasons.push(ApplicabilityReason::CompileUnknown(unknown.clone()));
        }
    }
    match compatibility {
        CompatibilityRisk::None { .. } => {}
        CompatibilityRisk::Risk {
            since,
            compatible,
            severity,
            guarded,
            suppressed,
        } => reasons.push(ApplicabilityReason::CompatibilityRisk {
            since: *since,
            compatible: *compatible,
            severity: *severity,
            guarded: *guarded,
            suppressed: *suppressed,
        }),
        CompatibilityRisk::Unknown(unknown) => {
            reasons.push(ApplicabilityReason::CompatibilityUnknown(unknown.clone()));
        }
    }
    match target {
        TargetBehavior::AtOrAfter { .. } => {}
        TargetBehavior::Before { since, target, .. } => {
            reasons.push(ApplicabilityReason::TargetBefore {
                since: *since,
                target: *target,
            });
        }
        TargetBehavior::Unknown(unknown) => {
            reasons.push(ApplicabilityReason::TargetUnknown(unknown.clone()));
        }
    }
    if devices.selected.is_empty() {
        reasons.push(ApplicabilityReason::NoSelectedDevices);
    }
    for outcome in &devices.outcomes {
        match &outcome.support {
            DeviceSupport::Available { .. } => {}
            DeviceSupport::Unavailable(reason) => {
                reasons.push(ApplicabilityReason::DeviceUnsupported {
                    device: outcome.device.clone(),
                    reason: reason.clone(),
                })
            }
            DeviceSupport::Unknown(reason) => reasons.push(ApplicabilityReason::DeviceUnknown {
                device: outcome.device.clone(),
                reason: reason.clone(),
            }),
            DeviceSupport::Guarded(reason) => reasons.push(ApplicabilityReason::DeviceGuarded {
                device: outcome.device.clone(),
                reason: reason.clone(),
            }),
        }
    }
    match &atomic.compile {
        AtomicServiceEligibility::NotApplicable | AtomicServiceEligibility::Supported { .. } => {}
        AtomicServiceEligibility::SupportedSince { since } => {
            reasons.push(ApplicabilityReason::AtomicServiceSupportedSince { since: *since });
        }
        AtomicServiceEligibility::NotSupported(reason) => {
            reasons.push(ApplicabilityReason::AtomicServiceNotSupported(*reason));
        }
        AtomicServiceEligibility::Unknown(reason) => {
            reasons.push(ApplicabilityReason::AtomicServiceUnknown(*reason));
        }
    }
    if let Some(AtomicServiceEligibility::SupportedSince { since }) = atomic.compatible
        && let Some(compatible) = context.compatible
    {
        reasons.push(ApplicabilityReason::AtomicServiceRuntimeRisk { since, compatible });
    }
    if protection.version_guarded {
        reasons.push(ApplicabilityReason::ProtectionApplied {
            kind: ProtectionKind::VersionGuard,
        });
    }
    if !protection.capability_guarded.is_empty() {
        reasons.push(ApplicabilityReason::ProtectionApplied {
            kind: ProtectionKind::CapabilityGuard,
        });
    }
    if protection.compatibility_suppressed {
        reasons.push(ApplicabilityReason::ProtectionApplied {
            kind: ProtectionKind::CompatibilitySuppression,
        });
    }
    if protection.syscap_suppressed {
        reasons.push(ApplicabilityReason::ProtectionApplied {
            kind: ProtectionKind::SysCapSuppression,
        });
    }
    for detail in &protection.ignored {
        reasons.push(ApplicabilityReason::ProtectionIgnored {
            detail: detail.clone(),
        });
    }
}

fn version_label(version: ApiVersion) -> String {
    if version.minor == 0 && version.patch == 0 {
        format!("API {}", version.major)
    } else {
        format!("{}.{}.{}", version.major, version.minor, version.patch)
    }
}

fn reach_label(reach: GuardReach) -> &'static str {
    match reach {
        GuardReach::Guarded => "guarded",
        GuardReach::Unguarded => "outside the guarded branch",
        GuardReach::Lost => "not dominating the use",
    }
}

/// A bounded, project-owned cache of context-filtered answers.
///
/// The key is the declaration identity, the context id and the protection
/// fingerprint. It deliberately never lives process-wide: raw annotation facts
/// are shareable, a project-filtered verdict is not (the boundary).
#[derive(Debug)]
pub struct ApplicabilityCache {
    capacity: usize,
    entries: Mutex<BTreeMap<CacheKey, Arc<DeclarationApplicability>>>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct CacheKey {
    declaration: DeclIdentity,
    context: ApplicabilityContextId,
    protection: String,
}

impl ApplicabilityCache {
    /// A cache retaining at most `capacity` entries; zero disables retention.
    pub fn new(capacity: usize) -> ApplicabilityCache {
        ApplicabilityCache {
            capacity,
            entries: Mutex::new(BTreeMap::new()),
        }
    }

    /// Return the cached answer or compute and retain it.
    pub fn get_or_compute(
        &self,
        declaration: &DeclIdentity,
        context: &ApplicabilityContext,
        protection: &ProtectionFacts,
        compute: impl FnOnce() -> DeclarationApplicability,
    ) -> Arc<DeclarationApplicability> {
        let key = CacheKey {
            declaration: declaration.clone(),
            context: context.id.clone(),
            protection: protection.fingerprint(),
        };
        // The compute closure is pure and short; holding the lock makes a
        // concurrent cold miss single-flight, so every caller observes the same
        // answer object. The closure must never re-enter this cache.
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = entries.get(&key) {
            return Arc::clone(existing);
        }
        let computed = Arc::new(compute());
        if self.capacity > 0 {
            while entries.len() >= self.capacity {
                entries.pop_first();
            }
            entries.insert(key, Arc::clone(&computed));
        }
        computed
    }

    /// How many answers are retained.
    pub fn len(&self) -> usize {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Whether the cache retains nothing.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
