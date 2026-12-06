//! The allowlisted adapter that turns an installed DevEco Studio tree into a
//! [`SchemaRegistry`], plus the reader seam that keeps that IO at load time.
//!
//! # The adapter is a table, not a search
//!
//! [`adapter_plan`] names, for each role, the exact file (or JAR member) that
//! was verified against a real installation, together with the SHA-256 of the
//! bytes it is expected to hold and the dialect it declares. Nothing here walks
//! the installation looking for a plausible schema: a role whose bytes do not
//! match its recorded hash becomes [`RoleSchemaState::Unavailable`] with the
//! mismatch spelled out, because answering from unverified bytes while claiming
//! a verified identity is exactly the confidently-wrong answer the plan bans.
//!
//! # Why nothing is bundled
//!
//! Redistributing Huawei's schema files would raise a licensing question and
//! would make the recorded SHA-256 describe a copy rather than the bytes the
//! user's own build enforces. Reading them from the installed tree keeps the
//! provenance meaningful.
//!
//! # Stage manifests
//!
//! `AppScope/app.json5` and `<module>/src/main/module.json5` are Stage-model
//! documents, and the installation *does* ship schemas for them: the SDK's
//! module-check files `sdk/default/hms/toolchains/modulecheck/app.json` and
//! `.../module.json`. DevEco Studio reads the same files — its
//! `AppSchemaProvider`/`ModuleSchemaProvider` resolve the document through
//! `ModuleCheckSchemaFileProvider.getSchemaInModuleCheck`, keyed on the
//! document's own name (`/AppScope/app.json5`, `/module.json5`) — so the plan
//! names those files and nothing else.
//!
//! The FA-model `HarmonyProfile.json` schemas
//! (`sdk/default/openharmony/toolchains/configcheck/configSchema_{rich,lite}.json`)
//! are **not** used for these roles: their root requires `app`, `deviceConfig`
//! and `module` together and describes the FA `config.json`, so answering a
//! Stage `app.json5` with one would report errors on a correct file.
//!
//! ## Why the `hms` component and not `openharmony`
//!
//! Both components ship a `toolchains/modulecheck/{app,module}.json`, and the
//! IDE chooses between them by the project's SDK component — a fact this
//! version-independent table cannot prove. The two were compared field by field
//! against `26.0.0.851`: every `required` set is identical, `openharmony`'s
//! property sets are subsets of `hms`'s (`hms` adds only `app.phone` and
//! `module.easyGo`), and `hms` relaxes exactly the enumerations that would
//! otherwise report a *correct* HarmonyOS file: `deviceTypes` gains `phone`
//! (HarmonyOS's own default, which `openharmony` does not list),
//! `requiredDeviceFeatures` gains `2in1`/`wearable`, and the `abilities` and
//! `module` `propertyNames` sets are supersets. Choosing `openharmony` would
//! therefore diagnose the repository's own `deviceTypes: ["phone"]` fixture as
//! wrong. Picking the permissive superset can only miss a check; picking the
//! other would invent one. The one place the relationship is *not* a superset is
//! the unconditional `extensionAbilities[].type` enum (`hms` has `liveViewCard`,
//! `openharmony` has `sysPicker/camera`); see the adapter's known-limitation
//! note in `docs/arkts-lsp-design.md`.
//!
//! # Roles with no schema, on purpose
//!
//! A profile payload whose **purpose** no verified source names (and an
//! unrecognised document) still has no verified schema. It reports
//! [`RoleSchemaState::NoSchema`] and answers with syntax plus resource
//! references only. Every other role — including the two project-level
//! build/lint configuration files this revision added — names a real vendor
//! source; "the adapter has not wired it up" is not a reason to claim none
//! exists.
//!
//! # Profile payloads are per-purpose, and the purpose is a role
//!
//! `resources/base/profile/` holds documents of unrelated purposes, so a single
//! "profile payload" schema cannot exist. Three of those purposes have a
//! verified vendor schema in the SDK's `modulecheck` directory, and each is its
//! own role:
//!
//! | role | project file | vendor schema (relative to the toolchain root) |
//! | --- | --- | --- |
//! | [`ConfigRole::ProfileMainPages`] | `profile/main_pages.json` | `sdk/default/openharmony/toolchains/modulecheck/pages.json` |
//! | [`ConfigRole::ProfileBackupConfig`] | `profile/backup_config.json` | `sdk/default/hms/toolchains/modulecheck/backup_config.json` |
//! | [`ConfigRole::FormConfig`] | `profile/form_config.json` | `sdk/default/openharmony/toolchains/modulecheck/forms.json` |
//!
//! Every target is named explicitly and hashed like every other entry, so a
//! build that moves or changes one degrades to `Unavailable` instead of
//! answering from unverified bytes. The targets live in **different SDK
//! components** (openharmony and hms), and each file name occurs in exactly one
//! of them; the component is therefore part of the recorded path, not a runtime
//! choice this adapter makes.
//!
//! The purpose-to-schema decision itself stays in
//! [`crate::config_lang::roles`]: this table is only reachable through the role
//! the layout assigned, so a `profile/` document whose name no source names can
//! never reach either schema (see [`ConfigRole::ProfilePayload`]).
//!
//! # The two project-level roles, and where their schemas really live
//!
//! Earlier revisions of this table answered [`ConfigRole::ProjectHvigorConfig`]
//! (`hvigor/hvigor-config.json5`) and [`ConfigRole::ProjectCodeLinter`]
//! (`code-linter.json5`) with `NoSchema`, claiming the build and lint
//! configuration files publish no standalone schema. That was a gap in this
//! adapter, not a fact about the toolchain: the IDE ships one schema for each,
//! and it answers from them.
//!
//! | role | project file | provider chain | target (relative to the toolchain root) | bytes | dialect |
//! | --- | --- | --- | --- | --- | --- |
//! | [`ConfigRole::ProjectHvigorConfig`] | `<root>/hvigor/hvigor-config.json5` | `HvigorConfigSchemaProviderFactory` → `HvigorConfigSchemaProvider`/`ProfileUtils` (`InnerToolsLocationUtil.getHvigorLocation` + `hvigor/res`) | `tools/hvigor/hvigor/res/hvigor-config-schema.json` | 14212, sha256 `e3ec1f04…` | none declared |
//! | [`ConfigRole::ProjectCodeLinter`] | `<root>/code-linter.json5` | `CodeLinterSchemaFileProvider` → `JsonSchemaProviderFactory.getResourceFile(ConfigJsonSchemaProviderFactory.class, code_linter_schema.json)` | `plugins/openharmony/lib/ohos-resource-<version>.jar!/com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json` | 54158, sha256 `ab2a8b8f…` | draft-07 |
//!
//! Both are version-pinned and hashed exactly like every other entry, so a
//! build that moves either file degrades that role to
//! [`RoleSchemaState::Unavailable`] with the mismatch spelled out. The
//! code-linter schema hides in the **same** version-stamped archive as the
//! element-resource schema, so the version substitution
//! [`SchemaTarget::origin`] performs is the one the element role already leans
//! on; the archive is read through the bounded [`jar`] reader, which refuses a
//! member listed twice, one over its byte budget, and an archive it does not
//! fully understand.
//!
//! Two honest consequences of the bytes, pinned by the tests rather than
//! smoothed over:
//!
//! * The hvigor-config schema misspells `propertyNames` as **`propertyName`**
//!   (singular) in its `logging`, `debugging`, `nodeOptions` and `javaOptions`
//!   sections. The JSON Schema spec knows no such keyword, so those key
//!   whitelists are *not* enforced: an undeclared key inside `logging` is not
//!   reported. The loader records the misspelling as a degradation instead of
//!   inventing the check. `execution` spells the keyword correctly, so its
//!   whitelist *is* enforced — which is why a key outside the six documented
//!   hvigor execution options is reported there.
//! * The code-linter schema declares neither `required` nor
//!   `additionalProperties` at the root, so a document using any subset of its
//!   seven keys is valid. Its rule values are a `oneOf` over the two severity
//!   spellings the linter accepts (integer `0`–`3` or `off`/`suggestion`/
//!   `warn`/`error`) plus the `[severity, options]` tuple form, and the
//!   `overrides`/`extRuleSet` entries carry their own key whitelists and a
//!   `contains` on `overrides[].files`.
//!
//! # IO
//!
//! All reads go through a [`SchemaReader`]. [`FsSchemaReader`] is the real one;
//! [`MemSchemaReader`] makes the hermetic tests exercise the same code path
//! without touching the disk. [`SchemaLoad::file_reads`] reports how many reads were
//! performed, which is what makes "the query path performs no IO" measurable.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::base_db::MAX_INPUT_FILE_BYTES;

use super::super::model::{ConfigLimits, ConfigRole};
use super::definition::{SchemaDefinitionSource, SchemaPresentation};
use super::jar;
use super::mirror::SchemaMirror;
use super::overlay::{OVERLAY_REVISION, OVERLAY_SOURCE, standard_schema_rules_for};
use super::{
    CompiledSchema, RoleSchemaState, SchemaDialect, SchemaIdentity, SchemaProduct, SchemaRegistry,
    StandardOverlaySchema, compile,
};

/// The adapter revision recorded in every [`SchemaIdentity`].
///
/// Bump this when the plan below changes shape (different file, different
/// dialect, different role mapping); it is part of what a `resultId` or a log
/// line reports, so a changed adapter is visible by inspection.
///
/// `deveco-res/5` is the shape that adds the two **project-level** build and
/// lint configuration roles (`ProjectHvigorConfig` and `ProjectCodeLinter`) on
/// top of `deveco-res/4`'s Stage-manifest and profile entries. Both were
/// previously answered as `NoSchema` on the grounds that "no standalone schema
/// is published", which turned out to be wrong: the IDE ships one for each
/// (see [`adapter_plan`] and the module header).
pub const ADAPTER: &str = "deveco-res/5";

