//! Effective **atomic-service API eligibility** for one SDK declaration
//!
//! # What the rule is, and where it comes from
//!
//! The atomic-service API set is not a second declaration tree: it is the
//! subset of the SDK's own declarations that carry `@atomicservice`, and the
//! marker is a *support* fact, never an exclusivity claim (
//! [`DeclAnnotations::atomic_service`]). A normal application may use a tagged
//! API; an atomic service may use only tagged SDK declarations. The distinction
//! is therefore a **project-context projection**, not another fact about the
//! declaration, and it lives here instead of in `docs.rs` or in a feature.
//!
//! The pinned vendor checker (`DevEco Studio 6.1.1.268`,
//! `ets/build-tools/ets-loader/lib/fast_build/system_api/api_check_utils.js`)
//! publishes the rule as a JSDoc check that is added only when **both**
//! conditions hold:
//!
//! * `projectConfig.bundleType === "atomicService"`; and
//! * `projectConfig.compileSdkVersion >= ATOMICSERVICE_TAG_CHECK_VERSION` (11).
//!
//! The check itself is `getJsDocNodeCheckConfigItem(["atomicservice"], …,
//! tagNameShouldExisted = true)`: a checked SDK declaration must carry the tag
//! on **its own** JSDoc. The reference TypeScript checker reads
//! `getJSDocTags(declaration)` for the declaration that owns the resolved
//! symbol — a namespace, base class or alias re-export does not lend its tag to
//! a member, a derived member or the alias name — and reports the missing tag
//! for every declaration of an identifier's symbol. That is the missing rule
//! implemented here: for an atomic-service project at or above the rule epoch,
//! a *complete* SDK declaration with no applicable `@atomicservice` entry is
//! `NotSupported`, not `Unknown`.
//!
//! # Not the same as "no metadata"
//!
//! A user or third-party declaration is outside the SDK's declaration roots and
//! the vendor checker never examines it: it is `NotApplicable`, never "not
//! supported". A declaration whose facts are truncated or corrupt is
//! `Unknown(FactsIncomplete)`; a marker whose version cannot be read is
//! `Unknown(MarkerUnreadable)`. Below the rule epoch, a missing marker is
//! `Unknown(RuleEpochNotReached)` because the toolchain did not apply the rule
//! there, and absence is not evidence.
//!
//! # Version semantics
//!
//! The vendor checker is presence-only; the official documentation states the
//! start version of an API's atomic-service support (for example
//! `AtomicServiceSearch` "supported in atomic services from API 18"), and the
//! pinned declarations repeat the marker in every later block. This evaluator
//! therefore reads the marker's **own** interval (a `[since N]` qualifier, else
//! the block's `@since`), which is the atomic-service start version, not the
//! API's raw `@since`. A declaration that enters the set at 18 is
//! `SupportedSince(18)` at compile 12, not "supported"; a normal API that
//! existed at 9 but was opened to atomic services at 11 is `SupportedSince(11)`
//! at compile 10.
//!
//! # Compile and compatible answers
//!
//! The compile level is a build boundary; the minimum compatible level is a
//! runtime risk. [`AtomicServiceAssessment`] answers both separately and never
//! folds them into one `max`/`min` of `@since`: `compatible` is `Some` only
//! when the project states a lower compatible level, and a negative there means
//! an older device may run a build that used an API outside the atomic set.
//!
//! # What this module does not do
//!
//! It does not filter completion candidates, emit diagnostics, decide device or
//! SysCap applicability, or scan arbitrary code: those are 's consumer
//! paths and 's composition. It reads only structured declaration facts and
//! frozen project facts, so it has no IO and no project-level cache of its own.

use crate::config_lang::schema::overlay::ConfigFacts;
use crate::config_lang::schema::overlay::FactValue;
use crate::config_lang::schema::overlay_facts::{
    BUILD_PROFILE_CONTEXT, COMPATIBLE_SDK_PATH, COMPILE_SDK_PATH, RUNTIME_OS_PATH,
};

