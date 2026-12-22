//! Pure JSON5 manifest parsing and validation.
//!
//! All functions are pure: they take text and produce typed values or
//! [`ManifestError`]s with path/field context. Missing *optional* files are
//! surfaced as warnings by each consumer's model layer, not as errors here.
//!
//! HarmonyOS `*.json5` files are parsed exclusively with the `json5` crate;
//! unknown keys are ignored and optional keys use `#[serde(default)]`.
//!
//! Documents that DevEco nests under a wrapper key are decoded through that
//! wrapper, never through a flat projection that would drop it:
//! `AppScope/app.json5` under `app`
//! ([`parse_app_json5`]) and `src/main/module.json5` under `module`
//! ([`parse_module_json5`]). For `module.json5` the wrapper is the real Stage
//! shape; a document that spells the same fields at the top level is read as
//! the pre-existing **flat compatibility spelling**. That fallback is
//! deliberate and is the one place a flat body is still accepted, so it is
//! pinned by its own test; a document that declares no module body at all —
//! neither a `module` wrapper nor a flat field — is reported instead of
//! degrading to an empty manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::dependency::{DeclaredDependency, DependencyCategory};
use crate::package::PackageEntryManifest;

/// Structured parse/validation error with path and optional field context.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestError {
    /// Manifest path the error refers to (best effort).
    pub path: PathBuf,
    /// Field path context, e.g. `products[0].name`.
    pub field: Option<String>,
    pub message: String,
}

impl fmt::Display for ManifestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)?;
        if let Some(field) = &self.field {
            write!(f, " (field `{field}`)")?;
        }
        write!(f, " in {}", self.path.display())
    }
}

impl std::error::Error for ManifestError {}

/// `build-profile.json5`
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BuildProfile {
    pub app: Option<AppManifest>,
    pub modules: Vec<ModuleRef>,
    pub products: Vec<ProductRef>,
    pub sdk: SdkVersions,
    /// `products[].buildOption.strictMode` (see [`StrictMode`]).
    pub strict_mode: StrictMode,
    /// `app.buildModeSet[].name`, in declaration order (a top-level
    /// `buildModeSet` is tolerated like `products`). A build mode names a
    /// build-time selection; it states no analysis fact of its own, so this is
    /// the declared vocabulary a request is validated against.
    pub build_modes: Vec<String>,
}

/// `strictMode` of a product's `buildOption` (`build-profile.json5`).
///
/// The one flag a resolution consumer reads is
/// [`case_sensitive_check`](Self::case_sensitive_check): HarmonyOS's
/// `caseSensitiveCheck` makes the compiler resolve an import path **by the
/// exact spelling of every path segment**, so `../routerModule` is an error on a
/// project whose real directory is `RouterModule` even where the host
/// filesystem answers the wrongly-cased spelling (macOS's default volume is
/// case-insensitive). A project that does not declare it keeps the host
/// filesystem's own case semantics, which is what the field being absent means
/// to hvigor too.
///
/// [`Default`] is `false`: an undeclared flag is off, so a project whose
/// manifest is unreadable — or whose value is not a boolean — is resolved
/// exactly as it was before the flag was modeled, rather than gaining a rule
/// nobody declared.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StrictMode {
    pub case_sensitive_check: bool,
}

/// `AppScope/app.json5`
#[derive(Debug, Clone, PartialEq, Default)]
pub struct AppManifest {
    pub bundle_name: Option<String>,
    pub version_code: Option<u32>,
    pub version_name: Option<String>,
    /// `app.bundleType`: the project-wide bundle type. A product's own
    /// `bundleType` wins over this value; an absent field is left absent rather
    /// than guessed as `app`.
    pub bundle_type: Option<String>,
}

/// A module entry in `build-profile.json5`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleRef {
    pub name: String,
    pub src_path: String,
    /// `targets` (e.g. `default`) defined in the module manifest, with the
    /// products each one is built for.
    pub targets: Vec<TargetRef>,
    /// `dependencies`: the HSP modules this entry declares, each named by a
    /// project-relative `srcPath`.
    pub dependencies: Vec<ModuleDependencyRef>,
}

/// One `targets[]` entry of a `build-profile.json5` module entry.
///
/// A target names a build variant of one module; `applyToProducts` is the
/// binding that says which of the project's products build it. Both halves are
/// kept exactly as declared: the parser never invents a product binding for a
/// target the manifest left unbound, because an absent `applyToProducts`, a
/// declared-but-empty one and a list naming other products are three different
/// facts, and only the documents can tell them apart. Which targets a build
/// then selects is [`super::target_selection`]'s rule.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TargetRef {
    pub name: String,
    /// `applyToProducts`: the products this target is built for. `None` when
    /// the manifest declared no `applyToProducts` for it at all — which
    /// [`super::target_selection`] reads as "the `default` product builds it" —
    /// and `Some` (possibly empty) when it did.
    pub apply_to_products: Option<Vec<String>>,
}

/// One declared module (HSP) dependency, as a manifest spells it.
///
/// HarmonyOS declares an HSP dependency in two places, and both are kept as
/// **declared**: a `build-profile.json5` module entry's `dependencies` names a
/// project-relative `srcPath`, and the module's own `src/main/module.json5`
/// `dependencies` names a `moduleName`. Resolving either to a module of *this*
/// project is the consumer's job ([`crate::dependencies::module_dependencies`]),
/// not the parser's — a parser that resolved paths would have to own the
/// project's module list.
///
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModuleDependencyRef {
    /// Project-relative module directory (`build-profile.json5` form).
    pub src_path: Option<String>,
    /// The dependency's module name (`module.json5` form).
    pub module_name: Option<String>,
}

impl ModuleDependencyRef {
    /// How this declaration spells the dependency, for a stable order and for a
    /// message that names what the manifest actually said.
    pub fn spelling(&self) -> ModuleDependencySpelling {
        if self.src_path.is_some() {
            ModuleDependencySpelling::ProjectPath
        } else {
            ModuleDependencySpelling::ModuleName
        }
    }

    /// The dependency's identity as declared: the `moduleName`, or the
    /// `srcPath`'s last segment for a path-spelled edge. `None` for an entry
    /// that names neither, which declares nothing.
    pub fn declared(&self) -> Option<String> {
        self.module_name
            .clone()
            .filter(|name| !name.is_empty())
            .or_else(|| {
                self.src_path
                    .as_deref()
                    .map(|path| path.rsplit('/').next().unwrap_or(path).trim().to_string())
            })
            .filter(|name| !name.is_empty())
    }
}

/// Which manifest a declared module dependency came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ModuleDependencySpelling {
    /// `build-profile.json5`: a project-relative `srcPath`.
    ProjectPath,
    /// `src/main/module.json5`: the dependency's `moduleName`.
    ModuleName,
}

impl ModuleDependencySpelling {
    pub const fn name(self) -> &'static str {
        match self {
            ModuleDependencySpelling::ProjectPath => "src-path",
            ModuleDependencySpelling::ModuleName => "module-name",
        }
    }
}

/// A product entry in `build-profile.json5`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProductRef {
    pub name: String,
    pub modules: Vec<String>,
    /// The SDK versions *this product declaration* names, with no fallback to
    /// the project-level spelling or another product's values.
    ///
    /// [`BuildProfile::sdk`] is the project-wide projection ([`resolve_sdk`]):
    /// it answers "which SDK does a build of this project read" and therefore
    /// walks top level → `app` → first product. A consumer that reports one
    /// product's own declaration (the `hapx metadata` contract) must not
    /// inherit another product's values, so the per-product facts live here
    /// instead of being re-parsed from the text.
    pub sdk: SdkVersions,
    /// The product's declared `buildOption` map, exactly as the document spells
    /// it. The project-wide `strict_mode` projection is derived from it, but this
    /// record keeps the whole effective option set so a host can retain and
    /// isolate a product context instead of re-reading the manifest.
    pub build_option: BTreeMap<String, serde_json::Value>,
    /// The SDK versions a build of **this** product reads: the product's own
    /// fields win, then its `buildOption` entries, then the project-level and
    /// `app` fallbacks. Unlike [`sdk`](Self::sdk) this is the effective
    /// per-product answer, so selecting another product never inherits the
    /// first product's values.
    pub resolved_sdk: SdkVersions,
    /// `bundleType` as this product declares it (`app`, `atomicService`,
    /// `shared`, …); `None` leaves the project-wide `app.bundleType` fallback to
    /// the consumer.
    pub bundle_type: Option<String>,
    /// `runtimeOS` as this product declares it; `None` is not read as
    /// HarmonyOS or OpenHarmony by inference.
    pub runtime_os: Option<String>,
    /// `compatibleSdkVersionStage` as this product declares it (the API 12 beta
    /// selector). Kept verbatim; the version comparison does not invent a stage
    /// when it is absent.
    pub compatible_sdk_version_stage: Option<String>,
    /// `arkTSVersion` as this product declares it (`"1.0"`, `"1.1"`, `"1.2"`).
    ///
    /// Kept verbatim: it is the product's own syntax-toolchain declaration.
    /// `"1.2"` is the static ETS opt-in the language layer reads; an absent
    /// value is not read as any version, and no other product's value fills it.
    pub ark_ts_version: Option<String>,
}

/// The `arkTSVersion` product declaration that selects the static ETS
/// (ArkTS 1.2) syntax toolchain.
pub const STATIC_ETS_ARK_TS_VERSION: &str = "1.2";

impl ProductRef {
    /// Whether this product declares the static ETS syntax toolchain (`1.2`).
    pub fn opts_into_static_ets(&self) -> bool {
        self.ark_ts_version.as_deref() == Some(STATIC_ETS_ARK_TS_VERSION)
    }
}