/// The IDE build whose layout the plan was verified against: every target path
/// and every recorded SHA-256 below was checked against `26.0.0.851`, on both a
/// directly installed DevEco Studio bundle and a hapx-managed toolchain of that
/// build.
///
/// Every entry was verified against that build, including the two project-level
/// ones added by `deveco-res/5`: `tools/hvigor/hvigor/res/hvigor-config-schema.json`
/// and the `code_linter_schema.json` member of the same `ohos-resource-*.jar`
/// the element-resource role reads. The `#[ignore]`d `oracle_config_schema` test
/// re-checks every entry against the installation the caller points it at, so
/// this constant names the build the recorded digests are known to describe
/// rather than a build the loader requires.
pub const VERIFIED_IDE_VERSION: &str = "26.0.0.851";

/// The licensing basis recorded for toolchain bytes: they are read in place
/// from the user's own installation and are never bundled or redistributed.
pub const TOOLCHAIN_LICENSE: &str = "read from your own installation; not redistributed by hapx";

/// Where a role's schema lives inside the toolchain root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchemaTarget {
    /// A file, relative to the toolchain root.
    File { path: String },
    /// A member inside `<dir>/<stem><version>.jar`. The one verified schema
    /// that exists only inside a JAR.
    JarMember {
        dir: String,
        stem: String,
        member: String,
    },
    /// The adapter has no verified schema, and this is why.
    NoSchema { reason: String },
}

impl SchemaTarget {
    /// The `origin` recorded in the identity: a relative path, or
    /// `jar!/member`.
    pub fn origin(&self, version: &str) -> String {
        match self {
            SchemaTarget::File { path } => path.clone(),
            SchemaTarget::JarMember { dir, stem, member } => {
                format!("{dir}/{stem}{version}.jar!/{member}")
            }
            SchemaTarget::NoSchema { reason } => reason.clone(),
        }
    }
}

/// One role's adapter entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolePlan {
    pub role: ConfigRole,
    pub product: SchemaProduct,
    pub dialect: SchemaDialect,
    /// The SHA-256 the loaded bytes must have. Zero for [`SchemaTarget::NoSchema`].
    pub expected_sha256: [u8; 32],
    pub target: SchemaTarget,
}

impl RolePlan {
    fn no_schema(role: ConfigRole, product: SchemaProduct, reason: &str) -> RolePlan {
        RolePlan {
            role,
            product,
            dialect: SchemaDialect::Unspecified,
            expected_sha256: [0; 32],
            target: SchemaTarget::NoSchema {
                reason: reason.to_string(),
            },
        }
    }

    fn file(
        role: ConfigRole,
        product: SchemaProduct,
        dialect: SchemaDialect,
        path: &str,
        sha256: &str,
    ) -> RolePlan {
        RolePlan {
            role,
            product,
            dialect,
            expected_sha256: sha256_from_hex(sha256),
            target: SchemaTarget::File {
                path: path.to_string(),
            },
        }
    }

    fn jar_member(
        role: ConfigRole,
        product: SchemaProduct,
        dialect: SchemaDialect,
        dir: &str,
        stem: &str,
        member: &str,
        sha256: &str,
    ) -> RolePlan {
        RolePlan {
            role,
            product,
            dialect,
            expected_sha256: sha256_from_hex(sha256),
            target: SchemaTarget::JarMember {
                dir: dir.to_string(),
                stem: stem.to_string(),
                member: member.to_string(),
            },
        }
    }
}

/// Parse a 64-character hex SHA-256. A malformed literal is a programming
/// error in the table below, so it panics rather than degrading quietly.
pub fn sha256_from_hex(hex: &str) -> [u8; 32] {
    assert_eq!(hex.len(), 64, "SHA-256 literal must be 64 hex characters");
    let mut out = [0u8; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16)
            .expect("SHA-256 literal must be hex");
    }
    out
}

/// The lowercase hex form of a digest.
pub fn sha256_hex(digest: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push(char::from_digit((byte >> 4) as u32, 16).unwrap_or('0'));
        out.push(char::from_digit((byte & 0x0f) as u32, 16).unwrap_or('0'));
    }
    out
}

/// A recorded, in-repo widening of one vendor enumeration.
///
/// # Why an amendment exists at all
///
/// The adapter cannot prove which SDK component (`hms` or `openharmony`) a
/// project compiles against, so it names one — see the note above
/// [`adapter_plan`]. The two components' Stage manifest schemas agree in every
/// `required` set and everywhere `openharmony`'s fields are a subset of `hms`'s,
/// except for one **unconditional** enumeration where each component lists a
/// value the other omits. Answering from one component's bytes alone would then
/// report a document that is correct for the other component as wrong, which is
/// the one thing the adapter's design bans.
///
/// An amendment therefore records the union, the exact JSON Pointer it applies
/// to, the components that contributed, and the digests of the bytes it was
/// verified against. It is applied to the **parsed in-memory value** after the
/// recorded SHA-256 has been verified: no vendor file is ever written to, its
/// bytes keep their identity, and the amendment token is recorded in
/// [`SchemaIdentity`] so a `resultId`, a hover provenance line and a log line
/// all name the widening that produced the answer.
///
/// A pointer that no longer resolves to a string `enum` array is an error, not a
/// silent no-op: the bytes are hash-verified, so a shape change means this table
/// is wrong and the role must degrade to [`RoleSchemaState::Unavailable`]
/// instead of claiming a widened answer it did not produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnumAmendment {
    /// The token recorded in the amended schema's [`SchemaIdentity`].
    pub token: &'static str,
    /// The role whose schema this amendment widens.
    pub role: ConfigRole,
    /// The absolute JSON Pointer of the string `enum` array to widen.
    pub pointer: &'static str,
    /// The values the *other* SDK component's schema allows at that pointer.
    pub add: &'static [&'static str],
    /// Why the widening exists, which components contributed, and the digests
    /// the two files had when it was recorded.
    pub reason: &'static str,
}

/// The recorded amendments. One entry today; every one is verified against the
/// digests in [`adapter_plan`] and must be re-verified (with [`ADAPTER`] bumped)
/// when those change.
pub fn amendments() -> &'static [EnumAmendment] {
    const AMENDMENTS: &[EnumAmendment] = &[EnumAmendment {
        token: "stage-extension-type-union/1",
        role: ConfigRole::ModuleManifest,
        pointer: "/properties/module/properties/extensionAbilities/items/properties/type/enum",
        add: &["sysPicker/camera"],
        reason: "at build 26.0.0.851 the `hms` schema (sha256 85ac44d5…, 81 values \
                 including `liveViewCard`) and the `openharmony` schema (sha256 \
                 3f0dad77…, 81 values including `sysPicker/camera`) disagree on exactly \
                 this unconditional enumeration; the adapter answers from `hms`, so the \
                 union (82 values) is what keeps an OpenHarmony-only extension type \
                 from being reported as wrong without weakening the check",
    }];
    AMENDMENTS
}

/// Apply every amendment recorded for `role` to a parsed vendor schema, and
/// return the token of the last one applied (or `None`).
fn apply_amendments(
    value: &mut serde_json::Value,
    role: ConfigRole,
) -> Result<Option<&'static str>, String> {
    let mut applied = None;
    for amendment in amendments().iter().filter(|entry| entry.role == role) {
        let target = value
            .pointer_mut(amendment.pointer)
            .and_then(serde_json::Value::as_array_mut)
            .ok_or_else(|| {
                format!(
                    "{}: `{}` is not an `enum` array; the amendment no longer matches \
                     these bytes",
                    amendment.token, amendment.pointer
                )
            })?;
        for missing in amendment.add {
            if !target
                .iter()
                .any(|present| present.as_str() == Some(*missing))
            {
                target.push(serde_json::Value::String((*missing).to_string()));
            }
        }
        applied = Some(amendment.token);
    }
    Ok(applied)
}