use super::annotations::{ApiVersion, DeclAnnotations, TagSupport, VersionRange};

/// The first compile SDK level at which the pinned vendor checker applies the
/// atomic-service JSDoc rule (`ATOMICSERVICE_TAG_CHECK_VERSION` in
/// `api_check_define.js`, DevEco Studio 6.1.1.268).
///
/// Below this level the toolchain does not check the marker at all, so a
/// declaration without one is not evidence that the API is outside the set.
pub const ATOMIC_SERVICE_RULE_EPOCH: ApiVersion = ApiVersion {
    major: 11,
    minor: 0,
    patch: 0,
};

/// The normalized bundle-type fact the rule reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicServiceBundle {
    /// `bundleType: "atomicService"`: the atomic-service rule applies.
    AtomicService,
    /// `bundleType: "app"`, `"shared"`, `"appService"`, `"appPlugin"` or
    /// `"skill"`: the rule does not restrict the project.
    Application,
    /// The project facts do not decide the bundle type.
    Unknown(&'static str),
}

/// The runtime OS the project build profile names.
///
/// Both known values are accepted: the pinned checker's atomic-service gate
/// has no `runtimeOS` branch, and the declarations it reads are the same
/// OpenHarmony/HMS trees. An unrecognised value stays unknown rather than
/// borrowing HarmonyOS semantics by name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicServiceRuntime {
    HarmonyOs,
    OpenHarmony,
    Unknown(&'static str),
}

/// The frozen project context the atomic-service rule reads.
///
/// [`from_config_facts`](Self::from_config_facts) is the projection of
/// `project_config_facts`'s `build-profile` facts; a caller that already has
/// the levels may construct the struct
/// directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AtomicServiceProject {
    pub bundle: AtomicServiceBundle,
    pub runtime_os: AtomicServiceRuntime,
    /// The project's compile SDK API level; `None` when the facts do not state
    /// a readable level.
    pub compile_level: Option<ApiVersion>,
    /// The minimum compatible SDK API level; `None` when the facts do not
    /// state a readable level.
    pub compatible_level: Option<ApiVersion>,
}

impl AtomicServiceProject {
    /// Project the normalized `build-profile` facts into the rule's context.
    ///
    /// The `atomicService` fact is the one `overlay_facts::fill_atomic_service`
    /// publishes (target/default product's `bundleType`, then
    /// `AppScope/app.json5`, then `app`); this function does not re-implement
    /// that vendor precedence.
    pub fn from_config_facts(facts: &ConfigFacts) -> AtomicServiceProject {
        let bundle = match facts.field(BUILD_PROFILE_CONTEXT, &["atomicService"]) {
            Some(FactValue::Text(value)) if value == "true" => AtomicServiceBundle::AtomicService,
            Some(FactValue::Text(value)) if value == "false" => AtomicServiceBundle::Application,
            Some(FactValue::Text(_)) => {
                AtomicServiceBundle::Unknown("the atomicService fact is not a boolean")
            }
            Some(FactValue::Unknown(reason)) => AtomicServiceBundle::Unknown(reason),
            Some(FactValue::Absent) => {
                AtomicServiceBundle::Unknown("the project states no bundle type")
            }
            Some(FactValue::Empty) => {
                AtomicServiceBundle::Unknown("the bundle type field is an empty container")
            }
            None => AtomicServiceBundle::Unknown("the project publishes no build profile"),
        };
        let runtime_os = match facts.field(BUILD_PROFILE_CONTEXT, RUNTIME_OS_PATH) {
            Some(FactValue::Text(value)) if value == "HarmonyOS" => AtomicServiceRuntime::HarmonyOs,
            Some(FactValue::Text(value)) if value == "OpenHarmony" => {
                AtomicServiceRuntime::OpenHarmony
            }
            Some(FactValue::Text(_)) => {
                AtomicServiceRuntime::Unknown("the runtimeOS is not a recognised value")
            }
            Some(FactValue::Unknown(reason)) => AtomicServiceRuntime::Unknown(reason),
            Some(FactValue::Absent) | None => {
                AtomicServiceRuntime::Unknown("the project states no runtimeOS")
            }
            Some(FactValue::Empty) => {
                AtomicServiceRuntime::Unknown("the runtimeOS field is an empty container")
            }
        };
        AtomicServiceProject {
            bundle,
            runtime_os,
            compile_level: level_fact(facts, COMPILE_SDK_PATH),
            compatible_level: level_fact(facts, COMPATIBLE_SDK_PATH),
        }
    }
}