/// Whether `module` is unambiguously opted in to static ETS by the products
/// that cover it.
///
/// A product covers a module when its `modules` list names it, or when the
/// list is empty (an omitted list covers every module). Static mode is
/// deliberately conservative: **every** covering product must declare
/// `arkTSVersion: "1.2"`; a module covered by no product, or by any product
/// that does not opt in, stays ordinary ArkTS 1.1. Passing the pairs
/// `(product.modules, product.ark_ts_version)` lets the strict and lenient
/// project models share this one rule.
pub fn module_opts_into_static_ets<'a>(
    products: impl IntoIterator<Item = (&'a [String], Option<&'a str>)>,
    module: &str,
) -> bool {
    let mut covered = false;
    for (modules, version) in products {
        if !modules.is_empty() && !modules.iter().any(|name| name == module) {
            continue;
        }
        if version != Some(STATIC_ETS_ARK_TS_VERSION) {
            return false;
        }
        covered = true;
    }
    covered
}

/// `oh-package.json5` of a module.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OhPackage {
    pub name: String,
    pub version: String,
    /// `dependencies` and `devDependencies` merged; name -> constraint.
    ///
    /// This is the historical view the resource layer consumed. It is kept for
    /// its one remaining consumer and is **not** the declaration model: the
    /// merged map cannot say which list an edge came from, so the facts live in
    /// [`Self::declared`].
    pub dependencies: BTreeMap<String, String>,
    /// One record per declared edge, in `dependencies`, `devDependencies`,
    /// `optionalDependencies` order and name order inside each list.
    ///
    /// The category survives here: the pre-fix parse merged the
    /// lists before any consumer could retain it.
    pub declared: Vec<DeclaredDependency>,
}

/// `oh_modules/.ohpm/lock.json5`
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LockFile {
    /// package name -> resolved version.
    pub packages: BTreeMap<String, String>,
}

/// The evidence one **store** lock document contributes, or an explicit
/// statement that this build does not know its format.
///
/// `hapx metadata` must never describe an unknown lock as if it were empty: an
/// unknown version is a fact about the input, so it is returned as
/// [`ScopeLockEvidence::Unsupported`] instead of being folded into "no
/// packages". A syntactically invalid document is still a [`ManifestError`] —
/// the file exists and is broken, which is a project error, not an unknown
/// dialect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScopeLockEvidence {
    /// Package name -> every version this scope's lock records for it. A flat
    /// lock can record more than one version of one name (one for a nested
    /// install), so the evidence keeps the set instead of picking one.
    Supported(BTreeMap<String, BTreeSet<String>>),
    /// Valid JSON5 whose version or shape this build does not support.
    Unsupported {
        /// The declared version spelling (`lockfileVersion` as text, or the
        /// current `lockVersion` string), when the document had one.
        version: Option<String>,
        /// Stable reason naming what was not supported.
        reason: String,
    },
}

impl ScopeLockEvidence {
    /// The packages this evidence proves, or `None` when the format is
    /// unsupported. Never conflates "no packages" with "unknown format".
    pub fn packages(&self) -> Option<&BTreeMap<String, BTreeSet<String>>> {
        match self {
            ScopeLockEvidence::Supported(packages) => Some(packages),
            ScopeLockEvidence::Unsupported { .. } => None,
        }
    }
}

/// The evidence a project-level `oh-package-lock.json5` contributes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProjectLockEvidence {
    /// A supported versioned document.
    Supported(ProjectLock),
    /// Valid JSON5 whose version or shape this build does not support.
    Unsupported {
        version: Option<String>,
        reason: String,
    },
}

impl ProjectLockEvidence {
    /// The parsed document, or `None` when the format is unsupported.
    pub fn project(&self) -> Option<&ProjectLock> {
        match self {
            ProjectLockEvidence::Supported(project) => Some(project),
            ProjectLockEvidence::Unsupported { .. } => None,
        }
    }
}

/// One installed package entry of a project-level `oh-package-lock.json5`.
///
/// The project lock is the document ohpm writes next to the project/module
/// `oh-package.json5`; it is **not** the store lock
/// (`oh_modules/.ohpm/lock.json5`) and the two are never treated as
/// equivalent. Only the fields `hapx metadata` uses as evidence are modelled:
/// the package name, the resolved version and the provenance strings. Unknown
/// fields are ignored.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProjectLockPackage {
    /// The package's declared `name`, when the entry carries one.
    pub name: Option<String>,
    /// The resolved version this lock records.
    pub version: Option<String>,
    /// The `resolved` URL/tarball the lock records. Reported as provenance
    /// only; the metadata graph never fetches it.
    pub resolved: Option<String>,
    /// The `integrity` digest the lock records. Reported verbatim; never
    /// verified (no network, no store access).
    pub integrity: Option<String>,
}

/// `oh-package-lock.json5` evidence.
///
/// The supported shape is the versioned document with `lockfileVersion: 3`
/// that DevEco 26 / ohpm 6 writes (recorded from a DevEco 26 `TestApp`
/// project's `oh-package-lock.json5`). `packages` is keyed by
/// `name@version` (a scoped name keeps its slash), or by an npm-derived
/// `oh_modules/<name>` path in the older spelling; the declaring package is
/// the root entry (`""`). Any other version or shape is
/// [`ProjectLockEvidence::Unsupported`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectLock {
    /// The declared `lockfileVersion` (always `3` for a supported document).
    pub lockfile_version: i64,
    /// Key -> entry, exactly as keyed in the document.
    pub packages: BTreeMap<String, ProjectLockPackage>,
}

impl ProjectLock {
    /// Package name -> every version this scope's lock records.
    ///
    /// The entry's own `name`/`version` fields win; the key spelling is the
    /// fallback for the tolerated older `oh_modules/<name>` keys. The root
    /// entry and a nested `<parent>/oh_modules/<name>` entry are not evidence
    /// for *this* scope and are skipped.
    pub fn installed_versions(&self) -> BTreeMap<String, BTreeSet<String>> {
        let mut versions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for (key, entry) in &self.packages {
            let Some((key_name, key_version)) = lock_key_facts(key) else {
                continue;
            };
            let name = entry
                .name
                .as_deref()
                .filter(|name| !name.trim().is_empty())
                .unwrap_or(key_name);
            let version = entry
                .version
                .as_deref()
                .filter(|version| !version.trim().is_empty())
                .or(key_version);
            if let Some(version) = version {
                versions
                    .entry(name.to_owned())
                    .or_default()
                    .insert(version.to_owned());
            }
        }
        versions
    }
}

/// The package name and (when the spelling carries one) version of one lock
/// key.
///
/// Recognised shapes:
///
/// * `""` — the declaring package; `None`.
/// * `oh_modules/<name>` — the older npm-derived hoisted key; name only.
/// * `oh_modules/<parent>/oh_modules/<name>` — a nested install that belongs to
///   the parent package's own scope; `None` here.
/// * `<name>@<version>` — the flat key DevEco 26 writes; a scoped name keeps
///   its slash (`@ohos/lottie@2.0.29`). A local `file:`/har key spells
///   `<name>@<path>` (`image_operation@har/image_operation.har`); the name is
///   still evidence, the path is not a version.
fn lock_key_facts(key: &str) -> Option<(&str, Option<&str>)> {
    if key.is_empty() {
        return None;
    }
    if let Some(rest) = key.strip_prefix("oh_modules/") {
        if rest.contains("/oh_modules/") {
            return None;
        }
        return Some((rest, None));
    }
    match key.rsplit_once('@') {
        Some((name, tail)) if !name.is_empty() => {
            let version = (!tail.is_empty()
                && !tail.contains('/')
                && tail.starts_with(|c: char| c.is_ascii_digit()))
            .then_some(tail);
            Some((name, version))
        }
        _ => Some((key, None)),
    }
}

/// `<module>/src/main/module.json5`
///
/// The parsed Stage module body. A real document nests these fields under a
/// `module` key; the parser reads that wrapper (see
/// [`parse_module_json5`]) so the fields below are the manifest's own facts
/// rather than an empty projection of them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModuleManifest {
    pub name: String,
    pub device_types: Vec<String>,
    /// Source language hint from the manifest when present.
    pub language: Option<String>,
    pub src_entry: Option<String>,
    /// `module.appStartup`, when the manifest declares one.
    pub app_startup: Option<String>,
    /// `module.type` (`entry`, `feature`, `shared`, `har`, ...).
    ///
    /// Read from the Stage `module` wrapper (or the accepted flat compatibility
    /// body). The CLI does **not** consume this field: its historical
    /// kind/ability reader accepts only the wrapper spelling and keeps its own
    /// error text, so it uses [`crate::compat`] instead.
    pub module_type: Option<String>,
    /// `module.abilities[].name` in declaration order, skipping entries without
    /// a name.
    pub abilities: Vec<String>,
    /// `module.requestPermissions[].name` in declaration order, deduplicated.
    ///
    /// `None` means the field was present but at least one entry was not an
    /// object with a non-empty string name. Consumers that decide permission
    /// requirements must treat that as unknown rather than as an empty grant
    /// list.
    pub request_permissions: Option<Vec<String>>,
    /// `dependencies`: the HSP modules this module declares, each named by its
    /// `moduleName`.
    pub dependencies: Vec<ModuleDependencyRef>,
}

/// SDK versions in build-profile (`compileSdkVersion` etc.).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SdkVersions {
    pub compile: Option<String>,
    pub compatible: Option<String>,
    pub target: Option<String>,
}

// ---------------------------------------------------------------------------
// Private serde payloads. Rewriting into the public structs keeps validation
// (required fields, duplicate names) explicit and deterministic.
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct BuildProfilePayload {
    #[serde(default)]
    app: Option<AppPayload>,
    #[serde(default)]
    modules: Option<Vec<ModuleRefPayload>>,
    #[serde(default)]
    products: Option<Vec<ProductPayload>>,
    #[serde(default)]
    compile_sdk_version: Option<String>,
    #[serde(default)]
    compatible_sdk_version: Option<String>,
    #[serde(default)]
    target_sdk_version: Option<String>,
}