/// The verified adapter table.
///
/// The plan is version-independent on purpose: every target path is stable
/// across IDE builds, and the one version-stamped JAR name is substituted at
/// load time from the version the caller discovered. If a future build moves a
/// file, this is the place to make the plan version-aware — and [`ADAPTER`] must
/// be bumped in the same commit, so a session's recorded identity changes with
/// the mapping.
///
/// Two entries name a file that the installation also ships in a second SDK
/// component (`sdk/default/hms` and `sdk/default/openharmony`). The IDE picks by
/// the project's SDK component; this table cannot, so it names the `hms`
/// component, whose Stage-manifest schemas were verified to be the permissive
/// superset of the `openharmony` ones for every `required` set and for the
/// enumerations that would otherwise report a correct HarmonyOS file. The
/// component actually used is recorded in the identity's `origin`, so a
/// diagnostic's `resultId` and hover trailer name it; per-component selection is
/// tracked in `docs/arkts-lsp-design.md`.
pub fn adapter_plan() -> Vec<RolePlan> {
    vec![
        RolePlan::file(
            ConfigRole::ProjectBuildProfile,
            SchemaProduct::Hvigor,
            SchemaDialect::Unspecified,
            "tools/hvigor/hvigor-ohos-plugin/res/schemas/ohos-project-build-profile-schema.json",
            "43a7c026e12ba7e98b7058dd9fb3854f1a69b3b7d085be59a70b725148971e04",
        ),
        RolePlan::file(
            ConfigRole::ModuleBuildProfile,
            SchemaProduct::Hvigor,
            SchemaDialect::Unspecified,
            "tools/hvigor/hvigor-ohos-plugin/res/schemas/ohos-module-build-profile-schema.json",
            "138c0c14b2869a107744b29d26092bd349ace85669141bf08a0fbe3b18c9e20d",
        ),
        RolePlan::file(
            ConfigRole::ProjectPackage,
            SchemaProduct::Ohpm,
            SchemaDialect::Draft04,
            "tools/ohpm/resources/schemas/oh-package-json5-schema-project.json",
            "53116bba579fed05b376522de47cf8d73940834129cae1ef9224eac8ac96e8f1",
        ),
        RolePlan::file(
            ConfigRole::ModulePackage,
            SchemaProduct::Ohpm,
            SchemaDialect::Draft04,
            "tools/ohpm/resources/schemas/oh-package-json5-schema.json",
            "711e0887f8ae29687796d3020d9ba587d5207a2e528bf9100b42405f65ab3ba3",
        ),
        RolePlan::jar_member(
            ConfigRole::ElementResource,
            SchemaProduct::Resource,
            SchemaDialect::Draft07,
            "plugins/openharmony/lib",
            "ohos-resource-",
            "com/huawei/deveco/res/ohos/json/schema/elementResourceSchema.json",
            "69c18f0b2ce0cfeb1c748246466d6b119e41b4d3a38e0cb473776c03846ca325",
        ),
        RolePlan::file(
            ConfigRole::AppManifest,
            SchemaProduct::HarmonyStage,
            SchemaDialect::Draft07,
            // The SDK's module-check schema for `AppScope/app.json5`, i.e. the
            // file DevEco Studio's own `AppSchemaProvider` answers from. The
            // `hms` component is chosen over `openharmony`: the two differ only
            // by the HarmonyOS-only `app.phone` here, and the `hms` field set is
            // the superset (see the module-wide note above `adapter_plan`).
            "sdk/default/hms/toolchains/modulecheck/app.json",
            "f1b367e07231cfb616b05a097f57ab78bd7206d7ac91ef05747ef550e552b848",
        ),
        RolePlan::file(
            ConfigRole::ModuleManifest,
            SchemaProduct::HarmonyStage,
            SchemaDialect::Draft07,
            // The SDK's module-check schema for `<module>/src/main/module.json5`,
            // i.e. the file DevEco Studio's own `ModuleSchemaProvider` answers
            // from.
            "sdk/default/hms/toolchains/modulecheck/module.json",
            "85ac44d502cf190f8e9999c56c1df98f09e8b2e77df8ecac5a5ca0e63281cfce",
        ),
        // The verified profile purposes. `pages.json` and `forms.json` are the
        // openharmony component's schemas and `backup_config.json` is the hms
        // component's; each name occurs in exactly one modulecheck directory, so
        // the path below is the whole component decision.
        RolePlan::file(
            ConfigRole::ProfileMainPages,
            SchemaProduct::HarmonyStage,
            SchemaDialect::Draft07,
            "sdk/default/openharmony/toolchains/modulecheck/pages.json",
            "58fbc36ae9a1401fb5ab7a18f504ebbd5eb564cb9b6927f659d53de7b8c69a91",
        ),
        RolePlan::file(
            ConfigRole::ProfileBackupConfig,
            SchemaProduct::HarmonyStage,
            SchemaDialect::Draft07,
            "sdk/default/hms/toolchains/modulecheck/backup_config.json",
            "fdc31ca9b0841fb9e2dc8c04504db008e9258626b5317310aba7807e588d326d",
        ),
        // `form_config.json` is the document `ValidateUtil.checkUpdateEnable`
        // runs on; its verified schema ships in the openharmony component.
        RolePlan::file(
            ConfigRole::FormConfig,
            SchemaProduct::HarmonyStage,
            SchemaDialect::Draft07,
            "sdk/default/openharmony/toolchains/modulecheck/forms.json",
            "9b0c60d61ade196e54fafc05dd0828ffd6ce78d7f759e373b46a2f39fd839ad5",
        ),
        // The two project-level build and lint configuration files. The IDE
        // ships a schema for each (see the module header for the provider
        // chains), and both are hashed like every other entry.
        //
        // `hvigor-config-schema.json` declares no `$schema`, so its dialect is
        // `Unspecified` exactly like the two hvigor build-profile schemas
        // above; `code_linter_schema.json` declares draft-07 and is read from
        // the same version-stamped `ohos-resource-*.jar` the element-resource
        // role uses. The code-linter schema is a HarmonyOS-side inspection
        // artifact, not a project resource document, so its product is
        // `HarmonyStage` rather than the jar's `Resource`.
        RolePlan::file(
            ConfigRole::ProjectHvigorConfig,
            SchemaProduct::Hvigor,
            SchemaDialect::Unspecified,
            "tools/hvigor/hvigor/res/hvigor-config-schema.json",
            "e3ec1f04678c5f67d914105634c2e01f89e73e0015e14c5144fd4f075582a018",
        ),
        RolePlan::jar_member(
            ConfigRole::ProjectCodeLinter,
            SchemaProduct::HarmonyStage,
            SchemaDialect::Draft07,
            "plugins/openharmony/lib",
            "ohos-resource-",
            "com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json",
            "ab2a8b8fcda211fa9c5c00441e3574aa55c06b811ebe2b2b231485fa5da399f0",
        ),
        // The FA legacy module configuration (`src/main/config.json`). The
        // installation ships two schemas for it (`configcheck/configSchema_
        // {rich,lite}.json`) selected by the device type in the document; a
        // layout-level role cannot choose one without reading the document, so
        // pinning either would be a confidently wrong schema. The role exists
        // for the FA overlay rule, which reads `module.deviceType` as a fact.
        RolePlan::no_schema(
            ConfigRole::FaModuleConfig,
            SchemaProduct::HarmonyStage,
            "the FA legacy config.json has rich/lite vendor schema variants \
             selected by the document's own deviceType; choosing one from the \
             path would guess a schema the file may not use",
        ),
        RolePlan::no_schema(
            ConfigRole::ProfilePayload,
            SchemaProduct::HarmonyStage,
            "only `main_pages.json`, `backup_config.json` and `form_config.json` \
             have a verified profile schema; any other profile payload's purpose is \
             unverified, and guessing one from its directory or a similar name would \
             be a confidently wrong answer",
        ),
        RolePlan::no_schema(
            ConfigRole::Unknown,
            SchemaProduct::HarmonyStage,
            "no project role claims this document",
        ),
    ]
}

/// The toolchain version, read from the installation's own path.
///
/// Two layouts are recognised, because both occur in practice and both name the
/// IDE build: hapx's toolchain directory (`api-<api>-ide-<version>/ide`, where
/// the symlink target is the bundle) and a directly installed bundle
/// (`DevEco-Studio-<version>.app/Contents`).
///
/// This is the *only* thing the adapter takes from the installation's names: it
/// needs a version to spell `ohos-resource-<version>.jar`, since that file name
/// is version-stamped. A path that names no version is an error the caller can
/// report, not a reason to search the tree.
pub fn detect_version(root: &Path) -> Result<String, String> {
    let names: Vec<&str> = root
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect();
    for name in &names {
        if let Some(index) = name.rfind("-ide-")
            && is_version_like(&name[index + "-ide-".len()..])
        {
            return Ok(name[index + "-ide-".len()..].to_string());
        }
    }
    for name in &names {
        if let Some(bundle) = name.strip_suffix(".app")
            && let Some(index) = bundle.rfind('-')
            && is_version_like(&bundle[index + 1..])
        {
            return Ok(bundle[index + 1..].to_string());
        }
    }
    Err(format!(
        "{}: no `-ide-<version>` segment and no `<name>-<version>.app` component; \
         pass the version explicitly",
        root.display()
    ))
}

/// Whether `text` looks like the dotted numeric version these names carry.
fn is_version_like(text: &str) -> bool {
    !text.is_empty()
        && text.starts_with(|character: char| character.is_ascii_digit())
        && text
            .chars()
            .all(|character| character.is_ascii_digit() || character == '.')
}

/// The reader seam: bytes in, bytes out. Implementations must be infallible
/// about *paths* — a missing file is `Ok(None)`-shaped only through `Err`, so
/// the loader can record the reason.
pub trait SchemaReader {
    /// Read a whole file. `Err` is a human-readable reason for the log and the
    /// role's `Unavailable` state.
    fn read(&self, path: &Path) -> Result<Vec<u8>, String>;

    /// List the file names directly inside `dir`, for the reader's own tests and
    /// for locating a version-stamped JAR without guessing.
    fn list_files(&self, dir: &Path) -> Result<Vec<String>, String>;
}

/// The real reader: the user's filesystem.
#[derive(Debug, Clone, Copy, Default)]
pub struct FsSchemaReader;

impl SchemaReader for FsSchemaReader {
    fn read(&self, path: &Path) -> Result<Vec<u8>, String> {
        let metadata =
            std::fs::metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
        if metadata.len() > MAX_INPUT_FILE_BYTES {
            return Err(format!(
                "{}: {} bytes is over the {MAX_INPUT_FILE_BYTES}-byte limit",
                path.display(),
                metadata.len()
            ));
        }
        std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))
    }

    fn list_files(&self, dir: &Path) -> Result<Vec<String>, String> {
        let entries =
            std::fs::read_dir(dir).map_err(|error| format!("{}: {error}", dir.display()))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| format!("{}: {error}", dir.display()))?;
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_string());
            }
        }
        names.sort();
        Ok(names)
    }
}