/// Read one SDK version fact as an API level. The vendor writes both
/// `5.0.0(12)` and `12`; [`ApiVersion::parse`] is the one reader for both.
fn level_fact(facts: &ConfigFacts, path: &[&str]) -> Option<ApiVersion> {
    match facts.field(BUILD_PROFILE_CONTEXT, path) {
        Some(FactValue::Text(value)) => ApiVersion::parse(value),
        Some(FactValue::Unknown(_) | FactValue::Absent | FactValue::Empty) | None => None,
    }
}

/// Whether the declaration being asked about belongs to the SDK's own
/// declaration roots.
///
/// The pinned checker's missing-tag rule is scoped to declarations in
/// `allModulesPaths` / the ArkUI declaration areas, never to project or
/// `oh_modules` code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicServiceSubject {
    /// A declaration inside the SDK's declaration roots.
    SdkDeclaration,
    /// A project or third-party declaration: the SDK subset does not constrain
    /// it.
    NonSdkDeclaration,
}

/// The answer for one declaration at one API level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AtomicServiceEligibility {
    /// The rule does not apply: a normal application, or a non-SDK
    /// declaration. It is not a statement that the API is in the atomic set.
    NotApplicable,
    /// The declaration carries an applicable `@atomicservice` entry; `since` is
    /// the start of its atomic-service support, not the API's raw `@since`.
    Supported { since: ApiVersion },
    /// The declaration carries a marker whose support starts later than the
    /// asked level. `since` is the earliest such start.
    SupportedSince { since: ApiVersion },
    /// The declaration is an SDK declaration and its complete facts carry no
    /// applicable marker for this project.
    NotSupported(AtomicServiceRefusal),
    /// The facts cannot decide.
    Unknown(AtomicServiceUnknown),
}

/// Why a declaration is outside the atomic-service set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicServiceRefusal {
    /// A complete SDK declaration at or above the rule epoch carries no
    /// `@atomicservice` entry.
    MarkerAbsent,
    /// A marker exists, but none of its declared intervals covers the level.
    OutsideMarkerRange,
}

/// Why the facts cannot decide.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicServiceUnknown {
    /// The project's bundle type is missing or unrecognised.
    BundleTypeUnknown(&'static str),
    /// The project's runtime OS is missing or unrecognised.
    RuntimeOsUnknown(&'static str),
    /// The project states no readable compile SDK level.
    CompileSdkUnknown,
    /// The declaration's annotation facts were truncated or corrupt, so a
    /// missing marker is not proof of absence.
    FactsIncomplete,
    /// The marker is present but no interval could be read from it.
    MarkerUnreadable,
    /// The declaration has no marker and the asked level is below the
    /// toolchain's atomic-service rule epoch.
    RuleEpochNotReached { since: ApiVersion },
}

/// The compile-level answer and, when it differs, the minimum-compatible one.
///
/// `compatible` is `Some` only for an atomic-service project whose compatible
/// level is lower than its compile level. It reuses the same scale of answers:
/// a negative there is a runtime compatibility risk, not a build failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtomicServiceAssessment {
    pub compile: AtomicServiceEligibility,
    pub compatible: Option<AtomicServiceEligibility>,
}