/// `app` object of `build-profile.json5` *and* the (possibly unwrapped)
/// `AppScope/app.json5` document. `AppScope/app.json5` nests the fields under
/// an `app` key; the self-referential `nested` field tolerates both shapes.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct AppPayload {
    #[serde(default)]
    bundle_name: Option<String>,
    #[serde(default)]
    version_code: Option<u32>,
    #[serde(default)]
    version_name: Option<String>,
    #[serde(default)]
    bundle_type: Option<String>,
    #[serde(default)]
    compile_sdk_version: Option<String>,
    #[serde(default)]
    compatible_sdk_version: Option<String>,
    #[serde(default)]
    target_sdk_version: Option<String>,
    #[serde(default)]
    products: Option<Vec<ProductPayload>>,
    /// `AppScope/app.json5` wrapper (`"app": { ... }`); unused in
    /// `build-profile.json5`.
    #[serde(default, rename = "app")]
    nested: Option<Box<AppPayload>>,
}

impl AppPayload {
    fn into_manifest(self) -> AppManifest {
        let inner = match self.nested {
            Some(nested) => *nested,
            None => self,
        };
        AppManifest {
            bundle_name: inner.bundle_name,
            version_code: inner.version_code,
            version_name: inner.version_name,
            bundle_type: inner.bundle_type,
        }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ModuleRefPayload {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    src_path: Option<String>,
    #[serde(default)]
    targets: Option<Vec<TargetPayload>>,
    #[serde(default)]
    dependencies: Option<Vec<ModuleDependencyPayload>>,
}

/// One `dependencies[]` entry of either manifest form. Both spellings are read
/// into the same payload: which one a document uses is decided by where the
/// entry came from ([`ModuleDependencyRef::spelling`]), not by which keys it
/// happens to carry.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ModuleDependencyPayload {
    #[serde(default)]
    src_path: Option<String>,
    #[serde(default)]
    module_name: Option<String>,
}

impl ModuleDependencyPayload {
    /// The declared dependency, or `None` for an entry that names neither an
    /// HSP module nor a directory — an entry no project shape reads.
    fn into_ref(self) -> Option<ModuleDependencyRef> {
        let dependency = ModuleDependencyRef {
            src_path: self.src_path.filter(|path| !path.trim().is_empty()),
            module_name: self.module_name.filter(|name| !name.trim().is_empty()),
        };
        dependency.declared().map(|_| dependency)
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TargetPayload {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    apply_to_products: Option<Vec<String>>,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
struct ProductPayload {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    modules: Option<Vec<String>>,
    #[serde(default)]
    build_option: Option<BTreeMap<String, serde_json::Value>>,
    #[serde(default)]
    compile_sdk_version: Option<String>,
    #[serde(default)]
    compatible_sdk_version: Option<String>,
    #[serde(default)]
    target_sdk_version: Option<String>,
    #[serde(default)]
    compatible_sdk_version_stage: Option<String>,
    /// Product-level ArkTS syntax-toolchain version (`arkTSVersion`).
    #[serde(default, rename = "arkTSVersion")]
    ark_ts_version: Option<String>,
    #[serde(default)]
    bundle_type: Option<String>,
    #[serde(default, rename = "runtimeOS")]
    runtime_os: Option<String>,
}

/// One `module.json5` document: the Stage `module` wrapper and the flat
/// compatibility spelling of the same body share this payload.
///
/// The self-referential `nested` field is the same shape trick
/// [`AppPayload`] uses for `AppScope/app.json5`: a wrapper's body is decoded by
/// the same rules as a flat body, so the two spellings cannot drift.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct ModuleManifestPayload {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    device_types: Option<Vec<String>>,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    src_entry: Option<String>,
    /// `module.appStartup`: a `$profile:name` reference to the startup profile
    /// document. The value is kept verbatim; resolving it against the module's
    /// resource root is the consumer's job.
    #[serde(default)]
    app_startup: Option<String>,
    // Kept as raw values so a malformed `type`/`abilities` stays as ignorable
    // as it was before the extraction: the strict typed fields below are a
    // projection of these values, not a new acceptance requirement.
    #[serde(default, rename = "type")]
    module_type: Option<serde_json::Value>,
    #[serde(default)]
    abilities: Option<serde_json::Value>,
    #[serde(default)]
    request_permissions: Option<serde_json::Value>,
    #[serde(default)]
    dependencies: Option<Vec<ModuleDependencyPayload>>,
    /// The Stage wrapper (`"module": { ... }`).
    #[serde(default, rename = "module")]
    nested: Option<Box<ModuleManifestPayload>>,
}

impl ModuleManifestPayload {
    /// Whether the document spells any known module field.
    ///
    /// A document that declares none of them is not a Stage module manifest —
    /// an `app.json5` handed in as a `module.json5`, or a misspelled wrapper —
    /// and returning an empty manifest for it would be the silent degradation
    /// this reader exists to avoid.
    fn declares_body(&self) -> bool {
        self.name.is_some()
            || self.device_types.is_some()
            || self.language.is_some()
            || self.src_entry.is_some()
            || self.request_permissions.is_some()
            || self.dependencies.is_some()
    }

    /// The body the document declared: the Stage `module` wrapper when present
    /// (it wins), otherwise the top-level flat compatibility spelling, or the
    /// structured error that says why neither is there.
    fn into_body(self, path: &Path) -> Result<ModuleManifestPayload, ManifestError> {
        match self {
            ModuleManifestPayload {
                nested: Some(nested),
                ..
            } => Ok(*nested),
            payload if payload.declares_body() => Ok(payload),
            _ => Err(field_error(
                path,
                "module",
                "missing required field `module`",
            )),
        }
    }
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct OhPackagePayload {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    dependencies: Option<BTreeMap<String, String>>,
    #[serde(default)]
    dev_dependencies: Option<BTreeMap<String, String>>,
    #[serde(default)]
    optional_dependencies: Option<BTreeMap<String, String>>,
}

/// `oh-package.json5` entry fields (`main`/`types`) of an installed package.
#[derive(Debug, Deserialize, Default)]
struct PackageEntryPayload {
    #[serde(default)]
    main: Option<String>,
    #[serde(default)]
    types: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct LockFilePayload {
    #[serde(default)]
    packages: Option<BTreeMap<String, LockPackagePayload>>,
}

/// A lock entry is `{ "version": "1.0.19", "integrity": "..." }` in practice;
/// tolerate the plain-string form some tooling emits.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum LockPackagePayload {
    Detailed {
        #[serde(default)]
        version: Option<String>,
    },
    Plain(String),
}

impl LockPackagePayload {
    fn version(self) -> Option<String> {
        match self {
            LockPackagePayload::Detailed { version } => version,
            LockPackagePayload::Plain(version) => Some(version),
        }
    }
}

// ---------------------------------------------------------------------------
// Parsers.
// ---------------------------------------------------------------------------

fn json5_error(path: &Path, err: impl fmt::Display) -> ManifestError {
    ManifestError {
        path: path.to_path_buf(),
        field: None,
        message: format!("invalid JSON5: {err}"),
    }
}

fn field_error(path: &Path, field: &str, message: impl Into<String>) -> ManifestError {
    ManifestError {
        path: path.to_path_buf(),
        field: Some(field.to_string()),
        message: message.into(),
    }
}

/// Parse `build-profile.json5`. Returns a structured error on invalid JSON5
/// or missing required fields (`modules` array is required).
pub fn parse_build_profile(
    text: &str,
    path: &std::path::Path,
) -> Result<BuildProfile, ManifestError> {
    let payload: BuildProfilePayload =
        json5::from_str(text).map_err(|err| json5_error(path, err))?;
    let BuildProfilePayload {
        app,
        modules,
        products,
        compile_sdk_version,
        compatible_sdk_version,
        target_sdk_version,
    } = payload;

    let modules =
        modules.ok_or_else(|| field_error(path, "modules", "missing required field `modules`"))?;

    let mut module_refs = Vec::with_capacity(modules.len());
    for (index, module) in modules.into_iter().enumerate() {
        let prefix = format!("modules[{index}]");
        let name = module.name.filter(|name| !name.is_empty()).ok_or_else(|| {
            field_error(
                path,
                &format!("{prefix}.name"),
                "missing required field `name`",
            )
        })?;
        let src_path = module
            .src_path
            .filter(|src| !src.is_empty())
            .ok_or_else(|| {
                field_error(
                    path,
                    &format!("{prefix}.srcPath"),
                    "missing required field `srcPath`",
                )
            })?;
        let targets = module
            .targets
            .unwrap_or_default()
            .into_iter()
            .filter_map(|target| {
                let name = target.name.filter(|name| !name.is_empty())?;
                Some(TargetRef {
                    name,
                    apply_to_products: target.apply_to_products.map(|products| {
                        products
                            .into_iter()
                            .filter(|product| !product.trim().is_empty())
                            .collect()
                    }),
                })
            })
            .collect();
        module_refs.push(ModuleRef {
            name,
            src_path,
            targets,
            dependencies: declared_dependencies(module.dependencies),
        });
    }
    for (index, module) in module_refs.iter().enumerate() {
        if let Some(first) = module_refs[..index]
            .iter()
            .position(|previous| previous.name == module.name)
        {
            return Err(field_error(
                path,
                &format!("modules[{index}].name"),
                format!(
                    "duplicate module name `{}` (first declared at modules[{first}])",
                    module.name
                ),
            ));
        }
    }

    // Products live at top level in the simplified model; tolerate the real
    // DevEco layout where they are nested under `app`.
    let product_payloads = products
        .clone()
        .or_else(|| app.as_ref().and_then(|app| app.products.clone()))
        .unwrap_or_default();
    let sdk = resolve_sdk(
        &compile_sdk_version,
        &compatible_sdk_version,
        &target_sdk_version,
        app.as_ref(),
        &product_payloads,
    );
    let strict_mode = resolve_strict_mode(&product_payloads);
    let mut product_refs = Vec::with_capacity(product_payloads.len());
    for (index, product) in product_payloads.into_iter().enumerate() {
        let prefix = format!("products[{index}]");
        let sdk = declared_sdk(&product);
        let resolved_sdk = resolve_sdk_for_product(
            &compile_sdk_version,
            &compatible_sdk_version,
            &target_sdk_version,
            app.as_ref(),
            Some(&product),
        );
        let name = product
            .name
            .filter(|name| !name.is_empty())
            .ok_or_else(|| {
                field_error(
                    path,
                    &format!("{prefix}.name"),
                    "missing required field `name`",
                )
            })?;
        product_refs.push(ProductRef {
            name,
            modules: product.modules.unwrap_or_default(),
            sdk,
            build_option: product.build_option.unwrap_or_default(),
            resolved_sdk,
            bundle_type: product.bundle_type.filter(|value| !value.is_empty()),
            runtime_os: product.runtime_os.filter(|value| !value.is_empty()),
            compatible_sdk_version_stage: product
                .compatible_sdk_version_stage
                .filter(|value| !value.is_empty()),
            ark_ts_version: product.ark_ts_version.filter(|value| !value.is_empty()),
        });
    }

    // The declaration source is the parsed document itself (see
    // [`build_modes_of`]), so the strict model and the CLI's lenient projection
    // cannot disagree on the vocabulary. The typed payload parse above already
    // proved the text is valid JSON5, so this second small parse cannot fail;
    // an empty answer is still the honest "no declaration" value.
    let build_modes = json5::from_str::<serde_json::Value>(text)
        .map(|document| build_modes_of(&document))
        .unwrap_or_default();
    let app = app.map(AppPayload::into_manifest);
    Ok(BuildProfile {
        app,
        modules: module_refs,
        products: product_refs,
        sdk,
        strict_mode,
        build_modes,
    })
}

/// The declared build-mode names of one parsed `build-profile.json5` value.
///
/// This is the **one** implementation of the vocabulary rule, used by the
/// strict manifest parser and by the CLI's lenient projection:
///
/// * a top-level `buildModeSet` wins over `app.buildModeSet` (the precedence
///   `products` uses);
/// * only a non-empty `name` string is a declaration;
/// * a repeated spelling states no second fact (first declaration wins);
/// * declaration order is kept, and no `debug`/`release` is invented — a
///   project that declares no set has an empty vocabulary.
pub fn build_modes_of(profile: &serde_json::Value) -> Vec<String> {
    let entries = profile
        .get("buildModeSet")
        .and_then(serde_json::Value::as_array)
        .or_else(|| {
            profile
                .get("app")
                .and_then(|app| app.get("buildModeSet"))
                .and_then(serde_json::Value::as_array)
        });
    let mut modes: Vec<String> = Vec::new();
    for entry in entries.into_iter().flatten() {
        let Some(name) = entry
            .get("name")
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.trim().is_empty())
        else {
            continue;
        };
        if !modes.iter().any(|declared| declared == name) {
            modes.push(name.to_owned());
        }
    }
    modes
}

/// `strictMode` resolution: the **first product, in declaration order, that
/// spells a boolean `buildOption.strictMode.caseSensitiveCheck`** decides.
///
/// The flag is a per-product build option, so which product a build reads is
/// what decides it; the declaration order is the one order the document itself
/// gives (the same order [`resolve_sdk`] reads a version from), and a later
/// product's spelling never overrides an earlier one. A product that declares
/// `strictMode` without the field, a `strictMode` that is not an object, and a
/// value that is not a boolean are all *not* declarations: the scan continues,
/// and a document that declares nothing answers [`StrictMode::default`] (off).
fn resolve_strict_mode(products: &[ProductPayload]) -> StrictMode {
    for product in products {
        if let Some(case_sensitive_check) = case_sensitive_check_field(&product.build_option) {
            return StrictMode {
                case_sensitive_check,
            };
        }
    }
    StrictMode::default()
}

/// Read `buildOption.strictMode.caseSensitiveCheck` from one product's
/// `buildOption` map, or `None` when it names no boolean there.
fn case_sensitive_check_field(
    build_option: &Option<BTreeMap<String, serde_json::Value>>,
) -> Option<bool> {
    build_option
        .as_ref()?
        .get("strictMode")?
        .get("caseSensitiveCheck")?
        .as_bool()
}

/// SDK version resolution, per field — first `Some` wins:
/// 1. top level of the document (`compileSdkVersion` …);
/// 2. the `app` object;
/// 3. `products[0]` direct fields;
/// 4. `products[0].buildOption` map entries.
fn resolve_sdk(
    top_level_compile: &Option<String>,
    top_level_compatible: &Option<String>,
    top_level_target: &Option<String>,
    app: Option<&AppPayload>,
    products: &[ProductPayload],
) -> SdkVersions {
    let product = products.first();
    let compile = first_some([
        top_level_compile.as_deref(),
        app.and_then(|app| app.compile_sdk_version.as_deref()),
        product.and_then(|product| product.compile_sdk_version.as_deref()),
        product.and_then(|product| sdk_field(&product.build_option, "compileSdkVersion")),
    ]);
    let compatible = first_some([
        top_level_compatible.as_deref(),
        app.and_then(|app| app.compatible_sdk_version.as_deref()),
        product.and_then(|product| product.compatible_sdk_version.as_deref()),
        product.and_then(|product| sdk_field(&product.build_option, "compatibleSdkVersion")),
    ]);
    let target = first_some([
        top_level_target.as_deref(),
        app.and_then(|app| app.target_sdk_version.as_deref()),
        product.and_then(|product| product.target_sdk_version.as_deref()),
        product.and_then(|product| sdk_field(&product.build_option, "targetSdkVersion")),
    ]);
    SdkVersions {
        compile,
        compatible,
        target,
    }
}

/// The SDK versions a build of **one** product reads: the product's own fields
/// win, then its `buildOption` entries, then the project-level and `app`
/// fallbacks. Unlike [`resolve_sdk`], a selected product's declaration is the
/// first layer, because "a build of this product" is exactly the question here.
fn resolve_sdk_for_product(
    top_level_compile: &Option<String>,
    top_level_compatible: &Option<String>,
    top_level_target: &Option<String>,
    app: Option<&AppPayload>,
    product: Option<&ProductPayload>,
) -> SdkVersions {
    let compile = first_some([
        product.and_then(|product| product.compile_sdk_version.as_deref()),
        product.and_then(|product| sdk_field(&product.build_option, "compileSdkVersion")),
        top_level_compile.as_deref(),
        app.and_then(|app| app.compile_sdk_version.as_deref()),
    ]);
    let compatible = first_some([
        product.and_then(|product| product.compatible_sdk_version.as_deref()),
        product.and_then(|product| sdk_field(&product.build_option, "compatibleSdkVersion")),
        top_level_compatible.as_deref(),
        app.and_then(|app| app.compatible_sdk_version.as_deref()),
    ]);
    let target = first_some([
        product.and_then(|product| product.target_sdk_version.as_deref()),
        product.and_then(|product| sdk_field(&product.build_option, "targetSdkVersion")),
        top_level_target.as_deref(),
        app.and_then(|app| app.target_sdk_version.as_deref()),
    ]);
    SdkVersions {
        compile,
        compatible,
        target,
    }
}

fn first_some<'a>(values: impl IntoIterator<Item = Option<&'a str>>) -> Option<String> {
    values.into_iter().flatten().map(str::to_owned).next()
}

/// Read an SDK key from a `buildOption` (string-value) map.
fn sdk_field<'a>(
    build_option: &'a Option<BTreeMap<String, serde_json::Value>>,
    key: &'a str,
) -> Option<&'a str> {
    build_option.as_ref()?.get(key)?.as_str()
}