/// An in-memory reader, so the hermetic tests drive exactly the loader the real
/// server drives.
#[derive(Debug, Clone, Default)]
pub struct MemSchemaReader {
    files: BTreeMap<PathBuf, Vec<u8>>,
}

impl MemSchemaReader {
    pub fn new() -> MemSchemaReader {
        MemSchemaReader::default()
    }

    pub fn insert(&mut self, path: impl Into<PathBuf>, bytes: impl Into<Vec<u8>>) {
        self.files.insert(path.into(), bytes.into());
    }
}

impl SchemaReader for MemSchemaReader {
    fn read(&self, path: &Path) -> Result<Vec<u8>, String> {
        self.files
            .get(path)
            .cloned()
            .ok_or_else(|| format!("{}: not present", path.display()))
    }

    fn list_files(&self, dir: &Path) -> Result<Vec<String>, String> {
        let mut names = Vec::new();
        for path in self.files.keys() {
            if path.parent() == Some(dir)
                && let Some(name) = path.file_name().and_then(|name| name.to_str())
            {
                names.push(name.to_string());
            }
        }
        names.sort();
        Ok(names)
    }
}

/// The result of one [`load_registry`] call.
#[derive(Debug, Clone)]
pub struct SchemaLoad {
    pub registry: SchemaRegistry,
    /// How many files the reader was asked for. Reported so the load is
    /// observable as a load-time cost. (Named `file_reads` rather than `reads`
    /// so it cannot be confused with `LoadReport::reads`, which counts project
    /// provider reads.)
    pub file_reads: usize,
    /// One line per non-fatal problem (a role that degraded to `NoSchema`, a
    /// role whose schema was unavailable). Every `Loaded` role is absent here.
    pub warnings: Vec<String>,
}

impl SchemaLoad {
    pub fn identities(&self) -> Vec<SchemaIdentity> {
        ConfigRole::ALL
            .iter()
            .filter_map(|role| self.registry.identity(*role).cloned())
            .collect()
    }
}

/// Build the registry from the built-in adapter plan.
///
/// No [`SchemaMirror`] is published, so an archive-backed role's fields have no
/// definition link (its Schema still validates, hovers and completes). A caller
/// that owns a cache root uses [`load_registry_with_mirror`].
pub fn load_registry(
    root: &Path,
    version: &str,
    reader: &dyn SchemaReader,
    limits: &ConfigLimits,
) -> SchemaLoad {
    load_registry_with_mirror(root, &adapter_plan(), version, reader, limits, None)
}

/// Build the registry from an explicit plan. Tests use this to pin the loader's
/// behaviour without depending on the installed toolchain.
pub fn load_registry_with_plan(
    root: &Path,
    plan: &[RolePlan],
    version: &str,
    reader: &dyn SchemaReader,
    limits: &ConfigLimits,
) -> SchemaLoad {
    load_registry_with_mirror(root, plan, version, reader, limits, None)
}

/// Build the registry, publishing a read-only representation of every
/// archive-backed Schema below `mirror`'s directory.
///
/// The mirror is written **here**, at load time, and never from a query, so a
/// definition answer can name a file the editor opens without any request having
/// to read or write anything. `None` is the honest "no cache root" state: those
/// roles report [`SchemaPresentation::Unpublished`] and answer no field
/// definitions rather than a `jar!/member` URI no editor can open.
pub fn load_registry_with_mirror(
    root: &Path,
    plan: &[RolePlan],
    version: &str,
    reader: &dyn SchemaReader,
    limits: &ConfigLimits,
    mirror: Option<&SchemaMirror>,
) -> SchemaLoad {
    let mut states: BTreeMap<ConfigRole, RoleSchemaState> = BTreeMap::new();
    let mut compiled: Vec<(ConfigRole, Arc<CompiledSchema>)> = Vec::new();
    let mut sources: Vec<(ConfigRole, Arc<SchemaDefinitionSource>)> = Vec::new();
    let mut warnings = Vec::new();
    let mut file_reads = 0usize;

    for entry in plan {
        let outcome = load_role(
            root,
            entry,
            version,
            reader,
            limits,
            mirror,
            &mut file_reads,
        );
        match outcome {
            Ok(Some(loaded)) => {
                states.insert(
                    entry.role,
                    RoleSchemaState::Loaded(loaded.schema.identity().clone()),
                );
                compiled.push((entry.role, Arc::new(loaded.schema)));
                if let Some(source) = loaded.source {
                    sources.push((entry.role, Arc::new(source)));
                }
            }
            Ok(None) => {
                states.insert(
                    entry.role,
                    RoleSchemaState::NoSchema {
                        reason: entry.target.origin(version),
                    },
                );
            }
            Err(reason) => {
                warnings.push(format!("{}: {reason}", entry.role.name()));
                states.insert(entry.role, RoleSchemaState::Unavailable { reason });
            }
        }
    }
    // A role the plan omitted is a plan bug, not a silent absence: say so.
    for role in ConfigRole::ALL {
        states
            .entry(*role)
            .or_insert_with(|| RoleSchemaState::Unavailable {
                reason: "the adapter plan has no entry for this role".to_string(),
            });
    }

    let mut registry = SchemaRegistry::from_states(states, limits.clone());
    for (role, schema) in compiled {
        registry.attach(role, schema);
    }
    for (role, source) in sources {
        registry.attach_source(role, source);
    }
    // The standard Schema overlays are compiled inside `from_states`, together
    // with the role states, so the load does not compile them a second time.
    SchemaLoad {
        registry,
        file_reads,
        warnings,
    }
}

/// Compile every hapx-authored standard Schema overlay declared for `role`.
///
/// The overlay documents are repository constants, so a compile failure is a
/// build defect, not a toolchain fact: a registry omits that overlay rather than
/// inventing one, and the declaration tests fail on the malformed document.
pub fn compile_standard_overlays(
    role: ConfigRole,
    limits: &ConfigLimits,
) -> Result<Vec<StandardOverlaySchema>, String> {
    let mut overlays = Vec::new();
    for rule in standard_schema_rules_for(role) {
        let value: serde_json::Value = serde_json::from_str(rule.schema)
            .map_err(|error| format!("{}: overlay is not JSON: {error}", rule.id))?;
        let bytes = rule.schema.as_bytes();
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        let identity = SchemaIdentity {
            role,
            product: SchemaProduct::Hvigor,
            version: OVERLAY_REVISION.to_string(),
            dialect: SchemaDialect::Draft07,
            sha256: digest,
            source: super::SchemaSource::Bundled,
            origin: format!("{OVERLAY_SOURCE}://standard-schema/{}", rule.id),
            adapter: OVERLAY_REVISION,
            license: "hapx-authored standard JSON Schema overlay; vendor bytes are not copied",
            amendment: None,
        };
        let schema = compile::compile(&value, identity, limits)
            .map_err(|error| format!("{}: overlay failed to compile: {error}", rule.id))?;
        overlays.push(StandardOverlaySchema {
            rule_id: rule.id,
            diagnostic: rule.diagnostic,
            origin: rule.origin,
            schema: Arc::new(schema),
        });
    }
    Ok(overlays)
}

/// One role's load product: the graph the evaluator walks, plus — when the
/// bytes re-read as a sound tree and an openable representation exists — the
/// source tree a field definition's ranges are measured in.
struct LoadedRole {
    schema: CompiledSchema,
    source: Option<SchemaDefinitionSource>,
}

/// Load one role. `Ok(None)` means the plan says this role has no schema;
/// `Err` means the plan expected one and it could not be used.
fn load_role(
    root: &Path,
    entry: &RolePlan,
    version: &str,
    reader: &dyn SchemaReader,
    limits: &ConfigLimits,
    mirror: Option<&SchemaMirror>,
    file_reads: &mut usize,
) -> Result<Option<LoadedRole>, String> {
    let bytes = match &entry.target {
        SchemaTarget::NoSchema { .. } => return Ok(None),
        SchemaTarget::File { path } => {
            *file_reads += 1;
            reader.read(&root.join(path))?
        }
        SchemaTarget::JarMember { dir, stem, member } => {
            let jar_path = root.join(dir).join(format!("{stem}{version}.jar"));
            *file_reads += 1;
            let archive = reader.read(&jar_path)?;
            let budget = MAX_INPUT_FILE_BYTES.min(u32::MAX as u64) as usize;
            match jar::read_member(&archive, member, budget)? {
                Some(bytes) => bytes,
                None => {
                    // A member that moved between builds is the one failure a
                    // reader of these logs cannot diagnose from the missing name
                    // alone, so the same-named members are listed.
                    let leaf = member.rsplit('/').next().unwrap_or(member);
                    let candidates: Vec<String> = jar::member_names(&archive)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|name| name.ends_with(leaf))
                        .take(4)
                        .collect();
                    let hint = if candidates.is_empty() {
                        String::new()
                    } else {
                        format!("; same-named members: {}", candidates.join(", "))
                    };
                    return Err(format!(
                        "{}: member {member} is not in the archive{hint}",
                        jar_path.display()
                    ));
                }
            }
        }
    };
    let digest: [u8; 32] = Sha256::digest(&bytes).into();
    if digest != entry.expected_sha256 {
        return Err(format!(
            "{}: SHA-256 {} does not match the verified {}",
            entry.target.origin(version),
            sha256_hex(&digest),
            sha256_hex(&entry.expected_sha256)
        ));
    }
    let presentation = presentation(root, entry, version, &bytes, digest, mirror);
    let text = String::from_utf8(bytes)
        .map_err(|error| format!("{}: not UTF-8: {error}", entry.target.origin(version)))?;
    let mut value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("{}: not JSON: {error}", entry.target.origin(version)))?;
    let amendment = apply_amendments(&mut value, entry.role)?;
    let declared = compile::declared_dialect(&value);
    if entry.dialect != SchemaDialect::Unspecified
        && declared != SchemaDialect::Unspecified
        && declared != entry.dialect
    {
        return Err(format!(
            "{}: declares dialect {}, the adapter verified {}",
            entry.target.origin(version),
            declared.name(),
            entry.dialect.name()
        ));
    }
    let identity = SchemaIdentity {
        role: entry.role,
        product: entry.product,
        version: version.to_string(),
        dialect: entry.dialect,
        sha256: digest,
        source: super::SchemaSource::Toolchain,
        origin: entry.target.origin(version),
        adapter: ADAPTER,
        license: TOOLCHAIN_LICENSE,
        amendment,
    };
    let schema = compile::compile(&value, identity, limits)?;
    // A Schema whose own bytes do not re-read as a sound, unbudgeted tree has no
    // honest byte ranges to hand out, so it keeps validating and loses its
    // definition links. Nothing is fabricated from a tree that dropped bytes.
    let source = SchemaDefinitionSource::build(&text, presentation, limits);
    Ok(Some(LoadedRole { schema, source }))
}