impl DeclAnnotations {
    /// Evaluate the declaration's membership in the atomic-service API set for
    /// one project.
    ///
    /// The answer is a pure function of these facts and `project`; the caller
    /// supplies [`AtomicServiceSubject`] because the same declaration facts are
    /// shared by every project and the SDK-root classification belongs to the
    /// surface ([`SdkSurface::decl_atomic_service_eligibility`](super::SdkSurface::decl_atomic_service_eligibility)).
    pub fn atomic_service_eligibility(
        &self,
        subject: AtomicServiceSubject,
        project: &AtomicServiceProject,
    ) -> AtomicServiceAssessment {
        let compile = self.eligibility_at(subject, project, project.compile_level);
        let compatible = match (
            project.bundle,
            project.compile_level,
            project.compatible_level,
        ) {
            (AtomicServiceBundle::AtomicService, Some(compile_level), Some(compatible_level))
                if compatible_level < compile_level =>
            {
                Some(self.eligibility_at(subject, project, Some(compatible_level)))
            }
            _ => None,
        };
        AtomicServiceAssessment {
            compile,
            compatible,
        }
    }

    /// The answer at one level, with the project gates applied first.
    fn eligibility_at(
        &self,
        subject: AtomicServiceSubject,
        project: &AtomicServiceProject,
        level: Option<ApiVersion>,
    ) -> AtomicServiceEligibility {
        // A project declaration is outside the SDK set no matter how the
        // project is configured; the vendor checker never reads it.
        if subject == AtomicServiceSubject::NonSdkDeclaration {
            return AtomicServiceEligibility::NotApplicable;
        }
        match project.bundle {
            AtomicServiceBundle::Application => return AtomicServiceEligibility::NotApplicable,
            AtomicServiceBundle::Unknown(reason) => {
                return AtomicServiceEligibility::Unknown(AtomicServiceUnknown::BundleTypeUnknown(
                    reason,
                ));
            }
            AtomicServiceBundle::AtomicService => {}
        }
        if let AtomicServiceRuntime::Unknown(reason) = project.runtime_os {
            return AtomicServiceEligibility::Unknown(AtomicServiceUnknown::RuntimeOsUnknown(
                reason,
            ));
        }
        let Some(level) = level else {
            return AtomicServiceEligibility::Unknown(AtomicServiceUnknown::CompileSdkUnknown);
        };
        if !self.complete {
            // A truncated parse may have dropped the very marker that decides
            // this answer; "unreadable" is not "no restriction".
            return AtomicServiceEligibility::Unknown(AtomicServiceUnknown::FactsIncomplete);
        }
        match self.atomic_service() {
            TagSupport::Present(ranges) => eligibility_in_ranges(&ranges, level),
            TagSupport::Absent if level < ATOMIC_SERVICE_RULE_EPOCH => {
                AtomicServiceEligibility::Unknown(AtomicServiceUnknown::RuleEpochNotReached {
                    since: ATOMIC_SERVICE_RULE_EPOCH,
                })
            }
            TagSupport::Absent => {
                AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::MarkerAbsent)
            }
            TagSupport::Unknown(_) => {
                AtomicServiceEligibility::Unknown(AtomicServiceUnknown::MarkerUnreadable)
            }
        }
    }
}

/// Read a marker's intervals at one level.
fn eligibility_in_ranges(ranges: &[VersionRange], level: ApiVersion) -> AtomicServiceEligibility {
    let applicable = ranges
        .iter()
        .filter(|range| range.contains(level))
        .map(|range| range.from)
        .min();
    if let Some(since) = applicable {
        return AtomicServiceEligibility::Supported { since };
    }
    let later = ranges
        .iter()
        .map(|range| range.from)
        .filter(|from| *from > level)
        .min();
    match later {
        Some(since) => AtomicServiceEligibility::SupportedSince { since },
        None => AtomicServiceEligibility::NotSupported(AtomicServiceRefusal::OutsideMarkerRange),
    }
}