/// The SDK versions one product declaration spells, for
/// [`ProductRef::sdk`].
///
/// A product's own fields win over its `buildOption` map (the same precedence
/// [`resolve_sdk`] uses inside one layer), and an absent field stays `None`:
/// this is the product's declaration, not the project-wide resolution that
/// falls back to the top level, `app`, or the first product.
fn declared_sdk(product: &ProductPayload) -> SdkVersions {
    let field = |direct: &Option<String>, key: &str| {
        direct
            .clone()
            .or_else(|| sdk_field(&product.build_option, key).map(str::to_owned))
    };
    SdkVersions {
        compile: field(&product.compile_sdk_version, "compileSdkVersion"),
        compatible: field(&product.compatible_sdk_version, "compatibleSdkVersion"),
        target: field(&product.target_sdk_version, "targetSdkVersion"),
    }
}

/// Parse `AppScope/app.json5` (optional file; callers control optionality).
pub fn parse_app_json5(text: &str, path: &std::path::Path) -> Result<AppManifest, ManifestError> {
    let payload: AppPayload = json5::from_str(text).map_err(|err| json5_error(path, err))?;
    Ok(payload.into_manifest())
}

/// Parse `<module>/src/main/module.json5`.
///
/// A Stage document nests the module body under `module`, and that wrapper is
/// what this reads: decoding the document as if the body were flat dropped
/// every real fact (`name`, `deviceTypes`, `language`, `srcEntry`,
/// `dependencies`) and answered with an empty manifest. The flat spelling is
/// still read as a compatibility path (the pre-existing fixture shape, and the
/// shape other corpora in this repository commit), but only when the document
/// actually spells a module field at the top level; a document with no module
/// body is a structured error naming the `module` field rather than an empty
/// `Ok`.
pub fn parse_module_json5(
    text: &str,
    path: &std::path::Path,
) -> Result<ModuleManifest, ManifestError> {
    let payload: ModuleManifestPayload =
        json5::from_str(text).map_err(|err| json5_error(path, err))?;
    let payload = payload.into_body(path)?;
    Ok(ModuleManifest {
        name: payload.name.unwrap_or_default(),
        device_types: payload.device_types.unwrap_or_default(),
        language: payload.language,
        src_entry: payload.src_entry,
        app_startup: payload.app_startup,
        module_type: payload
            .module_type
            .as_ref()
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned),
        abilities: payload
            .abilities
            .as_ref()
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|ability| ability.get("name")?.as_str().map(str::to_owned))
            .collect(),
        request_permissions: declared_request_permissions(payload.request_permissions),
        dependencies: declared_dependencies(payload.dependencies),
    })
}