/// Where the editor can open this role's bytes.
///
/// A file-backed Schema is already a file. An archive member is only openable
/// through [`SchemaMirror`], and a mirror that was not supplied — or that could
/// not be written — says so with the reason a definition answer reports; the
/// vendor installation is never written to, and no path outside the cache root is
/// invented.
fn presentation(
    root: &Path,
    entry: &RolePlan,
    version: &str,
    bytes: &[u8],
    digest: [u8; 32],
    mirror: Option<&SchemaMirror>,
) -> SchemaPresentation {
    match &entry.target {
        SchemaTarget::File { path } => SchemaPresentation::VendorFile {
            path: root.join(path),
        },
        SchemaTarget::JarMember { dir, stem, member } => {
            let archive = root.join(dir).join(format!("{stem}{version}.jar"));
            let origin = format!("{}!/{member}", archive.display());
            let Some(mirror) = mirror else {
                return SchemaPresentation::Unpublished {
                    reason: format!(
                        "{origin} is only readable inside its archive and no read-only                          mirror was published for it"
                    ),
                };
            };
            let digest_hex = sha256_hex(&digest);
            match mirror.publish(entry.role, &digest_hex[..16], bytes) {
                Ok(path) => SchemaPresentation::ArchiveMirror {
                    path,
                    archive,
                    member: member.clone(),
                },
                Err(reason) => SchemaPresentation::Unpublished {
                    reason: format!("{origin}: {reason}"),
                },
            }
        }
        SchemaTarget::NoSchema { reason } => SchemaPresentation::Unpublished {
            reason: reason.clone(),
        },
    }
}

/// The schema files and directories a check watch must observe to notice a
/// toolchain/schema replacement at the same path.
///
/// The paths are the adapter plan's own relative paths resolved below `root`;
/// this function only names them, so it performs no read and cannot disagree
/// with [`adapter_plan`]. `roots` are small directories that are watched
/// recursively (the version-stamped JAR directory), `dirs` are watched
/// non-recursively and hold the named files, and `files` are the exact
/// documents whose bytes the adapter loads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchemaWatchInputs {
    pub roots: Vec<PathBuf>,
    pub dirs: Vec<PathBuf>,
    pub files: Vec<PathBuf>,
}

/// Resolve [`adapter_plan`] against one toolchain root.
pub fn watch_inputs(root: &Path) -> SchemaWatchInputs {
    let mut inputs = SchemaWatchInputs::default();
    for entry in adapter_plan() {
        match &entry.target {
            SchemaTarget::File { path } => {
                let file = root.join(path);
                if let Some(parent) = file.parent() {
                    inputs.dirs.push(parent.to_path_buf());
                }
                inputs.files.push(file);
            }
            SchemaTarget::JarMember { dir, .. } => {
                inputs.roots.push(root.join(dir));
            }
            SchemaTarget::NoSchema { .. } => {}
        }
    }
    inputs.roots.sort();
    inputs.roots.dedup();
    inputs.dirs.sort();
    inputs.dirs.dedup();
    inputs.files.sort();
    inputs.files.dedup();
    inputs
}

/// A content generation of the schema adapter's input surface below `root`.
///
/// The adapter verifies every loaded schema against a fixed SHA-256, so a
/// replacement that keeps loading must be byte-identical; what this digest adds
/// is the *unloaded* surface — a missing, corrupted or version-mismatched file
/// changes the generation even though no schema identity exists to compare.
/// The digest covers the adapter plan's file bytes and the version-stamped JAR
/// entries' names and sizes (the archives themselves are large, so their bytes
/// are sampled by the loader, not hashed here).
///
/// # Cost
///
/// Reading the adapter plan's JSON files: a handful of small documents, once per
/// workspace construction, never per watch round.
pub fn schema_generation(root: &Path) -> String {
    let mut hasher = Sha256::new();
    let absorb = |bytes: &[u8], hasher: &mut Sha256| {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    };
    absorb(root.to_string_lossy().as_bytes(), &mut hasher);
    match detect_version(root) {
        Ok(version) => absorb(version.as_bytes(), &mut hasher),
        Err(_) => absorb(b"no-version", &mut hasher),
    }
    for entry in adapter_plan() {
        absorb(entry.role.name().as_bytes(), &mut hasher);
        match &entry.target {
            SchemaTarget::File { path } => {
                let file = root.join(path);
                absorb(file.to_string_lossy().as_bytes(), &mut hasher);
                match std::fs::read(&file) {
                    Ok(bytes) => absorb(&bytes, &mut hasher),
                    Err(_) => absorb(b"missing", &mut hasher),
                }
            }
            SchemaTarget::JarMember { dir, stem, member } => {
                let directory = root.join(dir);
                absorb(directory.to_string_lossy().as_bytes(), &mut hasher);
                absorb(stem.as_bytes(), &mut hasher);
                absorb(member.as_bytes(), &mut hasher);
                let mut archives: Vec<(String, u64)> = std::fs::read_dir(&directory)
                    .map(|entries| {
                        entries
                            .flatten()
                            .filter_map(|entry| {
                                let name = entry.file_name().to_str()?.to_owned();
                                if !name.starts_with(stem) || !name.ends_with(".jar") {
                                    return None;
                                }
                                let length =
                                    entry.metadata().map(|metadata| metadata.len()).ok()?;
                                Some((name, length))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                archives.sort();
                for (name, length) in archives {
                    absorb(name.as_bytes(), &mut hasher);
                    absorb(&length.to_le_bytes(), &mut hasher);
                }
            }
            SchemaTarget::NoSchema { reason } => absorb(reason.as_bytes(), &mut hasher),
        }
    }
    let digest: [u8; 32] = hasher.finalize().into();
    format!("schema-content:{}", sha256_hex(&digest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config_lang::ConfigDialect;
    use crate::config_lang::syntax::ConfigDocument;
    // The archive fixture is shared with the integration fixture, so the loader
    // and its tests agree on exactly one ZIP writer.
    use arkts_lsp_test_support::jar::build_zip;

    fn document(text: &str) -> ConfigDocument {
        ConfigDocument::parse(text, ConfigDialect::Json5)
    }

    const SMALL_SCHEMA: &str = r#"{"$schema":"http://json-schema.org/draft-07/schema#","type":"object","properties":{"name":{"type":"string"}},"additionalProperties":false}"#;

    /// A miniature of the real `hvigor-config-schema.json`, carrying the
    /// properties of the vendor file the loader and the identity assertions
    /// depend on: no `$schema` (so the plan's dialect is `Unspecified`), a root
    /// `propertyNames` whitelist, a `required` pair and a typed `execution`
    /// section. What the *evaluator* does with the real shape is pinned by
    /// `tests/configuration/project_schema.rs` against the repository's hermetic
    /// fixture, and against the vendor bytes by the `#[ignore]`d oracle.
    const HVIGOR_MINIATURE: &str = r##"{"type":"object","propertyNames":{"enum":["modelVersion","dependencies","execution"]},"required":["modelVersion","dependencies"],"properties":{"modelVersion":{"type":"string"},"dependencies":{"type":"object","additionalProperties":{"type":"string"}},"execution":{"type":"object","propertyNames":{"enum":["analyze","daemon","incremental","parallel","typeCheck","optimizationStrategy"]},"properties":{"analyze":{"type":["string","boolean"],"enum":["default","verbose","normal","advanced","ultrafine",false]},"daemon":{"type":"boolean"},"parallel":{"type":"boolean"},"optimizationStrategy":{"type":"string","enum":["memory","performance"]}}}}}"##;

    /// A miniature of the real `code_linter_schema.json`: draft-07, a root
    /// `propertyNames` whitelist, no `required` and no `additionalProperties`,
    /// and the rule-value `oneOf` (a severity integer, a severity string, or
    /// the `[severity, options]` tuple) the linter accepts.
    const LINTER_MINIATURE: &str = r##"{"$schema":"http://json-schema.org/draft-07/schema#","type":"object","propertyNames":{"enum":["files","ignore","plugins","ruleSet","rules","overrides","extRuleSet"]},"definitions":{"ruleSeverity":{"oneOf":[{"type":"integer","minimum":0,"maximum":3},{"type":"string","enum":["off","suggestion","warn","error"]}]},"rule":{"oneOf":[{"$ref":"#/definitions/ruleSeverity"},{"type":"array","items":[{"$ref":"#/definitions/ruleSeverity"},{"oneOf":[{"type":"object"},{"type":"string"}]}],"minItems":1}]}},"properties":{"files":{"type":"array","items":{"type":"string"}},"ruleSet":{"type":"array","items":{"type":"string","enum":["plugin:@typescript-eslint/recommended","plugin:@typescript-eslint/all"]}},"rules":{"type":"object","properties":{"@typescript-eslint/no-explicit-any":{"$ref":"#/definitions/rule"}}},"overrides":{"type":"array","items":{"type":"object","propertyNames":{"enum":["files","excluded","rules","extRules"]},"properties":{"files":{"type":"array","items":{"type":"string"},"contains":{"type":"string"}},"rules":{"type":"object"}}}}}}"##;

    fn plan_for(role: ConfigRole, path: &str, bytes: &[u8]) -> RolePlan {
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        RolePlan {
            role,
            product: SchemaProduct::Hvigor,
            dialect: SchemaDialect::Draft07,
            expected_sha256: digest,
            target: SchemaTarget::File {
                path: path.to_string(),
            },
        }
    }

    #[test]
    fn the_version_is_read_from_either_installation_layout() {
        assert_eq!(
            detect_version(Path::new("/x/toolchains/api-26.0.0.105-ide-26.0.0.821/ide"))
                .expect("hapx layout"),
            "26.0.0.821"
        );
        assert_eq!(
            detect_version(Path::new(
                "/Applications/DevEco-Studio-26.0.0.821.app/Contents"
            ))
            .expect("bundle layout"),
            "26.0.0.821"
        );
        let error = detect_version(Path::new("/Applications/DevEco-Studio.app/Contents"))
            .expect_err("no version in the path");
        assert!(error.contains("pass the version explicitly"), "{error}");
    }

    #[test]
    fn the_adapter_hash_literals_are_well_formed() {
        for entry in adapter_plan() {
            assert_eq!(
                sha256_hex(&entry.expected_sha256).len(),
                64,
                "{:?}",
                entry.role
            );
            if matches!(entry.target, SchemaTarget::NoSchema { .. }) {
                assert_eq!(entry.expected_sha256, [0; 32]);
            } else {
                assert_ne!(entry.expected_sha256, [0; 32], "{:?}", entry.role);
            }
        }
    }

    #[test]
    fn the_plan_covers_every_role_exactly_once() {
        let plan = adapter_plan();
        assert_eq!(plan.len(), ConfigRole::ALL.len());
        for role in ConfigRole::ALL {
            assert_eq!(
                plan.iter().filter(|entry| entry.role == *role).count(),
                1,
                "{role:?}"
            );
        }
    }

    #[test]
    fn the_stage_and_form_roles_come_from_the_sdk_modulecheck_schemas() {
        let plan = adapter_plan();
        // The two Stage-manifest roles and the form-config role are file-backed,
        // and the files are the SDK module-check schemas that DevEco Studio
        // itself answers from — not the FA-model
        // `configcheck/configSchema_*.json` (`HarmonyProfile.json`) lookalikes.
        for (role, path) in [
            (
                ConfigRole::AppManifest,
                "sdk/default/hms/toolchains/modulecheck/app.json",
            ),
            (
                ConfigRole::ModuleManifest,
                "sdk/default/hms/toolchains/modulecheck/module.json",
            ),
            (
                ConfigRole::FormConfig,
                "sdk/default/openharmony/toolchains/modulecheck/forms.json",
            ),
        ] {
            let entry = plan
                .iter()
                .find(|entry| entry.role == role)
                .expect("planned");
            assert_eq!(entry.product, SchemaProduct::HarmonyStage, "{role:?}");
            assert_eq!(entry.dialect, SchemaDialect::Draft07, "{role:?}");
            assert_eq!(
                entry.target,
                SchemaTarget::File {
                    path: path.to_string()
                },
                "{role:?}"
            );
            assert!(
                !entry.target.origin("test").contains("configcheck"),
                "{role:?} must not borrow the FA HarmonyProfile.json schema"
            );
        }
    }

    #[test]
    fn roles_without_a_verified_schema_say_why() {
        for role in [ConfigRole::ProfilePayload, ConfigRole::Unknown] {
            let entry = adapter_plan()
                .into_iter()
                .find(|entry| entry.role == role)
                .expect("planned");
            let SchemaTarget::NoSchema { reason } = entry.target else {
                panic!("{role:?} must have no schema");
            };
            assert!(reason.len() > 20, "{role:?}: {reason}");
        }
    }

    /// The two project-level roles added by `deveco-res/5`: the plan names the
    /// exact vendor source for each, with the SHA-256 verified against DevEco
    /// `26.0.0.851` recorded in full.
    ///
    /// This is the table the loader trusts, so its role/product/dialect/target
    /// spelling is what a `resultId` and a hover provenance line report; a move
    /// in the toolchain has to fail the `#[ignore]`d real-installation oracle
    /// (which re-checks these digests), never silently answer from other bytes.
    #[test]
    fn the_project_level_roles_name_their_verified_vendor_sources() {
        let plan = adapter_plan();
        let entry = plan
            .iter()
            .find(|entry| entry.role == ConfigRole::ProjectHvigorConfig)
            .expect("planned");
        assert_eq!(entry.product, SchemaProduct::Hvigor);
        assert_eq!(entry.dialect, SchemaDialect::Unspecified);
        assert_eq!(
            entry.expected_sha256,
            sha256_from_hex("e3ec1f04678c5f67d914105634c2e01f89e73e0015e14c5144fd4f075582a018"),
            "the recorded digest is the one verified against 26.0.0.851"
        );
        assert_eq!(
            entry.target.origin("26.0.0.851"),
            "tools/hvigor/hvigor/res/hvigor-config-schema.json"
        );

        let entry = plan
            .iter()
            .find(|entry| entry.role == ConfigRole::ProjectCodeLinter)
            .expect("planned");
        assert_eq!(entry.product, SchemaProduct::HarmonyStage);
        assert_eq!(entry.dialect, SchemaDialect::Draft07);
        assert_eq!(
            entry.expected_sha256,
            sha256_from_hex("ab2a8b8fcda211fa9c5c00441e3574aa55c06b811ebe2b2b231485fa5da399f0"),
            "the recorded digest is the one verified against 26.0.0.851"
        );
        assert_eq!(
            entry.target,
            SchemaTarget::JarMember {
                dir: "plugins/openharmony/lib".to_string(),
                stem: "ohos-resource-".to_string(),
                member: "com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json"
                    .to_string(),
            }
        );
        // The member's archive is version-stamped, exactly like the
        // element-resource schema that shares it.
        assert_eq!(
            entry.target.origin("26.0.0.851"),
            "plugins/openharmony/lib/ohos-resource-26.0.0.851.jar!/\
             com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json"
        );
    }

    /// The two project-level roles load from the same public seam the server
    /// drives: one file read each, hash verification included, with the real
    /// plan's paths and the fixture bytes the tests own.
    ///
    /// The code-linter role's bytes come from a **JAR member**, standing up the
    /// version-stamped archive in memory, so the member path (not only the
    /// file path) is exercised hermetically.
    #[test]
    fn the_project_level_roles_load_through_the_real_plan_paths() {
        let root = Path::new("/toolchain");
        let version = "26.0.0.851";
        let mut reader = MemSchemaReader::new();
        let mut plan: Vec<RolePlan> = adapter_plan()
            .into_iter()
            .filter(|entry| {
                matches!(
                    entry.role,
                    ConfigRole::ProjectHvigorConfig | ConfigRole::ProjectCodeLinter
                )
            })
            .collect();
        assert_eq!(plan.len(), 2, "both project-level roles are planned");
        let mut archive: Option<Vec<u8>> = None;
        for entry in &mut plan {
            let bytes = match entry.role {
                ConfigRole::ProjectHvigorConfig => {
                    reader.insert(
                        root.join("tools/hvigor/hvigor/res/hvigor-config-schema.json"),
                        HVIGOR_MINIATURE.as_bytes().to_vec(),
                    );
                    HVIGOR_MINIATURE.as_bytes().to_vec()
                }
                ConfigRole::ProjectCodeLinter => {
                    let archive = archive.get_or_insert_with(|| {
                        build_zip(&[(
                            "com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json",
                            8,
                            LINTER_MINIATURE.as_bytes(),
                        )])
                    });
                    let path = root.join("plugins/openharmony/lib/ohos-resource-26.0.0.851.jar");
                    reader.insert(path, archive.clone());
                    LINTER_MINIATURE.as_bytes().to_vec()
                }
                other => panic!("{other:?} is not a project-level role"),
            };
            entry.expected_sha256 = Sha256::digest(&bytes).into();
        }
        let load = load_registry_with_plan(root, &plan, version, &reader, &ConfigLimits::default());
        assert!(load.warnings.is_empty(), "{:?}", load.warnings);
        assert_eq!(load.file_reads, 2, "one read per role");

        let hvigor = load
            .registry
            .identity(ConfigRole::ProjectHvigorConfig)
            .expect("the hvigor-config schema must load");
        assert_eq!(
            hvigor.origin,
            "tools/hvigor/hvigor/res/hvigor-config-schema.json"
        );
        assert_eq!(hvigor.dialect, SchemaDialect::Unspecified);
        assert_eq!(hvigor.version, version);
        assert_eq!(hvigor.adapter, ADAPTER);

        let linter = load
            .registry
            .identity(ConfigRole::ProjectCodeLinter)
            .expect("the code-linter schema must load");
        assert_eq!(
            linter.origin,
            "plugins/openharmony/lib/ohos-resource-26.0.0.851.jar!/\
             com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json"
        );
        assert_eq!(linter.dialect, SchemaDialect::Draft07);
        assert_eq!(linter.adapter, ADAPTER);
        assert_eq!(linter.version, version);
        assert_eq!(linter.product, SchemaProduct::HarmonyStage);
        assert!(
            load.registry
                .compiled(ConfigRole::ProjectCodeLinter)
                .is_some()
        );
    }

    /// Every archive failure the code-linter role can hit is an explicit,
    /// named `Unavailable`: the archive is missing, the member moved, the
    /// member is named twice (an ambiguous archive), or the bytes are not the
    /// verified ones.
    #[test]
    fn the_code_linter_role_names_every_archive_failure() {
        let root = Path::new("/toolchain");
        let jar_path = root.join("plugins/openharmony/lib/ohos-resource-26.0.0.851.jar");
        let member = "com/huawei/deveco/res/ohos/json/schema/code_linter_schema.json";
        let plan = |expected: [u8; 32]| {
            vec![RolePlan::jar_member(
                ConfigRole::ProjectCodeLinter,
                SchemaProduct::HarmonyStage,
                SchemaDialect::Draft07,
                "plugins/openharmony/lib",
                "ohos-resource-",
                member,
                &sha256_hex(&expected),
            )]
        };
        let expected: [u8; 32] = Sha256::digest(LINTER_MINIATURE.as_bytes()).into();

        // 1. No archive at all.
        let reader = MemSchemaReader::new();
        let load = load_registry_with_plan(
            root,
            &plan(expected),
            "26.0.0.851",
            &reader,
            &ConfigLimits::default(),
        );
        let state = load.registry.state(ConfigRole::ProjectCodeLinter);
        assert_eq!(state.name(), "unavailable", "{state:?}");
        assert!(
            state.reason().expect("a reason").contains("not present"),
            "{state:?}"
        );
        assert!(
            load.registry
                .compiled(ConfigRole::ProjectCodeLinter)
                .is_none()
        );

        // 2. The member moved between builds (here: into a subdirectory of the
        //    same package). The same-named members are listed, because that is
        //    the one diagnosis the missing name alone cannot give.
        let mut reader = MemSchemaReader::new();
        reader.insert(
            jar_path.clone(),
            build_zip(&[(
                "com/huawei/deveco/res/ohos/json/schema/moved/code_linter_schema.json",
                0,
                b"{}",
            )]),
        );
        let load = load_registry_with_plan(
            root,
            &plan(expected),
            "26.0.0.851",
            &reader,
            &ConfigLimits::default(),
        );
        let state = load.registry.state(ConfigRole::ProjectCodeLinter);
        assert_eq!(state.name(), "unavailable", "{state:?}");
        let reason = state.reason().expect("a reason");
        assert!(reason.contains("is not in the archive"), "{reason}");
        assert!(
            reason.contains("schema/moved/code_linter_schema.json"),
            "the same-named members are the hint: {reason}"
        );

        // 3. The member is listed twice: an ambiguous archive has no verified
        //    bytes, which is an error rather than a first match.
        let mut reader = MemSchemaReader::new();
        reader.insert(
            jar_path.clone(),
            build_zip(&[(member, 8, LINTER_MINIATURE.as_bytes()), (member, 0, b"{}")]),
        );
        let load = load_registry_with_plan(
            root,
            &plan(expected),
            "26.0.0.851",
            &reader,
            &ConfigLimits::default(),
        );
        let state = load.registry.state(ConfigRole::ProjectCodeLinter);
        assert_eq!(state.name(), "unavailable", "{state:?}");
        assert!(
            state
                .reason()
                .expect("a reason")
                .contains("is listed 2 times"),
            "{state:?}"
        );

        // 4. The bytes are not the verified ones.
        let mut reader = MemSchemaReader::new();
        reader.insert(
            jar_path,
            build_zip(&[(member, 8, br#"{"different":"bytes"}"#)]),
        );
        let load = load_registry_with_plan(
            root,
            &plan(expected),
            "26.0.0.851",
            &reader,
            &ConfigLimits::default(),
        );
        let state = load.registry.state(ConfigRole::ProjectCodeLinter);
        assert_eq!(state.name(), "unavailable", "{state:?}");
        assert!(
            state
                .reason()
                .expect("a reason")
                .contains("does not match the verified"),
            "{state:?}"
        );
    }

    /// A schema that cannot be compiled is an `Unavailable` naming the budget,
    /// not a silently half-answered role: the loader refuses to answer from a
    /// schema it could not build.
    #[test]
    fn a_schema_over_the_node_budget_is_unavailable_and_names_the_limit() {
        let mut reader = MemSchemaReader::new();
        reader.insert(
            "/toolchain/hvigor-config-schema.json",
            HVIGOR_MINIATURE.as_bytes().to_vec(),
        );
        let plan = vec![plan_for(
            ConfigRole::ProjectHvigorConfig,
            "hvigor-config-schema.json",
            HVIGOR_MINIATURE.as_bytes(),
        )];
        let limits = ConfigLimits {
            max_schema_nodes: 4,
            ..ConfigLimits::default()
        };
        let load =
            load_registry_with_plan(Path::new("/toolchain"), &plan, "test", &reader, &limits);
        let state = load.registry.state(ConfigRole::ProjectHvigorConfig);
        assert_eq!(state.name(), "unavailable", "{state:?}");
        assert!(
            state
                .reason()
                .expect("a reason")
                .contains("exceeds the 4-node budget"),
            "{state:?}"
        );
        assert!(
            load.registry
                .compiled(ConfigRole::ProjectHvigorConfig)
                .is_none()
        );
    }

    #[test]
    fn a_verified_file_loads_and_records_its_identity() {
        let mut reader = MemSchemaReader::new();
        reader.insert("/toolchain/schema.json", SMALL_SCHEMA.as_bytes().to_vec());
        let plan = vec![plan_for(
            ConfigRole::ProjectBuildProfile,
            "schema.json",
            SMALL_SCHEMA.as_bytes(),
        )];
        let load = load_registry_with_plan(
            Path::new("/toolchain"),
            &plan,
            "test",
            &reader,
            &ConfigLimits::default(),
        );
        assert_eq!(load.file_reads, 1);
        assert!(load.warnings.is_empty(), "{:?}", load.warnings);
        let identity = load
            .registry
            .identity(ConfigRole::ProjectBuildProfile)
            .expect("loaded");
        assert_eq!(identity.adapter, ADAPTER);
        assert_eq!(identity.origin, "schema.json");
        assert_eq!(identity.dialect, SchemaDialect::Draft07);
        assert_eq!(identity.license, TOOLCHAIN_LICENSE);
        let expected: [u8; 32] = Sha256::digest(SMALL_SCHEMA.as_bytes()).into();
        assert_eq!(identity.sha256_hex(), sha256_hex(&expected));
        // The provenance line a hover or a log line shows names the source, the
        // build, the digest and the licensing basis.
        let provenance = identity.provenance();
        assert!(provenance.contains("toolchain"), "{provenance}");
        assert!(provenance.contains("schema.json"), "{provenance}");
        assert!(provenance.contains("build test"), "{provenance}");
        assert!(
            provenance.contains(&sha256_hex(&expected)[..16]),
            "{provenance}"
        );
        assert!(provenance.contains(TOOLCHAIN_LICENSE), "{provenance}");
        assert!(
            load.registry
                .compiled(ConfigRole::ProjectBuildProfile)
                .is_some()
        );
    }

    /// The amendment's exact pointer, in a miniature ModuleManifest schema whose
    /// unconditional enum holds only the value the `hms` component ships.
    const AMENDABLE: &str = r#"{"type":"object","properties":{"module":{"type":"object",
        "properties":{"extensionAbilities":{"type":"array","items":{"type":"object",
        "properties":{"type":{"enum":["form","liveViewCard"]}}}}}}}}"#;

    #[test]
    fn the_recorded_amendment_widens_the_enum_and_is_recorded_in_the_identity() {
        let mut reader = MemSchemaReader::new();
        reader.insert("/toolchain/module.json", AMENDABLE.as_bytes().to_vec());
        let plan = vec![plan_for(
            ConfigRole::ModuleManifest,
            "module.json",
            AMENDABLE.as_bytes(),
        )];
        let load = load_registry_with_plan(
            Path::new("/toolchain"),
            &plan,
            "test",
            &reader,
            &ConfigLimits::default(),
        );
        assert!(load.warnings.is_empty(), "{:?}", load.warnings);
        let token = amendments()
            .iter()
            .find(|entry| entry.role == ConfigRole::ModuleManifest)
            .expect("the recorded amendment")
            .token;
        let identity = load
            .registry
            .identity(ConfigRole::ModuleManifest)
            .expect("loaded");
        assert_eq!(identity.amendment, Some(token));
        assert!(identity.short_token().ends_with(token), "{identity:?}");
        assert!(
            identity.provenance().contains("amended"),
            "{}",
            identity.provenance()
        );

        // The union answers both components' legal values...
        let both = r#"{"module":{"extensionAbilities":[{"type":"sysPicker/camera"},{"type":"liveViewCard"}]}}"#;
        for good in [
            r#"{"module":{"extensionAbilities":[{"type":"sysPicker/camera"}]}}"#,
            r#"{"module":{"extensionAbilities":[{"type":"liveViewCard"}]}}"#,
            both,
        ] {
            let diagnostics = load
                .registry
                .validate(&document(good), ConfigRole::ModuleManifest);
            assert!(diagnostics.is_empty(), "{good}: {diagnostics:?}");
        }
        // ...and the widening is bounded: neither a typo nor an unrelated
        // string is accepted.
        for bad in ["bogus", "sysPickr/camera", "sysPicker/camera2"] {
            let text = format!(r#"{{"module":{{"extensionAbilities":[{{"type":"{bad}"}}]}}}}"#);
            let diagnostics = load
                .registry
                .validate(&document(&text), ConfigRole::ModuleManifest);
            assert!(
                diagnostics
                    .iter()
                    .any(|diagnostic| diagnostic.code == "schema-enum"),
                "{bad}: {diagnostics:?}"
            );
        }
    }

    #[test]
    fn an_amendment_that_no_longer_matches_the_bytes_is_unavailable() {
        // The bytes hash-check, but they have no such pointer: the recorded
        // amendment cannot be applied, so the role must not claim a widened
        // answer it did not produce.
        let mut reader = MemSchemaReader::new();
        reader.insert("/toolchain/module.json", SMALL_SCHEMA.as_bytes().to_vec());
        let plan = vec![plan_for(
            ConfigRole::ModuleManifest,
            "module.json",
            SMALL_SCHEMA.as_bytes(),
        )];
        let load = load_registry_with_plan(
            Path::new("/toolchain"),
            &plan,
            "test",
            &reader,
            &ConfigLimits::default(),
        );
        let state = load.registry.state(ConfigRole::ModuleManifest);
        assert_eq!(state.name(), "unavailable", "{state:?}");
        assert!(
            state
                .reason()
                .expect("reason")
                .contains("stage-extension-type-union/1"),
            "{state:?}"
        );
        assert!(load.registry.compiled(ConfigRole::ModuleManifest).is_none());
    }

    #[test]
    fn every_amendment_names_a_role_a_pointer_a_value_and_a_reason() {
        for amendment in amendments() {
            assert!(!amendment.token.is_empty(), "{amendment:?}");
            assert!(amendment.pointer.starts_with('/'), "{amendment:?}");
            assert!(!amendment.add.is_empty(), "{amendment:?}");
            assert!(
                amendment.reason.len() > 40,
                "an amendment must say why: {amendment:?}"
            );
            // The amendment only makes sense for a role the plan actually reads
            // from a vendor file: amending a `NoSchema` role would be dead code.
            let entry = adapter_plan()
                .into_iter()
                .find(|entry| entry.role == amendment.role)
                .expect("planned");
            assert!(
                !matches!(entry.target, SchemaTarget::NoSchema { .. }),
                "{amendment:?}"
            );
        }
    }

    #[test]
    fn a_hash_mismatch_is_unavailable_and_never_answers() {
        let mut reader = MemSchemaReader::new();
        reader.insert("/toolchain/schema.json", SMALL_SCHEMA.as_bytes().to_vec());
        let mut entry = plan_for(
            ConfigRole::ProjectBuildProfile,
            "schema.json",
            SMALL_SCHEMA.as_bytes(),
        );
        entry.expected_sha256[0] ^= 0xff;
        let load = load_registry_with_plan(
            Path::new("/toolchain"),
            &[entry],
            "test",
            &reader,
            &ConfigLimits::default(),
        );
        assert!(
            load.registry
                .compiled(ConfigRole::ProjectBuildProfile)
                .is_none()
        );
        let state = load.registry.state(ConfigRole::ProjectBuildProfile);
        assert_eq!(state.name(), "unavailable");
        assert!(state.reason().expect("reason").contains("does not match"));
    }

    #[test]
    fn a_missing_file_is_unavailable_with_the_reader_reason() {
        let reader = MemSchemaReader::new();
        let plan = vec![plan_for(
            ConfigRole::ModulePackage,
            "gone.json",
            SMALL_SCHEMA.as_bytes(),
        )];
        let load = load_registry_with_plan(
            Path::new("/toolchain"),
            &plan,
            "test",
            &reader,
            &ConfigLimits::default(),
        );
        assert_eq!(load.file_reads, 1);
        assert!(load.registry.compiled(ConfigRole::ModulePackage).is_none());
        assert!(
            load.warnings[0].contains("not present"),
            "{:?}",
            load.warnings
        );
    }

    #[test]
    fn a_dialect_mismatch_is_refused() {
        let mut reader = MemSchemaReader::new();
        reader.insert("/toolchain/schema.json", SMALL_SCHEMA.as_bytes().to_vec());
        let mut entry = plan_for(
            ConfigRole::ProjectBuildProfile,
            "schema.json",
            SMALL_SCHEMA.as_bytes(),
        );
        entry.dialect = SchemaDialect::Draft04;
        let load = load_registry_with_plan(
            Path::new("/toolchain"),
            &[entry],
            "test",
            &reader,
            &ConfigLimits::default(),
        );
        let state = load.registry.state(ConfigRole::ProjectBuildProfile);
        assert!(
            state
                .reason()
                .expect("reason")
                .contains("declares dialect draft-07")
        );
    }

    /// A missing or corrupt vendor source degrades exactly the role that names
    /// it. The other role keeps its original digest, and the hapx overlay
    /// identity is independent of the vendor bytes: it stays readable and never
    /// replaces the vendor digest.
    #[test]
    fn a_missing_or_corrupt_source_degrades_only_its_own_role() {
        use super::super::overlay::{PATH_FAMILY, overlay_identity};
        let bytes = SMALL_SCHEMA.as_bytes();
        let digest: [u8; 32] = Sha256::digest(bytes).into();
        let plan = vec![
            plan_for(
                ConfigRole::ProjectBuildProfile,
                "sdk/build_profile.json",
                bytes,
            ),
            plan_for(ConfigRole::ProjectCodeLinter, "sdk/code_linter.json", bytes),
        ];

        // The module schema is present; the code-linter schema is missing.
        let mut missing = MemSchemaReader::new();
        missing.insert(
            Path::new("/toolchain/sdk/build_profile.json"),
            bytes.to_vec(),
        );
        let load = load_registry_with_plan(
            Path::new("/toolchain"),
            &plan,
            "26.0.0.851",
            &missing,
            &ConfigLimits::default(),
        );
        let vendor = match load.registry.identity(ConfigRole::ProjectBuildProfile) {
            Some(identity) => identity,
            None => panic!(
                "the present role loads: {:?} warnings={:?}",
                load.registry.state(ConfigRole::ProjectBuildProfile),
                load.warnings
            ),
        };
        assert_eq!(vendor.sha256, digest);
        assert_eq!(
            load.registry.state(ConfigRole::ProjectCodeLinter).name(),
            "unavailable"
        );
        let overlay = overlay_identity(&PATH_FAMILY, ConfigRole::ProjectBuildProfile, &[])
            .expect("the project build profile declares path fields");
        assert!(overlay.is_applicable());
        assert_ne!(
            overlay.sha256_hex(),
            sha256_hex(&digest),
            "the overlay digest is its own, never the vendor's"
        );

        // The module bytes are corrupt; the code-linter schema still loads.
        let mut corrupt = MemSchemaReader::new();
        corrupt.insert(
            Path::new("/toolchain/sdk/build_profile.json"),
            b"{\"type\":\"object\"}".to_vec(),
        );
        corrupt.insert(Path::new("/toolchain/sdk/code_linter.json"), bytes.to_vec());
        let load = load_registry_with_plan(
            Path::new("/toolchain"),
            &plan,
            "26.0.0.851",
            &corrupt,
            &ConfigLimits::default(),
        );
        assert_eq!(
            load.registry.state(ConfigRole::ProjectBuildProfile).name(),
            "unavailable"
        );
        let linter = load
            .registry
            .identity(ConfigRole::ProjectCodeLinter)
            .expect("the untouched role keeps its identity");
        assert_eq!(linter.sha256, digest);
    }

    #[test]
    fn a_role_the_plan_omits_is_reported_rather_than_silently_absent() {
        let reader = MemSchemaReader::new();
        let load = load_registry_with_plan(
            Path::new("/toolchain"),
            &[],
            "test",
            &reader,
            &ConfigLimits::default(),
        );
        assert_eq!(load.file_reads, 0);
        for role in ConfigRole::ALL {
            let state = load.registry.state(*role);
            assert_eq!(state.name(), "unavailable", "{role:?}");
        }
    }

    /// The watch environment identity must follow the schema bytes, not just
    /// the toolchain path: a same-path replacement is a new generation.
    #[test]
    fn the_schema_generation_follows_the_adapter_files() {
        let root = tempfile::tempdir().unwrap();
        let entry = adapter_plan()
            .into_iter()
            .find_map(|entry| match entry.target {
                SchemaTarget::File { path } => Some(path),
                _ => None,
            })
            .expect("the adapter plan names at least one file");
        let path = root.path().join(&entry);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "first").unwrap();
        let first = schema_generation(root.path());

        std::fs::write(&path, "second").unwrap();
        let second = schema_generation(root.path());
        assert_ne!(
            first, second,
            "same path, different schema bytes is a different generation"
        );

        std::fs::write(&path, "first").unwrap();
        assert_eq!(
            first,
            schema_generation(root.path()),
            "identical content has one generation"
        );
    }
}