fn declared_request_permissions(value: Option<serde_json::Value>) -> Option<Vec<String>> {
    let Some(value) = value else {
        return Some(Vec::new());
    };
    let entries = value.as_array()?;
    let mut permissions = Vec::new();
    for entry in entries {
        let name = entry.get("name")?.as_str()?;
        if name.trim().is_empty() {
            return None;
        }
        if !permissions.iter().any(|existing| existing == name) {
            permissions.push(name.to_owned());
        }
    }
    Some(permissions)
}

/// The `dependencies[]` entries of either module-manifest form, keeping only
/// the ones that name a dependency at all.
///
/// The order is the document's, and a caller that needs a total order sorts it
/// (see [`crate::dependencies::module_dependencies`]); the parser stays a
/// projection of the text.
///
fn declared_dependencies(
    entries: Option<Vec<ModuleDependencyPayload>>,
) -> Vec<ModuleDependencyRef> {
    entries
        .unwrap_or_default()
        .into_iter()
        .filter_map(ModuleDependencyPayload::into_ref)
        .collect()
}

/// The resource directories each `targets[]` entry declares in a **module**
/// `build-profile.json5`, in declaration order.
///
/// The outer vector is one entry per target; an empty inner vector means the
/// target declares none and therefore uses the module default. `None` means the
/// text is not a readable module build profile, which is different from "no
/// target declares a directory": the caller must not substitute a default for a
/// fact it could not read.
pub fn parse_module_target_resource_dirs(text: &str) -> Option<Vec<Vec<String>>> {
    let value: serde_json::Value = json5::from_str(text).ok()?;
    let object = value.as_object()?;
    let mut targets = Vec::new();
    let Some(entries) = object.get("targets") else {
        return Some(targets);
    };
    let entries = entries.as_array()?;
    for entry in entries {
        let mut directories = Vec::new();
        if let Some(resource) = entry.get("resource").and_then(serde_json::Value::as_object)
            && let Some(items) = resource
                .get("directories")
                .and_then(serde_json::Value::as_array)
        {
            for item in items {
                if let Some(directory) = item.as_str() {
                    directories.push(directory.to_string());
                }
            }
        }
        targets.push(directories);
    }
    Some(targets)
}

/// Parse `oh-package.json5`.
///
/// Every list is retained twice on purpose: the merged [`OhPackage::dependencies`]
/// view is what the resource layer historically consumed, while
/// [`OhPackage::declared`] keeps one record per written edge with its category
/// and site. A package declared in both `dependencies` and `devDependencies`
/// keeps both records (they are two written facts) and one merged entry
/// (`dependencies` wins there, as it always did).
///
/// `optionalDependencies` is parsed and recorded but deliberately **not** merged
/// into the historical view: adding it there would change which packages the
/// resource layer resolves, which is a behaviour change no evidence asks for.
pub fn parse_oh_package(text: &str, path: &std::path::Path) -> Result<OhPackage, ManifestError> {
    let payload: OhPackagePayload = json5::from_str(text).map_err(|err| json5_error(path, err))?;
    let mut dependencies = payload.dependencies.clone().unwrap_or_default();
    let mut declared: Vec<DeclaredDependency> = Vec::new();
    for (name, constraint) in payload.dependencies.unwrap_or_default() {
        declared.push(DeclaredDependency::package(
            name,
            constraint,
            DependencyCategory::Dependency,
            path.to_path_buf(),
        ));
    }
    if let Some(dev_dependencies) = payload.dev_dependencies {
        for (name, constraint) in &dev_dependencies {
            declared.push(DeclaredDependency::package(
                name.clone(),
                constraint.clone(),
                DependencyCategory::DevDependency,
                path.to_path_buf(),
            ));
        }
        for (name, constraint) in dev_dependencies {
            // `dependencies` wins when a package is declared in both lists.
            dependencies.entry(name).or_insert(constraint);
        }
    }
    if let Some(optional_dependencies) = payload.optional_dependencies {
        for (name, constraint) in optional_dependencies {
            declared.push(DeclaredDependency::package(
                name,
                constraint,
                DependencyCategory::Optional,
                path.to_path_buf(),
            ));
        }
    }
    Ok(OhPackage {
        name: payload.name.unwrap_or_default(),
        version: payload.version.unwrap_or_default(),
        dependencies,
        declared,
    })
}

/// Parse the `main`/`types` fields entry selection reads.
///
/// Unknown fields are ignored; a non-string `main`/`types` fails
/// deserialization, which entry selection treats exactly like "declares none"
/// (the index ladder still answers) while the caller reports the manifest as
/// corrupt.
pub fn parse_package_entry_fields(
    text: &str,
    path: &std::path::Path,
) -> Result<PackageEntryManifest, ManifestError> {
    let payload: PackageEntryPayload =
        json5::from_str(text).map_err(|err| json5_error(path, err))?;
    Ok(PackageEntryManifest {
        main: payload.main,
        types: payload.types,
    })
}

/// Parse `oh_modules/.ohpm/lock.json5`.
pub fn parse_lock_json5(text: &str, path: &std::path::Path) -> Result<LockFile, ManifestError> {
    let payload: LockFilePayload = json5::from_str(text).map_err(|err| json5_error(path, err))?;
    let packages = payload
        .packages
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(name, entry)| entry.version().map(|version| (name, version)))
        .collect();
    Ok(LockFile { packages })
}

/// Parse the ohpm **store** lock (`oh_modules/.ohpm/lock.json5`) as evidence.
///
/// Two recorded dialects are supported and are never conflated:
///
/// * the current DevEco 26 document (real fixture
///   `oh_modules/.ohpm/lock.json5` of a DevEco 26 `TestApp` project):
///
/// ```json5
/// {
///   lockVersion: "1.0",
///   settings: { ... },              // ignored
///   modules: { ".": { ... } },      // ignored: the manifest is the declaration source
///   packages: {
///     "@ohos/hypium@1.0.25": {
///       integrity: "sha512-...",
///       storePath: "oh_modules/.ohpm/@ohos+hypium@1.0.25",
///     },
///   },
/// }
/// ```
///
/// * the older document the repository's LSP fixtures record:
///
/// ```json5
/// {
///   lockfileVersion: 1,
///   packages: { "@ohos/hypium": { version: "1.0.19" } },
/// }
/// ```
///
/// In both dialects a package's version comes from the entry `version` when it
/// has one, else from a `name@version` key. `packages` entries may be objects
/// or plain version strings; a document with no `packages` key is an empty
/// supported lock. A document with neither version marker, an unknown value, a
/// non-object document or a non-object `packages` is
/// [`ScopeLockEvidence::Unsupported`], not an error: the file parsed, this
/// build just does not know its dialect. Invalid JSON5 remains a
/// [`ManifestError`].
pub fn parse_scope_lock_json5(
    text: &str,
    path: &std::path::Path,
) -> Result<ScopeLockEvidence, ManifestError> {
    let document: serde_json::Value =
        json5::from_str(text).map_err(|err| json5_error(path, err))?;
    let Some(object) = document.as_object() else {
        return Ok(ScopeLockEvidence::Unsupported {
            version: None,
            reason: "the lock document is not a JSON5 object".to_owned(),
        });
    };
    let declared = store_lock_version(object);
    if let Some(lock_version) = object.get("lockVersion") {
        if lock_version.as_str() != Some("1.0") {
            return Ok(ScopeLockEvidence::Unsupported {
                version: declared,
                reason: format!(
                    "unsupported lockVersion {lock_version}; this build supports \"1.0\""
                ),
            });
        }
    } else if let Some(version_value) = object.get("lockfileVersion") {
        if lockfile_version(Some(version_value)) != Some(1) {
            return Ok(ScopeLockEvidence::Unsupported {
                version: declared,
                reason: format!(
                    "unsupported lockfileVersion {version_value}; this build supports 1"
                ),
            });
        }
    } else {
        return Ok(ScopeLockEvidence::Unsupported {
            version: None,
            reason: "missing lockVersion/lockfileVersion; this build supports lockVersion \"1.0\" or lockfileVersion 1".to_owned(),
        });
    }
    let Some(packages) = object.get("packages") else {
        return Ok(ScopeLockEvidence::Supported(BTreeMap::new()));
    };
    let Some(packages) = packages.as_object() else {
        return Ok(ScopeLockEvidence::Unsupported {
            version: declared,
            reason: "`packages` is not an object".to_owned(),
        });
    };
    let mut versions: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (key, entry) in packages {
        let Some((key_name, key_version)) = lock_key_facts(key) else {
            continue;
        };
        let (name, version) = match entry {
            serde_json::Value::String(version) => (key_name, Some(version.as_str())),
            serde_json::Value::Object(entry) => (
                entry
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or(key_name),
                entry
                    .get("version")
                    .and_then(serde_json::Value::as_str)
                    .filter(|version| !version.trim().is_empty())
                    .or(key_version),
            ),
            _ => {
                return Ok(ScopeLockEvidence::Unsupported {
                    version: declared,
                    reason: format!("`packages[{key:?}]` is neither an object nor a string"),
                });
            }
        };
        if let Some(version) = version.filter(|version| !version.trim().is_empty()) {
            versions
                .entry(name.to_owned())
                .or_default()
                .insert(version.to_owned());
        }
    }
    Ok(ScopeLockEvidence::Supported(versions))
}

/// The declared store-lock version spelling, for diagnostics.
fn store_lock_version(object: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    if let Some(version) = object.get("lockVersion") {
        return match version {
            serde_json::Value::String(version) => Some(version.clone()),
            other => Some(other.to_string()),
        };
    }
    object
        .get("lockfileVersion")
        .and_then(|version| lockfile_version(Some(version)))
        .map(|version| version.to_string())
}

/// Parse the project-level `oh-package-lock.json5` as evidence.
///
/// The supported shape is the document DevEco 26 / ohpm 6 writes (real
/// fixture: a DevEco 26 `TestApp` project's `oh-package-lock.json5`):
///
/// ```json5
/// {
///   meta: { stableOrder: true, enableUnifiedLockfile: false },
///   lockfileVersion: 3,
///   specifiers: { "dayjs@^1.11.11": "dayjs@1.11.13" },   // ignored
///   packages: {
///     "dayjs@1.11.13": {
///       name: "dayjs",
///       version: "1.11.13",
///       resolved: "https://…",
///       integrity: "sha512-…",
///       registryType: "ohpm",
///     },
///     "image_operation@har/image_operation.har": {
///       name: "image_operation",
///       version: "1.0.0",
///       resolved: "har/image_operation.har",
///       registryType: "local",
///     },
///   },
/// }
/// ```
///
/// A nested `<parent>/oh_modules/<name>` key is not evidence for this scope and
/// is skipped; the older npm-derived `oh_modules/<name>` key is accepted. Only
/// `lockfileVersion`, each key and the per-entry `name`/`version`/`resolved`/
/// `integrity` strings are evidence; dependency lists, `specifiers` and
/// `resolved` are never fetched or verified. This format is **not** the store
/// lock: its version and shape are validated separately and a value this build
/// does not know is [`ProjectLockEvidence::Unsupported`].
pub fn parse_project_lock_json5(
    text: &str,
    path: &std::path::Path,
) -> Result<ProjectLockEvidence, ManifestError> {
    let document: serde_json::Value =
        json5::from_str(text).map_err(|err| json5_error(path, err))?;
    let Some(object) = document.as_object() else {
        return Ok(ProjectLockEvidence::Unsupported {
            version: None,
            reason: "the project lock is not a JSON5 object".to_owned(),
        });
    };
    let version = lockfile_version(object.get("lockfileVersion"));
    if version != Some(3) {
        return Ok(ProjectLockEvidence::Unsupported {
            version: version.map(|version| version.to_string()),
            reason: match version {
                Some(version) => {
                    format!("unsupported lockfileVersion {version}; this build supports 3")
                }
                None => "missing or non-integer lockfileVersion; this build supports 3".to_owned(),
            },
        });
    }
    let Some(packages) = object.get("packages") else {
        return Ok(ProjectLockEvidence::Unsupported {
            version: Some("3".to_owned()),
            reason: "the project lock has no `packages` object".to_owned(),
        });
    };
    let Some(packages) = packages.as_object() else {
        return Ok(ProjectLockEvidence::Unsupported {
            version: Some("3".to_owned()),
            reason: "`packages` is not an object".to_owned(),
        });
    };
    let mut entries = BTreeMap::new();
    for (key, entry) in packages {
        let Some(entry) = entry.as_object() else {
            return Ok(ProjectLockEvidence::Unsupported {
                version: Some("3".to_owned()),
                reason: format!("`packages[{key:?}]` is not an object"),
            });
        };
        let string = |field: &str| -> Option<String> {
            entry
                .get(field)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        entries.insert(
            key.clone(),
            ProjectLockPackage {
                name: string("name"),
                version: string("version"),
                resolved: string("resolved"),
                integrity: string("integrity"),
            },
        );
    }
    Ok(ProjectLockEvidence::Supported(ProjectLock {
        lockfile_version: 3,
        packages: entries,
    }))
}

/// The integer `lockfileVersion`, accepting the integral floats a JSON5
/// number may decode to. A non-integer value is `None` (unknown format).
fn lockfile_version(value: Option<&serde_json::Value>) -> Option<i64> {
    let value = value?;
    value.as_i64().or_else(|| {
        value
            .as_f64()
            .filter(|number| number.fract() == 0.0)
            .map(|number| number as i64)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path() -> PathBuf {
        PathBuf::from("/p/build-profile.json5")
    }

    #[test]
    fn a_build_profile_requires_modules_and_per_entry_name_and_src_path() {
        let error = parse_build_profile("{}", &path()).unwrap_err();
        assert_eq!(error.field.as_deref(), Some("modules"));
        assert!(
            error
                .to_string()
                .contains("missing required field `modules`")
        );

        let error = parse_build_profile("{ modules: [{ srcPath: './a' }] }", &path()).unwrap_err();
        assert!(error.to_string().contains("modules[0].name"));

        let error = parse_build_profile("{ modules: [{ name: 'a' }] }", &path()).unwrap_err();
        assert!(error.to_string().contains("modules[0].srcPath"));
    }

    #[test]
    fn build_mode_set_is_the_declared_vocabulary_in_declaration_order() {
        let profile = parse_build_profile(
            r#"{
                app: { buildModeSet: [
                    { name: 'debug' },
                    { name: '' },
                    { name: 'release' },
                    { name: 'debug' }
                ] },
                modules: [{ name: 'entry', srcPath: './entry' }]
            }"#,
            &path(),
        )
        .unwrap();
        assert_eq!(
            profile.build_modes,
            ["debug", "release"],
            "declared, non-empty names in order; a repeated spelling states no second fact"
        );

        // The real DevEco layout nests products under `app` and tolerates the
        // simplified top-level spelling; build modes follow the same rule.
        let top_level = parse_build_profile(
            r#"{
                buildModeSet: [{ name: 'bench' }],
                modules: [{ name: 'entry', srcPath: './entry' }]
            }"#,
            &path(),
        )
        .unwrap();
        assert_eq!(top_level.build_modes, ["bench"]);

        let absent = parse_build_profile(
            "{ modules: [{ name: 'entry', srcPath: './entry' }] }",
            &path(),
        )
        .unwrap();
        assert!(
            absent.build_modes.is_empty(),
            "no declaration is not an invented default"
        );
    }

    #[test]
    fn the_build_mode_rule_reads_both_spellings_without_inventing_defaults() {
        let document: serde_json::Value = json5::from_str(
            r#"{
                app: { buildModeSet: [{ name: 'appMode' }] },
                buildModeSet: [{ name: 'bench' }, { name: '' }, { name: 'release' }, { name: 'bench' }]
            }"#,
        )
        .unwrap();
        assert_eq!(
            build_modes_of(&document),
            ["bench", "release"],
            "the top-level spelling wins, empty names are not declarations, and a repeat states no second fact"
        );

        let app_only: serde_json::Value =
            json5::from_str("{ app: { buildModeSet: [{ name: 'appMode' }] } }").unwrap();
        assert_eq!(build_modes_of(&app_only), ["appMode"]);

        let absent: serde_json::Value = json5::from_str("{ modules: [] }").unwrap();
        assert!(build_modes_of(&absent).is_empty());
    }

    #[test]
    fn duplicate_module_names_are_rejected() {
        let error = parse_build_profile(
            "{ modules: [{ name: 'a', srcPath: './a' }, { name: 'a', srcPath: './b' }] }",
            &path(),
        )
        .unwrap_err();
        assert!(error.to_string().contains("duplicate module name `a`"));
        assert!(error.to_string().contains("modules[1].name"));
    }

    #[test]
    fn targets_keep_the_three_way_product_binding() {
        let profile = parse_build_profile(
            r#"{
                modules: [{
                    name: 'entry',
                    srcPath: './entry',
                    targets: [
                        { name: 'missing' },
                        { name: 'empty', applyToProducts: [] },
                        { name: 'tablet', applyToProducts: ['tablet'] },
                        {}
                    ],
                }],
            }"#,
            &path(),
        )
        .unwrap();

        assert_eq!(
            profile.modules[0].targets,
            vec![
                TargetRef {
                    name: "missing".into(),
                    apply_to_products: None,
                },
                TargetRef {
                    name: "empty".into(),
                    apply_to_products: Some(Vec::new()),
                },
                TargetRef {
                    name: "tablet".into(),
                    apply_to_products: Some(vec!["tablet".into()]),
                },
            ]
        );
    }

    #[test]
    fn top_level_products_win_over_the_app_nesting() {
        let profile = parse_build_profile(
            r#"{
                modules: [],
                products: [{ name: 'top' }],
                app: { products: [{ name: 'nested' }] },
            }"#,
            &path(),
        )
        .unwrap();
        assert_eq!(profile.products[0].name, "top");

        let nested = parse_build_profile(
            "{ modules: [], app: { products: [{ name: 'nested' }] } }",
            &path(),
        )
        .unwrap();
        assert_eq!(nested.products[0].name, "nested");
    }

    #[test]
    fn sdk_versions_resolve_per_field_from_the_documented_ladder() {
        let profile = parse_build_profile(
            r#"{
                modules: [],
                targetSdkVersion: 'top-target',
                app: { compatibleSdkVersion: 'app-compatible' },
                products: [{
                    name: 'default',
                    compileSdkVersion: 'product-compile',
                    buildOption: { targetSdkVersion: 'option-target' },
                }],
            }"#,
            &path(),
        )
        .unwrap();
        assert_eq!(
            profile.sdk,
            SdkVersions {
                compile: Some("product-compile".into()),
                compatible: Some("app-compatible".into()),
                target: Some("top-target".into()),
            }
        );
    }

    #[test]
    fn a_product_keeps_its_own_sdk_declaration_without_project_fallbacks() {
        let profile = parse_build_profile(
            r#"{
                modules: [],
                targetSdkVersion: 'top-target',
                products: [
                    {
                        name: 'default',
                        compileSdkVersion: 'product-compile',
                        buildOption: { targetSdkVersion: 'option-target' },
                    },
                    { name: 'tablet' },
                ],
            }"#,
            &path(),
        )
        .unwrap();

        assert_eq!(
            profile.products[0].sdk,
            SdkVersions {
                compile: Some("product-compile".into()),
                compatible: None,
                target: Some("option-target".into()),
            }
        );
        // A product that declares nothing inherits nothing: the project-wide
        // ladder is `profile.sdk`'s rule, not the product's declaration.
        assert_eq!(profile.products[1].sdk, SdkVersions::default());
        assert_eq!(profile.sdk.target.as_deref(), Some("top-target"));
        // The whole declared buildOption set is retained, not just the SDK keys
        // the project-wide ladder happens to read.
        assert_eq!(
            profile.products[0].build_option.get("targetSdkVersion"),
            Some(&serde_json::json!("option-target"))
        );
        assert!(profile.products[1].build_option.is_empty());
    }

    #[test]
    fn a_product_retains_its_resolved_sdk_and_declared_package_facts() {
        let profile = parse_build_profile(
            r#"{
                modules: [],
                compileSdkVersion: 'top-compile',
                app: { bundleType: 'app' },
                products: [
                    {
                        name: 'default',
                        compileSdkVersion: 'default-compile',
                        compatibleSdkVersion: 'product-compatible',
                        bundleType: 'atomicService',
                        runtimeOS: 'HarmonyOS',
                        compatibleSdkVersionStage: 'beta2',
                    },
                    {
                        name: 'tablet',
                        compileSdkVersion: 'tablet-compile',
                    },
                    { name: 'inherits' },
                ],
            }"#,
            &path(),
        )
        .unwrap();

        assert_eq!(
            profile.products[0].resolved_sdk,
            SdkVersions {
                compile: Some("default-compile".into()),
                compatible: Some("product-compatible".into()),
                target: None,
            },
            "the selected product reads its own declaration before the project fallback"
        );
        assert_eq!(
            profile.products[1].resolved_sdk,
            SdkVersions {
                compile: Some("tablet-compile".into()),
                compatible: None,
                target: None,
            },
            "another product's declaration never fills this product's own fallback"
        );
        assert_eq!(
            profile.products[2].resolved_sdk,
            SdkVersions {
                compile: Some("top-compile".into()),
                compatible: None,
                target: None,
            },
            "a product that declares nothing falls back to the project-level value"
        );
        assert_eq!(
            profile.sdk.compile.as_deref(),
            Some("top-compile"),
            "the project-wide projection keeps its documented top-level precedence"
        );
        assert_eq!(
            profile.products[0].bundle_type.as_deref(),
            Some("atomicService")
        );
        assert_eq!(profile.products[0].runtime_os.as_deref(), Some("HarmonyOS"));
        assert_eq!(
            profile.products[0].compatible_sdk_version_stage.as_deref(),
            Some("beta2")
        );
        assert_eq!(
            profile.app.and_then(|app| app.bundle_type).as_deref(),
            Some("app")
        );
        assert!(profile.products[1].bundle_type.is_none());
        assert!(profile.products[1].runtime_os.is_none());
    }

    #[test]
    fn strict_mode_is_the_first_product_that_declares_a_boolean() {
        let profile = parse_build_profile(
            r#"{
                modules: [],
                products: [
                    { name: 'a' },
                    { name: 'b', buildOption: { strictMode: { caseSensitiveCheck: true } } },
                    { name: 'c', buildOption: { strictMode: { caseSensitiveCheck: false } } },
                ],
            }"#,
            &path(),
        )
        .unwrap();
        assert!(profile.strict_mode.case_sensitive_check);
    }

    #[test]
    fn the_stage_module_wrapper_is_read_including_type_and_abilities() {
        let manifest = parse_module_json5(
            r#"{
                module: {
                    name: 'entry',
                    type: 'entry',
                    deviceTypes: ['phone'],
                    language: 'ets',
                    srcEntry: './ets/Entry.ets',
                    abilities: [{ name: 'EntryAbility' }, {}],
                    requestPermissions: [
                        { name: 'ohos.permission.CAMERA' },
                        { name: 'ohos.permission.MICROPHONE' },
                        { name: 'ohos.permission.CAMERA' },
                    ],
                    dependencies: [{ moduleName: 'phone' }, {}],
                },
            }"#,
            &PathBuf::from("/p/entry/src/main/module.json5"),
        )
        .unwrap();

        assert_eq!(manifest.name, "entry");
        assert_eq!(manifest.device_types, ["phone"]);
        assert_eq!(manifest.language.as_deref(), Some("ets"));
        assert_eq!(manifest.src_entry.as_deref(), Some("./ets/Entry.ets"));
        assert_eq!(manifest.module_type.as_deref(), Some("entry"));
        assert_eq!(manifest.abilities, ["EntryAbility"]);
        assert_eq!(
            manifest.request_permissions,
            Some(vec![
                "ohos.permission.CAMERA".to_owned(),
                "ohos.permission.MICROPHONE".to_owned(),
            ])
        );
        assert_eq!(manifest.dependencies.len(), 1);
        assert_eq!(
            manifest.dependencies[0].module_name.as_deref(),
            Some("phone")
        );
    }

    #[test]
    fn malformed_type_and_abilities_are_ignored_like_any_unknown_key() {
        // Before the extraction these fields were unknown to the typed parser,
        // so a wrong-typed value could not fail the whole manifest. The shared
        // parser must keep that acceptance: only usable values become facts.
        let manifest = parse_module_json5(
            "{ module: { name: 'entry', type: 7, abilities: 'not-an-array', requestPermissions: 'not-an-array' } }",
            &PathBuf::from("/p/entry/src/main/module.json5"),
        )
        .unwrap();
        assert_eq!(manifest.name, "entry");
        assert_eq!(manifest.module_type, None);
        assert!(manifest.abilities.is_empty());
        assert_eq!(manifest.request_permissions, None);
    }

    #[test]
    fn the_flat_spelling_is_a_compatibility_body_but_only_when_it_declares_one() {
        let flat = parse_module_json5(
            "{ name: 'entry', type: 'feature', abilities: [{ name: 'FlatAbility' }] }",
            &PathBuf::from("/p/entry/src/main/module.json5"),
        )
        .unwrap();
        assert_eq!(flat.name, "entry");
        assert_eq!(flat.module_type.as_deref(), Some("feature"));
        assert_eq!(flat.abilities, ["FlatAbility"]);

        // `type`/`abilities` alone are not a module body: the wrapper or one of
        // the pre-existing known fields must be present.
        let error = parse_module_json5(
            "{ type: 'entry', abilities: [{ name: 'FlatAbility' }] }",
            &PathBuf::from("/p/entry/src/main/module.json5"),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("missing required field `module`")
        );
    }

    #[test]
    fn the_app_wrapper_and_optional_fields_are_read_without_a_flat_projection() {
        let app = parse_app_json5(
            "{ app: { bundleName: 'com.example', versionCode: 7, versionName: '1.0.7' } }",
            &PathBuf::from("/p/AppScope/app.json5"),
        )
        .unwrap();
        assert_eq!(app.bundle_name.as_deref(), Some("com.example"));
        assert_eq!(app.version_code, Some(7));
        assert_eq!(app.version_name.as_deref(), Some("1.0.7"));
    }

    #[test]
    fn oh_package_merges_dev_dependencies_after_runtime_ones() {
        let package = parse_oh_package(
            "{ name: '@example/entry', version: '1.0.0', dependencies: { a: '1' }, devDependencies: { a: '2', b: '3' } }",
            &PathBuf::from("/p/entry/oh-package.json5"),
        )
        .unwrap();
        assert_eq!(package.dependencies.get("a").map(String::as_str), Some("1"));
        assert_eq!(package.dependencies.get("b").map(String::as_str), Some("3"));
    }

    #[test]
    fn a_lock_file_accepts_object_and_plain_string_entries() {
        let lock = parse_lock_json5(
            "{ packages: { a: { version: '1.0.0' }, b: '2.0.0', c: {} } }",
            &PathBuf::from("/p/entry/oh_modules/.ohpm/lock.json5"),
        )
        .unwrap();
        assert_eq!(lock.packages.get("a").map(String::as_str), Some("1.0.0"));
        assert_eq!(lock.packages.get("b").map(String::as_str), Some("2.0.0"));
        assert!(!lock.packages.contains_key("c"));
    }

    #[test]
    fn the_current_store_lock_schema_is_the_recorded_dev_eco_26_fixture() {
        // Verbatim shape of a real `oh_modules/.ohpm/lock.json5` written by a
        // DevEco 26 `ohpm install`: `lockVersion: "1.0"`, a `modules` map the
        // graph ignores and `packages` keyed by `name@version` with no
        // per-entry `version`.
        let evidence = parse_scope_lock_json5(
            r#"{
                lockVersion: '1.0',
                settings: { resolveConflict: true, installAll: true },
                overrides: {},
                modules: { '.': { dependencies: {}, devDependencies: {} } },
                packages: {
                    '@ohos/hypium@1.0.25': {
                        integrity: 'sha512-l6uO2pjl8HyEKdekLqQt7tUpWbDqX==',
                        storePath: 'oh_modules/.ohpm/@ohos+hypium@1.0.25',
                        dependencies: { dayjs: '^1' },
                    },
                    '@ohos/hamock@1.0.0': {
                        integrity: 'sha512-K6lDPYc6VkKe6ZBNQa9aoG+ZZMiwqfcR/7==',
                        storePath: 'oh_modules/.ohpm/@ohos+hamock@1.0.0',
                    },
                },
            }"#,
            &PathBuf::from("/p/oh_modules/.ohpm/lock.json5"),
        )
        .unwrap();
        let packages = evidence.packages().expect("supported");
        assert_eq!(
            packages["@ohos/hypium"],
            BTreeSet::from(["1.0.25".to_owned()])
        );
        assert_eq!(
            packages["@ohos/hamock"],
            BTreeSet::from(["1.0.0".to_owned()])
        );
    }

    #[test]
    fn the_older_store_lock_schema_is_version_one() {
        // The recorded fixture shape from the language-server suite:
        // lockfileVersion, packages entries with a version/integrity, and the
        // specifiers map the metadata graph ignores.
        let evidence = parse_scope_lock_json5(
            r#"{
                lockfileVersion: 1,
                packages: {
                    '@ohos/hypium': { version: '1.0.19', integrity: 'sha512-AbCg==', hasInstallScript: false },
                    'plain-pkg': '3.2.1',
                    'no-version': { integrity: 'sha512-xx' },
                },
                specifiers: { '@ohos/hypium': '1.0.19' },
            }"#,
            &PathBuf::from("/p/entry/oh_modules/.ohpm/lock.json5"),
        )
        .unwrap();
        let packages = evidence.packages().expect("supported");
        assert_eq!(
            packages["@ohos/hypium"],
            BTreeSet::from(["1.0.19".to_owned()])
        );
        assert_eq!(packages["plain-pkg"], BTreeSet::from(["3.2.1".to_owned()]));
        assert!(!packages.contains_key("no-version"));
    }

    #[test]
    fn a_flat_lock_keeps_every_version_of_one_name() {
        let evidence = parse_scope_lock_json5(
            r#"{
                lockVersion: '1.0',
                packages: {
                    'dayjs@1.0.0': { storePath: 'a' },
                    'dayjs@2.0.0': { storePath: 'b' },
                },
            }"#,
            &PathBuf::from("/p/oh_modules/.ohpm/lock.json5"),
        )
        .unwrap();
        assert_eq!(
            evidence.packages().expect("supported")["dayjs"],
            BTreeSet::from(["1.0.0".to_owned(), "2.0.0".to_owned()])
        );
    }

    #[test]
    fn a_store_lock_without_packages_is_an_empty_supported_lock() {
        for text in ["{ lockfileVersion: 1 }", "{ lockVersion: '1.0' }"] {
            let evidence = parse_scope_lock_json5(
                text,
                &PathBuf::from("/p/entry/oh_modules/.ohpm/lock.json5"),
            )
            .unwrap_or_else(|error| panic!("{text}: {error}"));
            assert!(
                evidence.packages().is_some_and(BTreeMap::is_empty),
                "{text}"
            );
        }
    }

    #[test]
    fn an_unknown_store_lock_is_unsupported_not_empty() {
        for (text, version) in [
            ("{ lockfileVersion: 2, packages: {} }", Some("2")),
            ("{ lockfileVersion: '1', packages: {} }", None),
            ("{ lockfileVersion: 1, packages: [] }", Some("1")),
            ("{ lockfileVersion: 1, packages: { a: 7 } }", Some("1")),
            ("{ lockVersion: '2.0', packages: {} }", Some("2.0")),
            ("{ lockVersion: 1, packages: {} }", Some("1")),
            ("{ lockVersion: '1.0', packages: [] }", Some("1.0")),
            ("{ packages: {} }", None),
            ("[]", None),
        ] {
            let evidence = parse_scope_lock_json5(
                text,
                &PathBuf::from("/p/entry/oh_modules/.ohpm/lock.json5"),
            )
            .unwrap_or_else(|error| panic!("{text}: {error}"));
            assert!(
                evidence.packages().is_none(),
                "{text} must not be read as an empty lock"
            );
            match evidence {
                ScopeLockEvidence::Unsupported {
                    version: declared,
                    reason,
                } => {
                    assert_eq!(declared.as_deref(), version, "{text}");
                    assert!(!reason.is_empty());
                }
                ScopeLockEvidence::Supported(_) => panic!("{text} was treated as supported"),
            }
        }
    }

    #[test]
    fn corrupt_lock_json5_is_an_error_not_unsupported() {
        let error = parse_scope_lock_json5(
            "{ lockfileVersion: 1, packages: {",
            &PathBuf::from("/p/entry/oh_modules/.ohpm/lock.json5"),
        )
        .unwrap_err();
        assert!(error.to_string().contains("invalid JSON5"), "{error}");
    }

    #[test]
    fn the_supported_project_lock_schema_is_version_three() {
        // Verbatim shape of a real DevEco 26 `oh-package-lock.json5`: flat
        // `name@version` keys plus entry name/version, and a local har key whose
        // tail is a path rather than a version.
        let evidence = parse_project_lock_json5(
            r#"{
                meta: { stableOrder: true, enableUnifiedLockfile: false },
                lockfileVersion: 3,
                ATTENTION: 'THIS IS AN AUTOGENERATED FILE. DO NOT EDIT THIS FILE DIRECTLY.',
                specifiers: { 'dayjs@^1.11.11': 'dayjs@1.11.13' },
                packages: {
                    '': { name: 'MyApp', version: '1.0.0', dependencies: { dayjs: '^1.11.11' } },
                    'dayjs@1.11.13': {
                        name: 'dayjs',
                        version: '1.11.13',
                        resolved: 'https://ohpm.openharmony.cn/ohpm/dayjs/-/dayjs-1.11.13.tgz',
                        integrity: 'sha512-AbCg==',
                        registryType: 'ohpm',
                    },
                    'image_operation@har/image_operation.har': {
                        name: 'image_operation',
                        version: '1.0.0',
                        resolved: 'har/image_operation.har',
                        registryType: 'local',
                    },
                    // The tolerated older npm-derived spelling.
                    'oh_modules/legacy': { version: '2.0.0' },
                    // A nested install belongs to the parent package's scope.
                    'oh_modules/legacy/oh_modules/nested': { version: '9.9.9' },
                },
            }"#,
            &PathBuf::from("/p/oh-package-lock.json5"),
        )
        .unwrap();
        let project = evidence.project().expect("supported");
        assert_eq!(project.lockfile_version, 3);
        assert_eq!(project.packages.len(), 5);
        let dayjs = &project.packages["dayjs@1.11.13"];
        assert_eq!(dayjs.version.as_deref(), Some("1.11.13"));
        assert_eq!(
            dayjs.resolved.as_deref(),
            Some("https://ohpm.openharmony.cn/ohpm/dayjs/-/dayjs-1.11.13.tgz")
        );
        assert_eq!(dayjs.integrity.as_deref(), Some("sha512-AbCg=="));

        let versions = project.installed_versions();
        assert_eq!(versions["dayjs"], BTreeSet::from(["1.11.13".to_owned()]));
        assert_eq!(
            versions["image_operation"],
            BTreeSet::from(["1.0.0".to_owned()]),
            "the path tail is not a version; the entry version is"
        );
        assert_eq!(versions["legacy"], BTreeSet::from(["2.0.0".to_owned()]));
        assert!(!versions.contains_key("nested"));
        assert!(
            !versions.contains_key("MyApp"),
            "the root entry is not an install"
        );
    }

    #[test]
    fn an_unknown_project_lock_is_unsupported_not_a_scope_lock() {
        for text in [
            // The store lock is a different format, never accepted here.
            "{ lockVersion: '1.0', packages: {} }",
            "{ lockfileVersion: 1, packages: { a: { version: '1.0.0' } } }",
            "{ lockfileVersion: 2, packages: {} }",
            "{ lockfileVersion: 3 }",
            "{ lockfileVersion: 3, packages: [] }",
            "{ lockfileVersion: 3, packages: { 'oh_modules/a': '1.0.0' } }",
            "[]",
        ] {
            let evidence =
                parse_project_lock_json5(text, &PathBuf::from("/p/oh-package-lock.json5"))
                    .unwrap_or_else(|error| panic!("{text}: {error}"));
            assert!(evidence.project().is_none(), "{text}");
        }
    }

    #[test]
    fn a_product_keeps_its_declared_ark_ts_version_and_static_opt_in_is_per_module() {
        let profile = parse_build_profile(
            r#"{
                modules: [],
                app: {
                    products: [
                        { name: 'default', modules: ['entry'], arkTSVersion: '1.2' },
                        { name: 'tablet', modules: ['entry', 'shared'], arkTSVersion: '1.0' },
                        { name: 'static', modules: ['shared'], arkTSVersion: '1.2' },
                    ],
                },
            }"#,
            &path(),
        )
        .unwrap();
        assert_eq!(profile.products[0].ark_ts_version.as_deref(), Some("1.2"));
        assert!(profile.products[0].opts_into_static_ets());
        assert_eq!(profile.products[1].ark_ts_version.as_deref(), Some("1.0"));
        assert!(!profile.products[1].opts_into_static_ets());
        assert_eq!(profile.products[2].ark_ts_version.as_deref(), Some("1.2"));

        let products = || {
            profile
                .products
                .iter()
                .map(|product| (&product.modules[..], product.ark_ts_version.as_deref()))
        };
        // `entry` is covered by two products and only one opts in: ordinary
        // ArkTS 1.1. `shared` is covered by `tablet` (1.0) and `static` (1.2)
        // as well, so it too stays ordinary. No module here is unambiguous.
        assert!(!module_opts_into_static_ets(products(), "entry"));
        assert!(!module_opts_into_static_ets(products(), "shared"));
        assert!(
            !module_opts_into_static_ets(products(), "absent"),
            "a module no product covers is not opted in"
        );

        // An empty `modules` list covers every module, and a single product
        // that covers a module makes the opt-in unambiguous.
        let single = parse_build_profile(
            r#"{ modules: [], products: [{ name: 'default', arkTSVersion: '1.2' }] }"#,
            &path(),
        )
        .unwrap();
        let one = || {
            single
                .products
                .iter()
                .map(|product| (&product.modules[..], product.ark_ts_version.as_deref()))
        };
        assert!(module_opts_into_static_ets(one(), "entry"));
        assert!(module_opts_into_static_ets(one(), "anything"));

        // A missing or non-canonical declaration is not an opt-in.
        let ordinary = parse_build_profile(
            r#"{ modules: [], products: [{ name: 'default', arkTSVersion: '1.1' }] }"#,
            &path(),
        )
        .unwrap();
        let other = || {
            ordinary
                .products
                .iter()
                .map(|product| (&product.modules[..], product.ark_ts_version.as_deref()))
        };
        assert!(!module_opts_into_static_ets(other(), "entry"));
    }
}
