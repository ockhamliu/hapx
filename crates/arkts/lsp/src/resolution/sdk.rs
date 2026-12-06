//! SDK declaration model (design §12/§16).
//!
//! Warning: SDK trees are large; lookups must be lazy and cached. A missing
//! SDK root yields an *empty* model (no diagnostics), never an error, so
//! tests and editors without a configured SDK still work.
//!
//! # The two shapes an installed SDK is passed in, and its two trees
//!
//! A DevEco installation can be named at either level, and both are valid:
//!
//! * the **platform directory** — `…/sdk/default`, which holds `openharmony/`,
//!   `hms/` and `sdk-pkg.json` directly;
//! * the **SDK root that contains it** — `…/sdk`, whose (usually only) child is
//!   the platform directory.
//!
//! Under either level a real HarmonyOS platform declares its API surface in
//! **two sibling trees**: OpenHarmony's `openharmony/ets` and the HMS
//! (Huawei Mobile Services) `hms/ets`. They are not alternatives — a Kit whose
//! barrel lives only in `hms/ets/kits` (the `@kit.UIDesignKit` shape) is as
//! legitimate as one that lives only in `openharmony/ets/kits`, and the
//! declarations an HMS barrel forwards to (`@hms.*`) live only in
//! `hms/ets/api`. [`SdkModel::load_from`] therefore discovers **every**
//! applicable declaration root of one platform and models them as one SDK; a
//! consumer never learns which tree a package came from.
//!
//! Discovery is a two-step ladder that never depends on the order a directory
//! listing comes back in:
//!
//! 1. **the platform base**: the historical candidate order applied to `root`
//!    first — `<root>/openharmony/ets`, `<root>/harmonyos/ets`, `<root>/ets`,
//!    `<root>/openharmony` — then the same four shapes below each child
//!    directory of `root` in **name order**. The first base that declares a
//!    tree wins, so a root that offers both shapes resolves to the direct one
//!    deterministically. The search stops after that second level:
//!    `…/sdk/default/openharmony/ets` is found with `--sdk-root …/sdk`, and a
//!    third level (`<root>/a/b/openharmony/ets`) is not.
//! 2. **the declaration roots of that base**: the base's OpenHarmony tree first
//!    (the historical candidate order above), then its HMS tree
//!    `<base>/hms/ets` when the same base declares one — never in front, so a
//!    single-root layout resolves exactly as before and a dual-root one gains
//!    the HMS tree behind it.
//!
//! # Same-named packages across roots: an explicit precedence
//!
//! Both trees can declare the same package name (the real SDK repeats a handful
//! of `@kit.*` barrels, and every tree holds a top-level `api/` area). The
//! precedence is the fixed **tree order** — OpenHarmony before HMS, then the
//! legacy shapes, then any child base — applied package by package: the first
//! root in that order that declares a name owns it, exactly like the file-name
//! order inside one root. The order is a **constant of the platform layout**,
//! read off DevEco's own module-resolution order, never the filesystem's
//! enumeration order. A root that could not be listed is *unknown* surface
//! rather than empty surface: the model reports it through
//! [`SdkModel::incomplete_roots`], and a name that only an unlistable root
//! could have declared is reported as unresolved rather than fabricated.
//!
//! The API-level metadata is read from both places those two shapes put it:
//! `<root>/sdk-pkg.json` (platform directory) and `<root>/*/sdk-pkg.json` (SDK
//! root), the root's own file first, then each child in name order, keeping the
//! entry with the highest `apiVersion`.
//!
//! # What the extra level costs
//!
//! One listing of `<root>` (already read to find the base) plus one directory
//! probe per candidate base and per child directory, and then the declaration
//! areas of **each** discovered root. Every probe and listing goes through the
//! model's own [`DirCache`], so the base search, the metadata read and the
//! declaration scan share one read of each directory; a probe that fails is not
//! cached and costs one failed `opendir`. Nothing below each root's
//! `api`/`component`/`kits`/top level is walked, exactly as before.
//!
//! # The ambient areas (and what recording them costs)
//!
//! The scan additionally records the declaration files of the SDK's **ambient
//! areas** into [`ambient_files`](SdkModel::ambient_files): every root's
//! `component/`, its `api/global` and the declarations directly under it.
//! Compiler `build-tools/ets-loader/node_modules/typescript/lib/lib.es*.d.ts`
//! files and the IDE's canonical ace-server copy contribute ECMAScript globals
//! through the same index; DOM/webworker declarations are excluded.
//! `build-tools/ets-loader/declarations/global.d.ts` contributes compiler-owned
//! globals such as `console`, timers and related ArkTS APIs. These are bounded
//! directory listings per root, not recursive compiler-package walks. Missing
//! compiler areas stay absent; unreadable or truncated areas make the ambient
//! index incomplete.
//! [`SdkBootstrapPlan`](crate::resolution::bootstrap::SdkBootstrapPlan)
//! intersects a requested name's convention path against that list, so the later
//! ambient bootstrap never has to guess the layout or list an area again.
//!
//! Two of the three areas of each root are already listed for the package scan,
//! so recording them costs only the filter over a listing the model holds. The
//! third, `<root>/api/global`, plus the two compiler areas need one-level
//! listings per root, while the SDK compiler library itself is already located
//! beside the declaration root. `api/**` is *not* an ambient area: the 452
//! `@ohos.*` declarations under it are module declarations, not globals, and
//! treating them as ambient would publish them for every capitalized name. No
//! recursion is added: every area is read exactly one level deep, like the
//! package scan.
//!
//! The areas of *every* root are scanned, not only the first root's: an ambient
//! global an HMS-only declaration area contributes is exactly as real as an
//! OpenHarmony one. When two roots hold two declarations of one name the
//! ambient index keeps the first declaring file in sorted path order, which is
//! deterministic and unchanged for a single-root model.
//!
//! # Availability, honestly
//!
//! [`SdkModel::is_available`] means **packages were indexed**, never "the root
//! path exists": a directory that declares no package below any accepted
//! subroot is not available, and [`SdkModel::root_is_dir`] tells the two empty
//! reasons ("not a directory" and "a directory that declares no package")
//! apart for a caller that has to explain the state. [`SdkModel::identity`]
//! keeps its own contract — root basename plus a digest of the model's
//! declaration-root surface and its merged package table — and stays non-empty
//! for a named root that indexed nothing, because it is a cache key and a
//! result-ID input, not an availability flag. The digest is taken over the
//! **declaration roots in precedence order** (each one's stable spelling key
//! and whether its listing was read) plus the **merged package table**, so a
//! different root set (an SDK reload that added or dropped `hms/ets`) is a
//! different identity even when the first root's own packages are unchanged and
//! the added root declares nothing new, and a readable root becoming unreadable
//! changes the identity even when the package table does not.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::base_db::{
    DirAnswer, DirListing, FsLoaderIo, InputView, LoaderIo, SeamView, normalize_lexically, path_key,
};
use crate::index::memory::DirCache;
use crate::syntax::{Token, TokenKind, lex};

use super::ambient::AmbientNameIndex;
use super::target::ModuleTarget;
use crate::metrics::lifecycle::{LifecycleClass, LifecycleGuard};

/// Which of the SDK's declaration areas a path belongs to (see
/// [`SdkModel::area_of`]).
///
/// This is the resolution layer's classification of the SDK layout; the
/// analysis layer consumes it and never re-derives it from path joins. The
/// classification is taken relative to whichever declaration root of the model
/// owns the path, so one `SdkArea` vocabulary describes every root of a
/// multi-root platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SdkArea {
    /// `<root>/component/**` — ArkUI component declarations, an ambient
    /// area (component names are globals).
    Component,
    /// `<root>/api/global/**` — global type declarations, the other
    /// ambient area. Deliberately *below* `api/`, never `api/` itself: the
    /// `@ohos.*` declarations directly under `api/` are modules.
    Global,
    /// A declaration directly under `<root>` — the third ambient area.
    TopLevel,
    /// `<root>/api/**` outside `api/global/**`: `@ohos.*` and `@hms.*` module
    /// declarations, reachable only through an import.
    Api,
    /// `<root>/kits/**`: the `@kit.*` barrel tree, reachable only through
    /// an import. Both the OpenHarmony and the HMS barrel tree answer this.
    Kits,
    /// Anything else: a path outside every declaration root, or a model with
    /// no root. Never a declaration of this SDK.
    Other,
}

/// The SDK's device → SysCap mapping, loaded from the device-define files of
/// every declaration root.
///
/// # What it is, and what it is not
///
/// `api/device-define/<device>.json` in the pinned HarmonyOS 26.0.0.105 tree is
/// `{"SysCaps": ["SystemCapability.…", …]}`: the capability set the SDK
/// attributes to one device type. That data is the **only** source of a
/// device's capabilities here — no device name or capability list is hard-coded,
/// so a device the SDK does not declare is *undeclared*, not "supported by
/// default" and not "the whole capability universe".
///
/// The mapping is merged across the model's declaration roots by device name
/// (the union of the capability sets the trees declare for that device), with
/// every contributing file recorded in
/// [`DeviceCapabilities::sources`]. Merging by name is what makes an HMS-only
/// capability declarable for a device the OpenHarmony tree also names; the two
/// trees' `2in1` files are one device, and `2in1-hmos` is a different name the
/// SDK declares, not a variant this model invents.
///
/// # Generation and honesty
///
/// [`generation`](Self::generation) is a digest of the parsed mapping and the
/// read failures: it changes when any declared capability set changes, when a
/// file becomes unreadable or readable again, and when the area appears or
/// disappears. A project that caches an applicability answer must key it by this
/// generation — the mapping is raw SDK content, not a project decision.
///
/// Reading is bounded ([`MAX_DEVICE_DEFINE_FILES`],
/// [`MAX_DEVICE_DEFINE_BYTES`]). A `.json` file that parses but is not a device
/// map (the pinned `hms` tree's `api-white-list.json`, `kit-version.json`,
/// … — arrays, not `{SysCaps: […]}`) is counted in [`skipped`](Self::skipped);
/// a malformed device file is recorded in [`unreadable`](Self::unreadable) and
/// makes the mapping [`complete`](Self::is_complete) false; and a file past
/// [`MAX_DEVICE_DEFINE_BYTES`] is recorded in [`oversized`](Self::oversized)
/// without being parsed. `unreadable` and `oversized` are both *unread*, so both
/// make the mapping incomplete — an oversized file could declare a device or a
/// capability. None of the three is silently dropped, and none of them can turn
/// an unread device map into a known empty capability set: a device only such a
/// file declares stays [`DeviceLookup::Undeclared`], which consumers report as
/// *unknown*. A device whose own files were only partly read is
/// [`DeviceLookup::Incomplete`], not `Known`: its capability set is half the
/// SDK's declaration, and a capability missing from it is *unknown*, never
/// "the device does not have it".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCapabilityMap {
    devices: BTreeMap<String, DeviceCapabilities>,
    /// The OpenHarmony tree's mapping, independent of the union above.
    /// DevEco computes a syscap intersection from this tree, so a HarmonyOS
    /// project keeps the union for device selection and this map for the
    /// vendor's `canIUse` applicability check.
    reference_devices: BTreeMap<String, DeviceCapabilities>,
    unreadable: Vec<PathBuf>,
    oversized: Vec<PathBuf>,
    skipped: usize,
    area_declared: bool,
    generation: String,
}

impl DeviceCapabilityMap {
    /// A model with no device mapping at all: every device lookup is
    /// [`DeviceLookup::NoMapping`], which callers report as *unknown*.
    pub fn empty() -> DeviceCapabilityMap {
        DeviceCapabilityMap {
            devices: BTreeMap::new(),
            reference_devices: BTreeMap::new(),
            unreadable: Vec::new(),
            oversized: Vec::new(),
            skipped: 0,
            area_declared: false,
            generation: "device-define:none".to_owned(),
        }
    }

    /// Every device name the SDK declares, in name order.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.devices.keys().map(String::as_str)
    }

    /// What the mapping says about `device`.
    ///
    /// `Known` requires every file that declares the device to have been read:
    /// a device whose other root's file is corrupt or oversized is
    /// [`DeviceLookup::Incomplete`], never a partial `Known` set.
    pub fn lookup(&self, device: &str) -> DeviceLookup<'_> {
        if !self.area_declared && self.devices.is_empty() {
            return DeviceLookup::NoMapping;
        }
        match self.devices.get(device) {
            Some(capabilities) if capabilities.is_complete() => DeviceLookup::Known(capabilities),
            Some(capabilities) => DeviceLookup::Incomplete(capabilities),
            None => DeviceLookup::Undeclared,
        }
    }

    /// The OpenHarmony tree's capability set for one selected device.
    pub fn reference_lookup(&self, device: &str) -> DeviceLookup<'_> {
        if !self.area_declared && self.reference_devices.is_empty() {
            return DeviceLookup::NoMapping;
        }
        match self.reference_devices.get(device) {
            Some(capabilities) if capabilities.is_complete() => DeviceLookup::Known(capabilities),
            Some(capabilities) => DeviceLookup::Incomplete(capabilities),
            None => DeviceLookup::Undeclared,
        }
    }

    /// The generation of this mapping's content (see the type docs).
    pub fn generation(&self) -> &str {
        &self.generation
    }

    /// Whether the area was found at all. A model without the area reports
    /// `false`, and every lookup is [`DeviceLookup::NoMapping`].
    pub fn has_device_area(&self) -> bool {
        self.area_declared
    }

    /// Whether every device-define file the area declared was read and either
    /// parsed or classified as a non-device document.
    ///
    /// `false` when any file is in [`unreadable`](Self::unreadable) or
    /// [`oversized`](Self::oversized): an unread file could declare a device or
    /// a capability, so the mapping is not a complete device universe (the
    /// pinned SDK is `false` for its 7.4 MB `api-white-list.json`). Per-device
    /// answers stay usable: see [`DeviceCapabilities::is_complete`] and
    /// [`lookup`](Self::lookup).
    pub fn is_complete(&self) -> bool {
        self.unreadable.is_empty() && self.oversized.is_empty()
    }

    /// The device-define files that could not be read or parsed, sorted.
    pub fn unreadable(&self) -> &[PathBuf] {
        &self.unreadable
    }

    /// The device-define files past [`MAX_DEVICE_DEFINE_BYTES`], sorted.
    ///
    /// They are not parsed (the pinned `hms` tree's 7.4 MB
    /// `api-white-list.json` sits here), so whatever they declare is unknown,
    /// not absent.
    pub fn oversized(&self) -> &[PathBuf] {
        &self.oversized
    }

    /// How many `.json` files in the area were not device maps (arrays or
    /// objects without a `SysCaps` list).
    pub fn skipped(&self) -> usize {
        self.skipped
    }
}

/// What a [`DeviceCapabilityMap`] says about one device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceLookup<'a> {
    /// The SDK declares this device, and every file that declares it was read.
    Known(&'a DeviceCapabilities),
    /// The SDK declares this device, but at least one of its files could not be
    /// read, so the capability set is only the readable half. Consumers report
    /// a missing capability as *unknown*, never as unsupported.
    Incomplete(&'a DeviceCapabilities),
    /// The SDK declares a device mapping, but not this device.
    Undeclared,
    /// The SDK declares no device mapping at all.
    NoMapping,
}

/// One device's capability set, as the SDK's device-define files declare it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCapabilities {
    name: String,
    syscaps: BTreeSet<String>,
    sources: Vec<PathBuf>,
    complete: bool,
}

impl DeviceCapabilities {
    /// The device name, as its file is named (`default`, `2in1`,
    /// `liteWearable`, …).
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The capability set the SDK declares for this device.
    pub fn syscaps(&self) -> &BTreeSet<String> {
        &self.syscaps
    }

    /// The device-define files that contributed capabilities, sorted.
    pub fn sources(&self) -> &[PathBuf] {
        &self.sources
    }

    /// Whether every file that declares this device was read.
    ///
    /// `false` when a same-named file in another declaration root was corrupt,
    /// oversized or unreadable: `syscaps` then holds only the readable half.
    pub fn is_complete(&self) -> bool {
        self.complete
    }
}

/// The declaration areas read one level deep under a root, in scan order.
const DECL_AREAS: &[&str] = &["api", COMPONENT_AREA, "arkts"];
/// Compiler-owned declaration areas the ArkTS program includes in addition to
/// the public API and component packages. They are published as reference
/// surfaces but are not ambient-global sources.
const COMPILER_DECLARATION_AREAS: &[&str] = &["api/@internal/full"];
/// Compatibility declarations that alias a compiler-internal API declaration.
const COMPILER_ALIAS_DECLARATION_AREA: &str = "build-tools/ets-loader/declarations";
const COMPILER_GLOBAL_DECLARATION: &str = "build-tools/ets-loader/declarations/global.d.ts";
const COMPILER_LANGUAGE_LIBRARY_DIRECTORY: &str =
    "build-tools/ets-loader/node_modules/typescript/lib";
/// The component declaration area (`<root>/component`): one of the SDK's
/// ambient areas (component names are ambient globals).
const COMPONENT_AREA: &str = "component";
/// Global-type declarations (`<root>/api/global/*.d.ts`): the other ambient
/// area. Deliberately *below* `api/`, not `api/` itself — the `@ohos.*`
/// declarations directly under `api/` are modules, not ambient globals.
const API_GLOBAL_AREA: &str = "api/global";
/// Kit area: holds `@kit.*` declarations, as files and as directories.
const KITS_AREA: &str = "kits";
/// The OpenHarmony platform directory, the first tree of a platform.
const OPENHARMONY_DIR: &str = "openharmony";
/// The HMS declaration tree of the same platform: the second tree, and the one
/// this model previously dropped.
const HMS_DIR: &str = "hms";
/// The platform directories an SDK root can hold instead of `openharmony`, in
/// candidate order (`harmonyos` is the OpenHarmony tree's other spelling).
const PLATFORM_DIRS: &[&str] = &[OPENHARMONY_DIR, "harmonyos"];
/// The declaration tree below a platform directory.
const ETS_DIR: &str = "ets";
/// Declaration suffixes; the more specific one must be tried first.
const DECL_SUFFIXES: &[&str] = &[".d.ets", ".d.ts"];
/// File names tried for a directory-based kit package.
const KIT_INDEX_NAMES: &[&str] = &["index.d.ets", "index.d.ts"];
/// The per-root directory that declares the SDK's device → SysCap mapping
/// (`<root>/api/device-define/*.json` in the pinned
/// HarmonyOS 26.0.0.105 tree; the `js` tree carries the same shape and is not a
/// declaration root of this model).
const DEVICE_DEFINE_AREA: &str = "api/device-define";
/// The one key a device-define file uses for its capability list.
const DEVICE_DEFINE_KEY: &str = "SysCaps";
/// Upper bound on the device-define files one model reads. The pinned tree
/// declares six in the OpenHarmony tree and fourteen in the HMS tree; the bound
/// keeps a pathological directory from turning the SDK scan into an unbounded
/// read.
const MAX_DEVICE_DEFINE_FILES: usize = 64;
/// Upper bound on one device-define file's bytes. The pinned device maps are
/// ~12 KiB; a file past this bound is recorded as `oversized` instead of parsed,
/// so the mapping never claims to have read bytes it did not.
const MAX_DEVICE_DEFINE_BYTES: usize = 512 * 1024;

/// Upper bound on the package names folded into the identity digest.
const MAX_DIGEST_PACKAGES: usize = 1000;
/// Upper bound on the declaration roots folded into the identity digest. The
/// model discovers at most [`MAX_DECL_ROOTS`] roots, so this bound is never
/// reached today; it keeps the digest's cost a constant of the code rather than
/// of a pathological platform layout.
const MAX_DIGEST_ROOTS: usize = MAX_DECL_ROOTS;
/// Upper bound on the declaration roots one model records. The real platform
/// layout has two; the bound keeps a pathological tree (a base with hundreds of
/// child directories, each of which is its own declaration root) from turning
/// discovery into an unbounded scan.
const MAX_DECL_ROOTS: usize = 8;
/// Per-SDK metadata file: `<root>/sdk-pkg.json` below a platform directory, and
/// `<root>/*/sdk-pkg.json` below a root that holds one.
const SDK_PKG_FILE: &str = "sdk-pkg.json";
/// API level at which DevEco's SDK manager stops appending the API number to
/// the platform version (its `platformVersion: "26.0.0", apiVersion: "26"`
/// shape); see [`compile_sdk_level_of`].
const SDK_VERSION_FOLDS_API_LEVEL: u32 = 26;

/// One declaration root of the model: the directory a platform's packages,
/// ambient areas and canonical spelling hang off.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DeclarationRoot {
    /// The root as the model discovered it (`<root>/openharmony/ets`, ...).
    path: PathBuf,
    /// The root's canonical spelling, when the provider that built the model
    /// could answer it ([`InputView::canonical_dir`]). An **ownership alias
    /// only**; see [`SdkModel::owns_declaration_path`].
    canonical: Option<PathBuf>,
    /// Whether the root's listing was read. `false` means the directory exists
    /// but nothing about its contents is known: the root is *unknown* surface,
    /// recorded in the model so a caller can report the incompleteness instead
    /// of reading an empty tree as a complete one.
    listed: bool,
}

impl DeclarationRoot {
    /// The two spellings this root can own a path under, in the order they were
    /// recorded: the configured [`path`](Self::path) first, then the canonical
    /// alias when the provider could resolve one.
    ///
    /// Ownership and every relative decision must agree on which spelling
    /// matched ([`SdkModel::owning_root`]), so both questions go through this
    /// one accessor instead of re-spelling `[root.path, root.canonical]`.
    fn spellings(&self) -> impl Iterator<Item = &Path> {
        [Some(self.path.as_path()), self.canonical.as_deref()]
            .into_iter()
            .flatten()
    }

    /// The lexical key that identifies this root in a digest: the canonical
    /// spelling when the provider recorded one, otherwise the configured
    /// spelling, normalized by [`declaration_path_key`].
    ///
    /// Canonical first is what [`SdkModel::identity`] needs, and is the
    /// opposite precedence from [`spellings`](Self::spellings): a model built
    /// from a symlinked root and one built from that link's real path record
    /// the *same* canonical directory, so they must agree on the identity even
    /// though their configured spellings differ. Roots that genuinely differ
    /// keep different keys, because two different directories cannot share one
    /// canonical path.
    fn spelling_key(&self) -> PathBuf {
        declaration_path_key(self.canonical.as_deref().unwrap_or(&self.path))
    }
}

/// The SDK view used by resolution and analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SdkModel {
    pub root: PathBuf,
    /// Whether the root was a readable directory when the model was built.
    root_is_dir: bool,
    /// Every declaration root of the platform, in precedence order (see the
    /// module docs). The first entry is the **primary root**: the one
    /// [`declaration_subroot`](SdkModel::declaration_subroot) reports for the
    /// historical single-root contract. Empty when no accepted root exists.
    ///
    /// Later stages (the ambient/global bootstrap of `docs/arkts-lsp-design.md`
    /// §4 Ambient 与标准库) read `component/` and the top-level declarations relative to the
    /// roots instead of re-deriving the layout.
    roots: Vec<DeclarationRoot>,
    /// Package name -> resolved target: [`ModuleTarget::File`] for a
    /// declaration file (`@ohos.*`, `@hms.*`, `@kit.*`, a component or
    /// top-level declaration), [`ModuleTarget::Directory`] for a directory-based
    /// kit that holds no index declaration. The kind is decided while the
    /// listing is read, so no consumer has to guess it with a filesystem probe.
    /// Names are merged across the roots in precedence order: the first root
    /// that declares a name keeps it.
    packages: BTreeMap<String, ModuleTarget>,
    /// Module-level compatibility facts read once from the declaration header.
    /// A package with no recorded entry keeps the historical inclusion.
    package_compatibility: BTreeMap<String, PackageCompatibility>,
    /// Whether every API module header was readable and parseable.
    package_metadata_complete: bool,
    /// The declaration files of the SDK's ambient areas (see the module docs),
    /// sorted and deduped, across every root. These are the only paths the
    /// bounded ambient bootstrap may publish; a name whose convention path is
    /// not here is not bootstrapped (fail-closed, never guessed).
    ambient_files: Vec<PathBuf>,
    /// Compiler standard-library directories selected for ECMAScript globals.
    ///
    /// The installed DevEco `ace-server` compiler is authoritative when it is
    /// present. SDK `ets-loader` libraries are only the fallback for fixtures
    /// and installations without the external compiler.
    standard_library_roots: Vec<PathBuf>,
    /// Files in the selected compiler library's reference closure.
    standard_library_files: Vec<PathBuf>,
    /// Compiler-owned declarations included by the ArkTS program.
    compiler_declaration_files: Vec<PathBuf>,
    /// Which file declares each ambient/global name, and how completely the
    /// surface was observed (`resolution::ambient`). Built once, here, by
    /// scanning [`ambient_files`](Self::ambient_files) — so the loader's
    /// bootstrap plan and the query-side ambient index are both pure lookups
    /// and neither re-reads an SDK file. `Arc` keeps the model cheap to clone.
    ambient: Arc<AmbientNameIndex>,
    /// Identity for result IDs: root basename + version marker when known.
    identity: String,
    /// The reference linter's `compileSdkLevel`: the API level of the
    /// highest-versioned SDK below [`SdkModel::root`]. `None` when no SDK
    /// metadata is readable.
    compile_sdk_level: Option<u32>,
    /// The lifecycle account of this model.
    ///
    /// One account per `load_from`/`empty`, shared by every clone: the host and
    /// every snapshot hold the same model through an `Arc`, so a clone is not a
    /// second SDK model. Measurement state only, and it never participates in
    /// equality.
    lifecycle: Arc<LifecycleGuard>,
    /// The SDK's device → SysCap mapping, loaded once here, so no
    /// request ever re-reads a device-define file. Raw SDK content only: the
    /// project's selected device set is the project's own fact.
    device_capabilities: Arc<DeviceCapabilityMap>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PackageCompatibility {
    since: Option<u32>,
    form_only: bool,
}

impl SdkModel {
    /// Build the model for `root` through the production filesystem provider.
    ///
    /// This is the loader-boundary convenience (`ServerState::new`): the SDK
    /// tree is scanned once per project load. Tests and loaders that supply
    /// their own inputs use [`load`](Self::load) with an explicit provider.
    pub fn new(root: PathBuf) -> SdkModel {
        SdkModel::load(&FsLoaderIo, root)
    }

    /// Build the model for `root`, reading the SDK tree through `io`.
    pub fn load(io: &dyn LoaderIo, root: PathBuf) -> SdkModel {
        SdkModel::load_from(&SeamView::new(io), root)
    }

    /// [`load`](Self::load) observing a cancellation predicate.
    ///
    /// `None` means the predicate fired during the scan: no model is returned,
    /// because a half-indexed SDK is not a smaller SDK — it would silently
    /// resolve some imports and not others. The caller reports the
    /// cancellation, exactly as it does for a stopped project load.
    ///
    /// The checkpoints are the root listing, the declaration-root search, each
    /// declaration root and area, and the ambient-file scan's batch boundary.
    /// They are the scan's own natural boundaries; the predicate is the same
    /// one the project walk observes, so discovery and SDK load share one
    /// flag, not two.
    pub fn load_with_cancellation(
        io: &dyn LoaderIo,
        root: PathBuf,
        cancel: &(dyn Fn() -> bool + Sync),
    ) -> Option<SdkModel> {
        SdkModel::load_from_with_cancellation(&SeamView::new(io), root, cancel)
    }

    /// Build the model for `root`, reading listings and metadata from `view`.
    /// A missing/non-directory root produces an empty model. Scanning is
    /// bounded: it indexes package names from the top-level declaration areas
    /// only.
    ///
    /// The declaration roots are the existing ones below the first existing
    /// **platform base** of `<root>/openharmony`, `<root>/harmonyos`, `<root>`,
    /// `<root>/ets`, or of the same shapes below a child directory of `root`
    /// in name order — the two shapes an installed SDK is passed in. Below such
    /// a base **every** applicable tree is a declaration root, OpenHarmony's
    /// `<base>/openharmony/ets` first and HMS's `<base>/hms/ets` second (see
    /// the module docs for the order, the legacy fallbacks and the cost).
    /// Nothing below `api`/`component`/`kits`/top level of a root is walked, and
    /// each of those is read exactly one level deep. Package names keep their
    /// `@ohos.`/`@hms.`/`@kit.` prefix (`@ohos.abilityAccessCtrl.d.ts` ->
    /// `@ohos.abilityAccessCtrl`) because that prefix is what import specifiers
    /// use.
    ///
    /// A root that exists but declares nothing yields an **unavailable** model
    /// ([`is_available`](Self::is_available) is false) while
    /// [`root_is_dir`](Self::root_is_dir) stays true; only a root that is not a
    /// directory yields [`SdkModel::empty`]-like state (empty `identity`, no
    /// packages). Either way `root` is preserved as given.
    pub fn load_from(view: &dyn InputView, root: PathBuf) -> SdkModel {
        SdkModel::load_from_with_cancellation(view, root, &|| false)
            .expect("an uncancellable SDK scan always produces a model")
    }

    /// [`load_from`](Self::load_from) observing a cancellation predicate.
    ///
    /// `None` is a stopped scan; see
    /// [`load_with_cancellation`](Self::load_with_cancellation).
    pub fn load_from_with_cancellation(
        view: &dyn InputView,
        root: PathBuf,
        cancel: &(dyn Fn() -> bool + Sync),
    ) -> Option<SdkModel> {
        let mut cache = DirCache::new();
        if cancel() {
            return None;
        }
        if list(view, &root, &mut cache).is_none() {
            return Some(SdkModel {
                root,
                root_is_dir: false,
                roots: Vec::new(),
                packages: BTreeMap::new(),
                package_compatibility: BTreeMap::new(),
                package_metadata_complete: true,
                ambient_files: Vec::new(),
                standard_library_roots: Vec::new(),
                standard_library_files: Vec::new(),
                compiler_declaration_files: Vec::new(),
                ambient: Arc::new(AmbientNameIndex::empty()),
                lifecycle: LifecycleClass::SdkModel.track(),
                identity: String::new(),
                compile_sdk_level: None,
                device_capabilities: Arc::new(DeviceCapabilityMap::empty()),
            });
        }
        let mut packages = BTreeMap::new();
        let mut ambient_files = Vec::new();
        let mut standard_library_roots = Vec::new();
        let mut standard_library_files = Vec::new();
        let mut compiler_declaration_files = Vec::new();
        let mut unlistable_areas = Vec::new();
        // The one symlink-resolution question of a build, asked here so no
        // request ever has to ask it: each root records its canonical spelling
        // as an ownership alias. A view that cannot resolve paths (and a root
        // with no canonical spelling) answers `None`, which leaves ownership
        // purely lexical — exactly what the hermetic fixtures and the
        // pre-alias behaviour had.
        let found = declaration_roots(view, &root, &mut cache);
        if cancel() {
            return None;
        }
        let paths: Vec<PathBuf> = found.iter().map(|(path, _)| path.clone()).collect();
        let canonical = view.canonical_dirs(&paths);
        let roots: Vec<DeclarationRoot> = found
            .into_iter()
            .zip(canonical)
            .map(|((path, listed), canonical)| {
                let path = crate::text::normalize_path_spelling(path);
                let canonical =
                    canonical.map(|canonical| crate::text::normalize_path_spelling(canonical));
                let canonical = canonical.filter(|canonical| canonical.as_path() != path.as_path());
                DeclarationRoot {
                    path,
                    canonical,
                    listed,
                }
            })
            .collect();
        for root_of in &roots {
            // One checkpoint per declaration root: a root's areas are listed
            // below in a fixed sequence, and a tree with several roots must not
            // wait for the last one before observing a stop.
            if cancel() {
                return None;
            }
            if !root_of.listed {
                // The root exists but its listing could not be read: its
                // declaration areas are *unknown* surface, not empty ones. The
                // areas are recorded so the ambient discovery reports an
                // incomplete observation rather than a complete empty one.
                for area in DECL_AREAS {
                    unlistable_areas.push(root_of.path.join(area));
                }
                for area in [COMPONENT_AREA, API_GLOBAL_AREA] {
                    unlistable_areas.push(root_of.path.join(area));
                }
                unlistable_areas.push(root_of.path.clone());
                continue;
            }
            // A package name a higher-precedence root already declared stays
            // with that root: `index_declarations` and `index_kits` only fill a
            // name the merged table does not hold yet.
            for area in DECL_AREAS {
                // One checkpoint per declaration area: the listing and its
                // name scan are the unit of work here, and a root's areas are
                // independent of each other.
                if cancel() {
                    return None;
                }
                index_declarations(view, &root_of.path.join(area), &mut cache, &mut packages);
            }
            collect_arkts_annotation_declaration_files(
                view,
                &root_of.path.join("api"),
                &mut cache,
                &mut compiler_declaration_files,
                &mut unlistable_areas,
            );
            // Top-level declarations (`global.d.ts`, ...).
            if cancel() {
                return None;
            }
            index_declarations(view, &root_of.path, &mut cache, &mut packages);
            // The ambient areas, recorded for the bootstrap plan: the component
            // and top-level listings are the ones just read, and `api/global` is
            // the scan's one extra one-level listing per root (see the module
            // docs). A listing that fails records the area as unlistable instead
            // of quietly contributing no candidate: an area nobody could read is
            // *unknown* surface, not empty surface.
            for area in [COMPONENT_AREA, API_GLOBAL_AREA] {
                if cancel() {
                    return None;
                }
                let dir = root_of.path.join(area);
                if !known_absent_area(view, &root_of.path, area, &mut cache)
                    && !collect_declaration_files(view, &dir, &mut cache, &mut ambient_files)
                {
                    unlistable_areas.push(dir);
                }
            }
            if cancel() {
                return None;
            }
            if root_of.path.parent().and_then(Path::file_name)
                != Some(std::ffi::OsStr::new(HMS_DIR))
            {
                for area in COMPILER_DECLARATION_AREAS {
                    let dir = root_of.path.join(area);
                    match dir_state(view, &dir, &mut cache) {
                        DirState::Listed => {
                            collect_declaration_files(
                                view,
                                &dir,
                                &mut cache,
                                &mut compiler_declaration_files,
                            );
                        }
                        DirState::Unreadable => unlistable_areas.push(dir),
                        DirState::Absent => {}
                    }
                }
                let internal_names: BTreeSet<String> = compiler_declaration_files
                    .iter()
                    .filter_map(|path| declaration_name(path))
                    .collect();
                let aliases = root_of.path.join(COMPILER_ALIAS_DECLARATION_AREA);
                match dir_state(view, &aliases, &mut cache) {
                    DirState::Listed => {
                        if let Some(listing) = list(view, &aliases, &mut cache) {
                            compiler_declaration_files.extend(
                                listing
                                    .files
                                    .iter()
                                    .filter(|path| {
                                        declaration_name(path)
                                            .is_some_and(|name| internal_names.contains(&name))
                                    })
                                    .cloned(),
                            );
                            if listing.truncated() {
                                unlistable_areas.push(aliases);
                            }
                        }
                    }
                    DirState::Unreadable => unlistable_areas.push(aliases),
                    DirState::Absent => {}
                }
            }
            if cancel() {
                return None;
            }
            if !collect_declaration_files(view, &root_of.path, &mut cache, &mut ambient_files) {
                unlistable_areas.push(root_of.path.clone());
            }
            // ECMAScript globals live with the compiler, outside the ArkUI
            // areas. Index both the SDK's bundled compiler libraries and the
            // IDE's canonical ace-server copy; sorted declaration-path
            // precedence selects the reference copy when both are installed.
            let bundled_standard = root_of
                .path
                .join("build-tools/ets-loader/node_modules/typescript/lib");
            let ide_standard = ide_typescript_library_dirs(view, &root, &mut cache);
            // The two installs publish the same TypeScript standard-library
            // declarations under different paths. They are alternative copies,
            // not declaration-merging siblings: reading both makes every global
            // such as `Uint8Array` answer twice. Use the reference server's
            // canonical compiler copy whenever it is present, and read the SDK
            // bundle only as a fallback for fixtures or partial installations.
            let standard_dirs = if ide_standard.is_empty() {
                BTreeSet::from([bundled_standard])
            } else {
                ide_standard
            };
            for standard in standard_dirs {
                match dir_state(view, &standard, &mut cache) {
                    DirState::Listed => {
                        if let Some(listing) = list(view, &standard, &mut cache) {
                            let selected = selected_compiler_library_files(
                                view,
                                &listing,
                                &mut unlistable_areas,
                            );
                            ambient_files.extend(selected.iter().cloned());
                            standard_library_files.extend(selected);
                            standard_library_roots.push(standard.clone());
                            if listing.truncated() {
                                unlistable_areas.push(standard);
                            }
                        }
                    }
                    DirState::Unreadable => unlistable_areas.push(standard),
                    DirState::Absent => {}
                }
            }
            // ArkTS's compiler-owned global declarations (`console`, ...) live
            // beside the ECMAScript libraries rather than under the API root.
            // Add the one file that declares globals to the same ambient model.
            let compiler_declarations = root_of.path.join("build-tools/ets-loader/declarations");
            match dir_state(view, &compiler_declarations, &mut cache) {
                DirState::Listed => {
                    if let Some(listing) = list(view, &compiler_declarations, &mut cache) {
                        ambient_files.extend(
                            listing
                                .files
                                .iter()
                                .filter(|path| {
                                    path.file_name().and_then(|name| name.to_str())
                                        == Some("global.d.ts")
                                })
                                .cloned(),
                        );
                        if listing.truncated() {
                            unlistable_areas.push(compiler_declarations);
                        }
                    }
                }
                DirState::Unreadable => unlistable_areas.push(compiler_declarations),
                DirState::Absent => {}
            }
            ambient_files.sort();
            ambient_files.dedup();
            if cancel() {
                return None;
            }
            index_kits(
                view,
                &root_of.path.join(KITS_AREA),
                &mut cache,
                &mut packages,
            );
        }
        ambient_files.sort();
        ambient_files.dedup();
        standard_library_roots.sort();
        standard_library_roots.dedup();
        standard_library_files.sort();
        standard_library_files.dedup();
        compiler_declaration_files.sort();
        compiler_declaration_files.dedup();
        if cancel() {
            return None;
        }
        let compile_sdk_level = compile_sdk_level_of(view, &root, &mut cache);
        if cancel() {
            return None;
        }
        let device_capabilities = Arc::new(device_capabilities(view, &roots, &mut cache, cancel));
        let (package_compatibility, package_metadata_complete) =
            package_compatibility_index(view, &roots, &packages);
        if cancel() {
            return None;
        }
        let identity = identity_of(
            &root,
            &roots,
            &standard_library_roots,
            &packages,
            &package_compatibility,
        );
        let ambient = Arc::new(AmbientNameIndex::scan_with_cancellation(
            view,
            &ambient_files,
            unlistable_areas,
            cancel,
        )?);
        Some(SdkModel {
            root,
            root_is_dir: true,
            roots,
            packages,
            package_compatibility,
            package_metadata_complete,
            ambient_files,
            standard_library_roots,
            standard_library_files,
            compiler_declaration_files,
            ambient,
            lifecycle: LifecycleClass::SdkModel.track(),
            identity,
            compile_sdk_level,
            device_capabilities,
        })
    }

    pub fn empty() -> SdkModel {
        SdkModel {
            root: PathBuf::new(),
            root_is_dir: false,
            roots: Vec::new(),
            packages: BTreeMap::new(),
            package_compatibility: BTreeMap::new(),
            package_metadata_complete: true,
            ambient_files: Vec::new(),
            standard_library_roots: Vec::new(),
            standard_library_files: Vec::new(),
            compiler_declaration_files: Vec::new(),
            ambient: Arc::new(AmbientNameIndex::empty()),
            lifecycle: LifecycleClass::SdkModel.track(),
            identity: String::new(),
            compile_sdk_level: None,
            device_capabilities: Arc::new(DeviceCapabilityMap::empty()),
        }
    }

    /// The API level the reference linter derives from the SDK root, or
    /// `None` when no `sdk-pkg.json` could be read at either accepted location
    /// (`<root>/sdk-pkg.json`, `<root>/*/sdk-pkg.json`). Rules that the
    /// reference gates on `compileSdkLevel` stay inactive while it is
    /// unknown (see [`crate::features::diagnostics::stages::arkui_diagnostics`]);
    /// [`crate::check`] turns that state into an explicitly incomplete report
    /// when the active profile reaches such a rule.
    pub fn compile_sdk_level(&self) -> Option<u32> {
        self.compile_sdk_level
    }

    /// The raw path a package name resolved to: the declaration file for a
    /// file-backed package, or the directory of a directory-based kit that
    /// holds no index declaration.
    ///
    /// This is the accessor for a caller that wants the indexed path itself
    /// (tests, diagnostics, tooling). Resolution takes the typed
    /// [`resolve_target`](Self::resolve_target) instead, so it never has to
    /// re-derive whether the path is a file or a directory.
    pub fn resolve_package(&self, name: &str) -> Option<&PathBuf> {
        match self.packages.get(name)? {
            ModuleTarget::File(path) | ModuleTarget::Directory(path) => Some(path),
        }
    }

    /// The typed target a package name resolved to.
    pub fn resolve_target(&self, name: &str) -> Option<&ModuleTarget> {
        self.packages.get(name)
    }

    /// The **primary** declaration root (`<root>/openharmony/ets`, ...), the
    /// directory `api/`, `component/`, `kits/` and the top-level declarations
    /// hang off. `None` when no accepted root exists.
    ///
    /// For a platform that declares more than one tree this is the
    /// highest-precedence root, and the historically single-root contract is
    /// preserved byte-for-byte. Code that must consider the whole platform asks
    /// the ownership and area predicates ([`owns_declaration_path`],
    /// [`area_of`]) or [`declaration_roots`](Self::declaration_roots) instead
    /// of re-deriving a "the subroot" from this one path.
    ///
    /// [`owns_declaration_path`]: Self::owns_declaration_path
    pub fn declaration_subroot(&self) -> Option<&Path> {
        self.roots.first().map(|root| root.path.as_path())
    }

    /// Every declaration root of this model, in precedence order, the primary
    /// root ([`declaration_subroot`](Self::declaration_subroot)) first.
    ///
    /// A single-root SDK answers a one-element slice whose only entry is
    /// exactly [`declaration_subroot`](Self::declaration_subroot) — so a
    /// consumer that iterates this slice behaves identically for the old shapes.
    /// The slice is empty for a model with no accepted root.
    pub fn declaration_roots(&self) -> Vec<&Path> {
        self.roots.iter().map(|root| root.path.as_path()).collect()
    }

    /// The precedence rank of the declaration root that owns `path`, lower
    /// ranks first.
    ///
    /// Consumers that present package names together use this to preserve the
    /// platform's root precedence without re-deriving ownership from path
    /// spelling. `None` means the path belongs to no declaration root.
    pub fn declaration_root_rank(&self, path: &Path) -> Option<usize> {
        let (owner, _) = self.owning_root(path)?;
        self.roots.iter().position(|root| std::ptr::eq(root, owner))
    }

    /// Whether `path` is in the compiler standard-library surface selected by
    /// this model. These files are ambient declarations even though DevEco may
    /// install them outside the SDK platform directory.
    pub(crate) fn is_standard_library_path(&self, path: &Path) -> bool {
        let key = declaration_path_key(path);
        self.standard_library_files
            .iter()
            .any(|file| declaration_path_key(file) == key)
    }

    /// The declaration roots whose listing could **not** be read, sorted.
    ///
    /// A root exists (the discovery step found it) but nothing about its
    /// contents is known: its packages, its ambient files and its internal
    /// imports are all *unknown* rather than absent. The model still reports
    /// every package the roots it could read declare — one unreadable tree must
    /// not hide a readable one — and this accessor is how a caller says so
    /// honestly. Empty for a fully readable model, including every single-root
    /// fixture.
    pub fn incomplete_roots(&self) -> Vec<&Path> {
        let mut roots: Vec<&Path> = self
            .roots
            .iter()
            .filter(|root| !root.listed)
            .map(|root| root.path.as_path())
            .collect();
        roots.sort();
        roots
    }

    /// Whether `path` is inside the SDK's **declaration tree**: below **any**
    /// of the model's declaration roots, in either spelling this model recorded
    /// for that root — the configured one and, when the provider could resolve
    /// it at build time, its canonical spelling.
    ///
    /// This is the crate's **one** ownership rule; every consumer
    /// ([`crate::features::diagnostics`]' SDK isolation, the navigation and
    /// rename read-only policy) asks it instead of re-spelling
    /// `path.starts_with(subroot)`. Two sibling declaration roots (OpenHarmony
    /// and HMS) are owned by the same predicate: a consumer never has to know
    /// which tree a declaration came from.
    ///
    /// # Cost and IO
    ///
    /// Purely lexical and allocation-light: the candidate and every recorded
    /// root are put in absolute spelling with `.`/`..` removed textually
    /// ([`base_db::path_key`] + [`base_db::normalize_lexically`]), and compared
    /// component-wise. **No filesystem access**: the symlink question was asked
    /// once, while the model was built, and its answer is frozen on each root.
    /// A request that asks this predicate therefore performs no read, which is
    /// what keeps the LSP query path IO-free (`tests/database/no_query_io.rs`).
    ///
    /// Symlinks are the reason both spellings are stored: a process configured
    /// with `/link/sdk` publishes its declarations under that spelling while a
    /// client may spell the same file `/real/sdk/...` (or the other way round),
    /// and both must answer "the SDK owns this". A spelling that resolves
    /// outside every recorded root — a link to a *third* directory — is a
    /// different path identity for the whole crate (URIs are interned
    /// verbatim), so ownership is a lexical claim over the roots this model
    /// knows, not an open-ended "is this the same file" question.
    pub fn owns_declaration_path(&self, path: &Path) -> bool {
        let key = declaration_path_key(path);
        self.roots.iter().any(|root| {
            root.spellings().any(|dir| {
                let dir = declaration_path_key(dir);
                key != dir && key.starts_with(&dir)
            })
        })
    }

    /// Whether `path` is a **declaration file the SDK owns**: inside the
    /// declaration tree ([`owns_declaration_path`](Self::owns_declaration_path))
    /// *and* carrying a declaration suffix (`.d.ts`/`.d.ets`).
    ///
    /// The suffix test is part of the rule, not a caller's convenience: an SDK
    /// declaration area holds only declaration files, so a path under the tree
    /// with some other suffix is not the read-only declaration surface this
    /// predicate is about. The conjunction also runs the other way — a
    /// declaration file *outside* the tree is never SDK-owned, whatever its
    /// extension (`tests/.../sdk_declarations.rs` pins both directions).
    pub fn owns_declaration_file(&self, path: &Path) -> bool {
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        DECL_SUFFIXES.iter().any(|suffix| name.ends_with(suffix))
            && self.owns_declaration_path(path)
    }

    /// Whether two SDK-owned paths belong to different declaration roots.
    ///
    /// A sibling tree can legally repeat an ambient name or a module member.
    /// Its declarations remain independently resolvable, but they are not
    /// occurrences of the other tree's identity. Paths outside the SDK never
    /// satisfy this predicate, so project uses remain eligible.
    pub(crate) fn is_other_declaration_tree(&self, path: &Path, declaring: &Path) -> bool {
        let root_index = |candidate: &Path| {
            let key = declaration_path_key(candidate);
            self.roots.iter().rposition(|root| {
                root.spellings().any(|spelling| {
                    let dir = declaration_path_key(spelling);
                    key == dir || key.starts_with(&dir)
                })
            })
        };
        match (root_index(path), root_index(declaring)) {
            (Some(path_root), Some(declaring_root)) => path_root != declaring_root,
            (Some(path_root), None) => self.is_standard_library_path(declaring) && path_root > 0,
            _ => false,
        }
    }

    /// The declaration files of the SDK's ambient surface, sorted by path:
    /// every root's `<root>/component/*.d.ts`, its `<root>/api/global/*.d.ts`,
    /// the top-level declarations directly under `<root>`, the compiler's
    /// `lib.es*.d.ts` files, and compiler-owned `global.d.ts`.
    ///
    /// This is the closed candidate set for ambient/global discovery: the names
    /// this surface declares are indexed by
    /// [`ambient_index`](Self::ambient_index), and the bounded bootstrap plan
    /// publishes only files from this slice, so no bootstrap step can invent a
    /// file the SDK does not declare. Both declaration suffixes are recorded
    /// (`.d.ts` and `.d.ets`).
    ///
    /// `api/` itself is deliberately not an ambient area: its `@ohos.*` and
    /// `@hms.*` declarations are modules that only an import names. Two roots
    /// contribute their own three areas, so the slice can hold files from both
    /// trees; it stays sorted and deduped.
    pub fn ambient_files(&self) -> &[PathBuf] {
        &self.ambient_files
    }

    /// Which file declares each ambient/global name, with how completely the
    /// surface was observed (`resolution::ambient`).
    ///
    /// Built once, while this model was built, by scanning
    /// [`ambient_files`](Self::ambient_files) — so every reader (the loader's
    /// bootstrap plan, the query-side ambient index) is a pure, IO-free lookup
    /// over the model.
    pub fn ambient_index(&self) -> &AmbientNameIndex {
        &self.ambient
    }

    /// Whether the scan **indexed at least one SDK package**.
    ///
    /// This is deliberately not "the root path exists": a root that is a
    /// directory but declares nothing below an accepted subroot is unavailable,
    /// exactly like a root that does not exist, because a caller that treats
    /// "available" as "the API-gated rules ran" would otherwise report a clean
    /// project over an SDK the model never read. Use
    /// [`root_is_dir`](Self::root_is_dir) to tell the two empty reasons apart.
    pub fn is_available(&self) -> bool {
        !self.packages.is_empty()
    }

    /// The declaration roots an installed SDK at `root` exposes, read through
    /// `view`, without reading any declaration file.
    ///
    /// This is the discovery half of [`SdkModel::load_from`] exposed for callers
    /// that must subscribe the actual SDK trees before a model exists (the check
    /// watch). It probes the same bounded root shapes and costs the same few
    /// directory listings; an absent root yields an empty slice, and an
    /// unreadable candidate is still reported (the caller decides how to
    /// recover). It takes the view rather than building a production seam, so
    /// the caller owns the loader-boundary choice.
    pub fn declaration_roots_in(view: &dyn InputView, root: &Path) -> Vec<PathBuf> {
        let mut cache = DirCache::new();
        declaration_roots(view, root, &mut cache)
            .into_iter()
            .map(|(path, _)| path)
            .collect()
    }

    /// The declaration surface this model indexed, split into files and
    /// directory-based kits.
    ///
    /// This is the frozen model's own content set — no IO. A caller that hashes
    /// declaration content (the watch environment identity) reads exactly these
    /// paths through its own loader seam; nothing here re-walks the SDK.
    pub fn declaration_surface(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let mut files: BTreeSet<PathBuf> = self
            .ambient_files
            .iter()
            .chain(&self.compiler_declaration_files)
            .cloned()
            .collect();
        let mut directories: BTreeSet<PathBuf> = BTreeSet::new();
        for target in self.packages.values() {
            match target {
                ModuleTarget::File(path) => {
                    files.insert(path.clone());
                }
                ModuleTarget::Directory(path) => {
                    directories.insert(path.clone());
                }
            }
        }
        (
            files.into_iter().collect(),
            directories.into_iter().collect(),
        )
    }

    pub(crate) fn compiler_declaration_files(&self) -> &[PathBuf] {
        &self.compiler_declaration_files
    }

    pub(crate) fn standard_library_files(&self) -> &[PathBuf] {
        &self.standard_library_files
    }

    /// The SDK's device → SysCap mapping, loaded once while the
    /// model was built.
    ///
    /// Every lookup is raw SDK content: a device the SDK does not declare is
    /// [`DeviceLookup::Undeclared`] (unknown), and a model whose area is absent
    /// is [`DeviceLookup::NoMapping`] (also unknown) — never "the device has no
    /// capabilities" and never a hard-coded device list. The mapping's
    /// [`generation`](DeviceCapabilityMap::generation) is the content generation
    /// an applicability cache must include in its key.
    pub fn device_capabilities(&self) -> &DeviceCapabilityMap {
        &self.device_capabilities
    }

    /// The declaration area `path` belongs to, relative to whichever
    /// declaration root of this model owns it.
    ///
    /// This is the **one** place the SDK's directory layout is interpreted:
    /// [`SdkArea`] names what a path is, and every consumer — the loader's
    /// bounded bootstrap, the query-side ambient index, the package scan and
    /// the tests — derives ownership from it instead of re-spelling
    /// `component`/`api/global` path joins. `path` need not exist; the
    /// classification is lexical, exactly like the model's package identity.
    ///
    /// The roots are asked in precedence order and the **deepest owning root**
    /// answers first, so a path below two nested roots is classified against
    /// the more specific one. A path outside every root, or a model with no
    /// root, is [`SdkArea::Other`] — the safe answer, because nothing outside
    /// the declaration tree can be an SDK declaration.
    ///
    /// One vocabulary covers the whole platform: `<hms-root>/kits/**` is
    /// [`SdkArea::Kits`] exactly like `<openharmony-root>/kits/**`, so a
    /// consumer asking "is this an importable SDK module?" needs no second
    /// rule for the HMS tree.
    pub fn area_of(&self, path: &Path) -> SdkArea {
        let Some((_, spelling)) = self.owning_root(path) else {
            return SdkArea::Other;
        };
        // `path` was contained by this root's **matched spelling** (the
        // configured one or the canonical alias it recorded), so the area is
        // interpreted against that same spelling; stripping the configured
        // root here would answer `Other` for a path the model just called
        // owned.
        let path_key = declaration_path_key(path);
        let spelling_key = declaration_path_key(spelling);
        let Ok(relative) = path_key.strip_prefix(spelling_key) else {
            return SdkArea::Other;
        };
        let mut components = relative.components();
        let Some(first) = components.next() else {
            // The root itself, not a declaration.
            return SdkArea::Other;
        };
        let first = first.as_os_str();
        if first == COMPONENT_AREA {
            return SdkArea::Component;
        }
        if first == "api" {
            return match components.next() {
                Some(second) if second.as_os_str() == "global" => SdkArea::Global,
                _ => SdkArea::Api,
            };
        }
        if first == KITS_AREA {
            return SdkArea::Kits;
        }
        SdkArea::TopLevel
    }

    /// The declaration root that owns `path` **and the spelling of it that
    /// matched**: the last root in precedence order whose configured spelling or
    /// canonical alias contains `path`, and the only one whose [`SdkArea`]
    /// classification is then used.
    ///
    /// Roots are nested in the one shape discovery produces by accident — a
    /// base that lists as a child of the root *and* as a platform directory
    /// below it — and "last" is the deepest by construction, because
    /// [`declaration_roots`](Self::declaration_roots) pushes a base's own trees
    /// after its children's. **Root** precedence decides which root wins first,
    /// so a root's second (canonical) spelling can never let a shallower root
    /// beat a deeper one: the deeper root is asked before the shallower root is
    /// ever considered.
    ///
    /// The returned spelling is what every relative decision must use. A root
    /// answers two spellings for the same tree (see
    /// [`owns_declaration_path`](Self::owns_declaration_path)), and a canonical
    /// request must be classified against the canonical spelling rather than
    /// the configured one.
    fn owning_root(&self, path: &Path) -> Option<(&DeclarationRoot, &Path)> {
        let key = declaration_path_key(path);
        self.roots.iter().rev().find_map(|root| {
            root.spellings()
                .find(|spelling| {
                    let dir = declaration_path_key(spelling);
                    key == dir || key.starts_with(&dir)
                })
                .map(|spelling| (root, spelling))
        })
    }

    /// Whether `path` is in one of a declaration root's own
    /// **ambient/global declaration** areas: a `.d.ts`/`.d.ets` file directly
    /// in the root, in its `component/` area or in its `api/global/` area.
    ///
    /// The three areas are the SDK's ambient surface. The compiler's
    /// `lib.es*.d.ts` files, including the IDE's canonical ace-server copy, and
    /// `build-tools/ets-loader/declarations/global.d.ts` are named exceptions:
    /// their declarations are language globals even though they live below a
    /// build-tools path.
    /// `api/@ohos.*.d.ts` sits directly under `api/`, **not** under
    /// `api/global/`, and `kits/**` is a barrel tree: neither is an ambient
    /// global, so both answer `false` even though a sibling loader publishes
    /// them as ordinary modules. A nested file below `component/` or
    /// `api/global/` is likewise not ambient: the areas are read exactly one
    /// level deep, so a declaration in a subdirectory is a module the SDK's own
    /// imports name, not a global.
    ///
    /// Both declaration trees answer this rule identically, which is what lets
    /// the ambient bootstrap publish an HMS global without a second path rule.
    pub fn is_ambient_declaration(&self, path: &Path) -> bool {
        if self.is_standard_library_path(path) {
            return true;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return false;
        };
        if !DECL_SUFFIXES.iter().any(|suffix| name.ends_with(suffix)) {
            return false;
        }
        let Some((_, spelling)) = self.owning_root(path) else {
            return false;
        };
        let path = crate::text::normalize_path_spelling(path);
        let spelling = crate::text::normalize_path_spelling(spelling);
        if path == spelling.join(COMPILER_GLOBAL_DECLARATION) {
            return true;
        }
        if path.parent() == Some(spelling.join(COMPILER_LANGUAGE_LIBRARY_DIRECTORY).as_path())
            && name.starts_with("lib.es")
            && name.ends_with(".d.ts")
        {
            return true;
        }
        let Some(parent) = path.parent() else {
            return false;
        };
        match self.area_of(&path) {
            SdkArea::TopLevel => parent == spelling,
            SdkArea::Component => parent == spelling.join(COMPONENT_AREA),
            SdkArea::Global => parent == spelling.join(API_GLOBAL_AREA),
            SdkArea::Api | SdkArea::Kits | SdkArea::Other => false,
        }
    }

    /// Whether the SDK root was a readable directory when the model was built.
    ///
    /// `false` means the model scanned nothing at all (a missing root, a file,
    /// an unreadable directory); `true` with [`is_available`](Self::is_available)
    /// false means the directory was read and declares no SDK package below any
    /// accepted subroot.
    pub fn root_is_dir(&self) -> bool {
        self.root_is_dir
    }

    /// Stable identity used in cache keys and result IDs: the root basename
    /// plus a digest of the model's surface — every declaration root in
    /// precedence order (its stable spelling key and whether its listing was
    /// read) and the merged package table. Non-empty for a named root that
    /// indexed nothing; empty only for [`SdkModel::empty`] and a root that is
    /// not a directory.
    pub fn identity(&self) -> &str {
        &self.identity
    }

    /// All indexed package names, sorted.
    pub fn packages(&self) -> Vec<&str> {
        self.packages.keys().map(String::as_str).collect()
    }

    /// Whether `name` is importable for a source targeting `api_level`.
    ///
    /// The answer is read from the module declaration header indexed with the
    /// SDK model. Missing or unreadable metadata keeps the historical inclusion
    /// rather than hiding a package on incomplete evidence.
    pub fn package_is_available(&self, name: &str, api_level: u32) -> bool {
        self.package_compatibility.get(name).is_none_or(|facts| {
            facts.since.is_none_or(|since| since <= api_level) && !facts.form_only
        })
    }

    /// Whether every API module declaration header was readable.
    pub fn package_metadata_complete(&self) -> bool {
        self.package_metadata_complete
    }
}

/// The lexical key two SDK declaration paths are compared by: absolute spelling
/// (`std::path::absolute`, no IO, no symlink resolution) with `.` and `..`
/// removed textually ([`normalize_lexically`]).
///
/// Deliberately not the canonicalizing filesystem call: this is the key a
/// **query** compares with, and a query must not read the filesystem. The
/// symlink half of the question is answered once, while the model is built, and
/// stored as [`SdkModel::canonical_subroot`].
fn declaration_path_key(path: &Path) -> PathBuf {
    normalize_lexically(&path_key(&crate::text::normalize_path_spelling(path)))
}

/// Index `*.d.ts`/`*.d.ets` files directly inside `dir` (one level, no
/// recursion). Sorted by file name; the first definition of a name wins.
fn index_declarations(
    view: &dyn InputView,
    dir: &Path,
    cache: &mut DirCache,
    out: &mut BTreeMap<String, ModuleTarget>,
) {
    let Some(listing) = list(view, dir, cache) else {
        return;
    };
    for file in &listing.files {
        if let Some(name) = declaration_name(file) {
            out.entry(name)
                .or_insert_with(|| ModuleTarget::File(file.clone()));
        }
    }
}

/// Record the declaration files directly inside one ambient area (one level, no
/// recursion): the same filter `index_declarations` applies (declaration suffix
/// only, hidden files skipped), but keeping the paths instead of the names.
///
/// `false` means the area could not be listed at all, so the caller records an
/// unknown (not empty) ambient area.
/// Optional SDK areas may be absent. Only a complete parent listing proves
/// absence; a present but unreadable directory remains an incomplete surface.
fn known_absent_area(view: &dyn InputView, root: &Path, area: &str, cache: &mut DirCache) -> bool {
    // HMS is an overlay on the core declaration tree: it may omit these
    // areas. A core SDK without its ambient areas remains incomplete.
    if root.parent().and_then(Path::file_name) != Some(std::ffi::OsStr::new(HMS_DIR)) {
        return false;
    }
    let mut parent = root.to_path_buf();
    for component in Path::new(area).components() {
        let Some(listing) = list(view, &parent, cache) else {
            return false;
        };
        let child = parent.join(component);
        if !listing.truncated() && !listing.dirs.contains(&child) && !listing.other.contains(&child)
        {
            return true;
        }
        parent = child;
    }
    false
}

fn collect_declaration_files(
    view: &dyn InputView,
    dir: &Path,
    cache: &mut DirCache,
    out: &mut Vec<PathBuf>,
) -> bool {
    let Some(listing) = list(view, dir, cache) else {
        return false;
    };
    for file in &listing.files {
        if declaration_name(file).is_some() {
            out.push(file.clone());
        }
    }
    true
}

fn collect_arkts_annotation_declaration_files(
    view: &dyn InputView,
    dir: &Path,
    cache: &mut DirCache,
    out: &mut Vec<PathBuf>,
    unlistable: &mut Vec<PathBuf>,
) {
    let Some(listing) = list(view, dir, cache) else {
        return;
    };
    if listing.truncated() {
        unlistable.push(dir.to_path_buf());
    }
    for file in listing
        .files
        .iter()
        .filter(|file| file.extension().and_then(|ext| ext.to_str()) == Some("ets"))
    {
        let Some(text) = view.text(file) else {
            unlistable.push(file.clone());
            continue;
        };
        if text
            .lines()
            .any(|line| line.trim_start().starts_with("export @interface"))
        {
            out.push(file.clone());
        }
    }
}

/// Index `kits/`: `@kit.*` declarations as files, plus directory-based kits
/// (`kits/<name>/index.d.ets`), falling back to the directory itself.
fn index_kits(
    view: &dyn InputView,
    dir: &Path,
    cache: &mut DirCache,
    out: &mut BTreeMap<String, ModuleTarget>,
) {
    let Some(listing) = list(view, dir, cache) else {
        return;
    };
    for file in &listing.files {
        if let Some(name) = declaration_name(file) {
            out.entry(name)
                .or_insert_with(|| ModuleTarget::File(file.clone()));
        }
    }
    for child in &listing.dirs {
        let Some(name) = child.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let entry = kit_target(view, child, cache);
        out.entry(name.to_string()).or_insert(entry);
    }
}

/// Target of a directory-based kit: its index declaration when it has one,
/// otherwise the directory itself — there is no declaration file to name, and
/// saying so (rather than naming an arbitrary file) keeps the kind honest.
fn kit_target(view: &dyn InputView, dir: &Path, cache: &mut DirCache) -> ModuleTarget {
    if let Some(listing) = list(view, dir, cache) {
        for candidate in KIT_INDEX_NAMES {
            let present = listing
                .files
                .iter()
                .any(|file| file.file_name().and_then(|name| name.to_str()) == Some(candidate));
            if present {
                return ModuleTarget::File(dir.join(candidate));
            }
        }
    }
    ModuleTarget::Directory(dir.to_path_buf())
}

/// Package name of a declaration file: the file stem without `.d.ts`/`.d.ets`.
fn declaration_name(file: &Path) -> Option<String> {
    let name = file.file_name()?.to_str()?;
    if name.starts_with('.') {
        return None;
    }
    let stem = DECL_SUFFIXES
        .iter()
        .find_map(|suffix| name.strip_suffix(suffix))?;
    if stem.is_empty() {
        None
    } else {
        Some(stem.to_string())
    }
}

/// The declaration roots of one **platform base**, in precedence order: the
/// OpenHarmony tree first, then the HMS tree when the same base declares one.
///
/// The base is a directory that may hold the modern layout (`openharmony/`,
/// `hms/`, `harmonyos/`) or the legacy one (an `ets` tree directly below it, or
/// a bare `openharmony` directory that already is a declaration root). The
/// primary tree is chosen in the historical candidate order, so a root that
/// offers several shapes keeps resolving to the same one as before; the HMS
/// sibling is then added **behind** it, never in front, which is what makes
/// package precedence a constant of the layout.
///
/// An empty result means the base declares no tree at all (a directory that
/// merely exists is not a base).
///
/// A candidate that exists but cannot be read is still a declaration root: it is
/// returned with `listed == false`, so the model records it as *unknown*
/// surface instead of silently pretending the platform never had an HMS tree.
///
/// # Cost
///
/// The probes short-circuit exactly as the historical single-root search did: the
/// candidates are asked in order and the first **readable** one ends the walk, so
/// a healthy root costs the same reads it always did. Only the degenerate case —
/// no candidate readable — continues past the first failure, to record the
/// unreadable one instead of reporting an empty platform; that path costs a probe
/// per candidate and is the one a caller most needs explained. The HMS sibling is
/// one further probe whenever a primary root was found.
fn base_declaration_roots(
    view: &dyn InputView,
    base: &Path,
    cache: &mut DirCache,
) -> Vec<(PathBuf, bool)> {
    let candidates = [
        base.join(OPENHARMONY_DIR).join(ETS_DIR),
        base.join(PLATFORM_DIRS[1]).join(ETS_DIR),
        base.join(ETS_DIR),
        base.join(OPENHARMONY_DIR),
    ];
    // The historical contract: the first **readable** candidate wins, so a
    // single-root layout keeps resolving to exactly the same directory (and
    // spends exactly the same reads) as before.
    let mut primary: Option<(PathBuf, bool)> = None;
    for candidate in candidates {
        match dir_state(view, &candidate, cache) {
            DirState::Listed => {
                primary = Some((candidate, true));
                break;
            }
            DirState::Unreadable => {
                // Not readable, so this is not the winner — but remember it, so
                // that a base with no readable tree at all still reports the
                // one that exists rather than an empty platform.
                primary.get_or_insert((candidate, false));
            }
            DirState::Absent => {}
        }
    }
    let Some(primary) = primary else {
        return Vec::new();
    };
    let mut roots = vec![primary];
    let hms = base.join(HMS_DIR).join(ETS_DIR);
    match dir_state(view, &hms, cache) {
        DirState::Listed => roots.push((hms, true)),
        DirState::Unreadable => roots.push((hms, false)),
        DirState::Absent => {}
    }
    roots
}

/// Every declaration root below `root`, in precedence order, each with whether
/// its listing could be read.
///
/// The **base** is chosen first, exactly as the historical single-root search
/// chose it: the direct shapes of `root` before the same shapes below each child
/// directory in name order, the first base that declares a tree winning.
/// [`base_declaration_roots`] then yields that base's OpenHarmony root followed
/// by its HMS root, so a real platform's two declaration trees are both
/// modelled while a root that offers only one keeps answering exactly what it
/// answered before.
///
/// The order is built from constants and a name-sorted child list only, never
/// from the order a directory listing came back in. The list is cut at
/// [`MAX_DECL_ROOTS`]: a pathological tree keeps its highest-precedence roots
/// and reports the rest as unread surface through
/// [`SdkModel::incomplete_roots`].
fn declaration_roots(
    view: &dyn InputView,
    root: &Path,
    cache: &mut DirCache,
) -> Vec<(PathBuf, bool)> {
    let bases = std::iter::once(root.to_path_buf()).chain(child_dirs(view, root, cache));
    for base in bases {
        let roots = base_declaration_roots(view, &base, cache);
        if !roots.is_empty() {
            return roots.into_iter().take(MAX_DECL_ROOTS).collect();
        }
    }
    Vec::new()
}

/// The canonical ace-server TypeScript libraries reachable from an SDK path.
///
/// An installed IDE exposes its SDK below `<ide>/sdk`, while the reference
/// language server reads its standard-library declarations from
/// `<ide>/plugins/openharmony/ace-server`. The SDK root itself remains the
/// ownership boundary. This discovery only locates the compiler copy of the
/// same standard-library surface and keeps the canonical spelling because that
/// is the spelling the reference server publishes.
fn ide_typescript_library_dirs(
    view: &dyn InputView,
    root: &Path,
    cache: &mut DirCache,
) -> BTreeSet<PathBuf> {
    let mut found = BTreeSet::new();
    for ancestor in root.ancestors() {
        let candidate = ancestor.join("plugins/openharmony/ace-server/node_modules/typescript/lib");
        if dir_state(view, &candidate, cache) != DirState::Listed {
            continue;
        }
        let canonical = view
            .canonical_dirs(std::slice::from_ref(&candidate))
            .into_iter()
            .next()
            .flatten()
            .unwrap_or(candidate);
        if dir_state(view, &canonical, cache) == DirState::Listed {
            found.insert(canonical);
        }
    }
    found
}

fn compiler_library_files(listing: &DirListing) -> Vec<PathBuf> {
    listing
        .files
        .iter()
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("lib.es") && name.ends_with(".d.ts"))
        })
        .cloned()
        .collect()
}

/// Select the compiler libraries reachable from the ES2020 entry point.
///
/// DevEco's compiler also ships later and DOM libraries that TypeScript does
/// not load for the ArkTS ES2020 surface. The entry file's
/// `/// <reference lib="…" />` closure is the compiler's own selection rule,
/// so the SDK model does not maintain a list of library names.
fn selected_compiler_library_files(
    view: &dyn InputView,
    listing: &DirListing,
    unlistable: &mut Vec<PathBuf>,
) -> Vec<PathBuf> {
    const ENTRY: &str = "lib.es2020.d.ts";

    let files = compiler_library_files(listing);
    let by_name: BTreeMap<&str, &Path> = files
        .iter()
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?;
            let library = name.strip_prefix("lib.")?.strip_suffix(".d.ts")?;
            Some((library, path.as_path()))
        })
        .collect();
    let Some(entry) = files
        .iter()
        .find(|path| path.file_name().and_then(|name| name.to_str()) == Some(ENTRY))
    else {
        return files;
    };

    let mut pending = std::collections::VecDeque::from([entry.clone()]);
    let mut selected = std::collections::BTreeSet::new();
    while let Some(path) = pending.pop_front() {
        if !selected.insert(path.clone()) {
            continue;
        }
        let Some(text) = view.text(&path) else {
            unlistable.push(path);
            continue;
        };
        for library in referenced_library_names(&text) {
            if let Some(referenced) = by_name.get(library) {
                pending.push_back((*referenced).to_path_buf());
            }
        }
    }
    selected.into_iter().collect()
}

fn referenced_library_names(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter_map(|line| {
        line.trim()
            .strip_prefix("/// <reference lib=\"")?
            .split_once('"')
            .map(|(name, _)| name)
    })
}

/// What a discovery probe learned about one candidate directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DirState {
    /// The directory lists: its contents are known.
    Listed,
    /// The directory exists (or the provider could not say it does not), but its
    /// listing failed. Its contents are *unknown*, not empty.
    Unreadable,
    /// The provider answered that the path is not a directory.
    Absent,
}

/// Classify one candidate directory without reading it twice.
///
/// The three-way answer is the point ([`DirAnswer`]): a probe that fails for a
/// reason other than "not found" is no evidence of absence, so a declaration
/// root behind it must be recorded as unknown surface rather than dropped.
fn dir_state(view: &dyn InputView, dir: &Path, cache: &mut DirCache) -> DirState {
    match cache.read_answer(view, dir) {
        DirAnswer::Listed(_) => DirState::Listed,
        DirAnswer::Unavailable(_) => DirState::Unreadable,
        // `Unknown` is a view with no layer to answer at all: it holds no
        // listing and no provider, which for discovery is the same as absent.
        DirAnswer::Missing | DirAnswer::Unknown => DirState::Absent,
    }
}

/// The child directories of `dir`, sorted by path so every scan over them is
/// deterministic whatever order the listing or the filesystem returned.
fn child_dirs(view: &dyn InputView, dir: &Path, cache: &mut DirCache) -> Vec<PathBuf> {
    let mut children = list(view, dir, cache)
        .map(|listing| listing.dirs.clone())
        .unwrap_or_default();
    children.sort();
    children
}

/// Read every declaration root's `api/device-define/*.json` into one mapping.
///
/// The read is bounded by [`MAX_DEVICE_DEFINE_FILES`] and
/// [`MAX_DEVICE_DEFINE_BYTES`], and every failure is recorded rather than
/// dropped: an unlistable area, a truncated listing and a malformed file land in
/// [`DeviceCapabilityMap::unreadable`] and make the mapping incomplete, a file
/// past the byte bound lands in [`DeviceCapabilityMap::oversized`], and a
/// well-formed `.json` that is not a device map is counted in
/// [`DeviceCapabilityMap::skipped`] — the pinned `hms` tree ships
/// `api-white-list.json`, `kit-version.json` and `syscap-version.json` beside
/// its device files, and none of them is a `{SysCaps: […]}` document.
fn device_capabilities(
    view: &dyn InputView,
    roots: &[DeclarationRoot],
    cache: &mut DirCache,
    cancel: &(dyn Fn() -> bool + Sync),
) -> DeviceCapabilityMap {
    let mut devices: BTreeMap<String, DeviceCapabilities> = BTreeMap::new();
    let mut reference_devices: BTreeMap<String, DeviceCapabilities> = BTreeMap::new();
    let mut unreadable = Vec::new();
    let mut oversized = Vec::new();
    // Device names whose own file could not be read (or parsed). Their readable
    // siblings in other roots are only half the declaration, so the device is
    // `Incomplete` rather than `Known`.
    let mut incomplete_devices: BTreeSet<String> = BTreeSet::new();
    let mut skipped = 0usize;
    let mut area_declared = false;
    let mut read_files = 0usize;
    for (root_index, root_of) in roots.iter().enumerate() {
        if cancel() {
            return DeviceCapabilityMap::empty();
        }
        if !root_of.listed {
            // The root exists but nothing about its contents is known, so its
            // device area is *unknown* rather than absent.
            unreadable.push(root_of.path.join(DEVICE_DEFINE_AREA));
            continue;
        }
        let dir = root_of.path.join(DEVICE_DEFINE_AREA);
        match dir_state(view, &dir, cache) {
            DirState::Listed => {}
            DirState::Unreadable => {
                unreadable.push(dir);
                continue;
            }
            DirState::Absent => continue,
        }
        let Some(listing) = list(view, &dir, cache) else {
            unreadable.push(dir);
            continue;
        };
        area_declared = true;
        if listing.truncated() {
            unreadable.push(dir.clone());
        }
        let mut files: Vec<&PathBuf> = listing
            .files
            .iter()
            .filter(|file| {
                file.extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
            })
            .collect();
        files.sort();
        for file in files {
            if cancel() {
                return DeviceCapabilityMap::empty();
            }
            read_files += 1;
            if read_files > MAX_DEVICE_DEFINE_FILES {
                unreadable.push(dir.clone());
                break;
            }
            let Some(name) = file
                .file_stem()
                .and_then(|stem| stem.to_str())
                .filter(|name| !name.is_empty())
            else {
                unreadable.push(file.clone());
                continue;
            };
            let Some(text) = view.text(file) else {
                unreadable.push(file.clone());
                incomplete_devices.insert(name.to_owned());
                continue;
            };
            if text.len() > MAX_DEVICE_DEFINE_BYTES {
                oversized.push(file.clone());
                incomplete_devices.insert(name.to_owned());
                continue;
            }
            let Ok(document) = serde_json::from_str::<serde_json::Value>(&text) else {
                unreadable.push(file.clone());
                incomplete_devices.insert(name.to_owned());
                continue;
            };
            let Some(caps) = document.get(DEVICE_DEFINE_KEY) else {
                skipped += 1;
                continue;
            };
            let Some(caps) = caps.as_array() else {
                unreadable.push(file.clone());
                incomplete_devices.insert(name.to_owned());
                continue;
            };
            let mut syscaps = BTreeSet::new();
            let mut malformed = false;
            for cap in caps {
                match cap.as_str() {
                    Some(cap) if !cap.is_empty() => {
                        syscaps.insert(cap.to_owned());
                    }
                    _ => malformed = true,
                }
            }
            if malformed {
                unreadable.push(file.clone());
                incomplete_devices.insert(name.to_owned());
                continue;
            }
            let device = devices
                .entry(name.to_owned())
                .or_insert_with(|| DeviceCapabilities {
                    name: name.to_owned(),
                    syscaps: BTreeSet::new(),
                    sources: Vec::new(),
                    complete: true,
                });
            device.syscaps.extend(syscaps.iter().cloned());
            device.sources.push(file.clone());
            if root_index == 0 {
                let reference = reference_devices.entry(name.to_owned()).or_insert_with(|| {
                    DeviceCapabilities {
                        name: name.to_owned(),
                        syscaps: BTreeSet::new(),
                        sources: Vec::new(),
                        complete: true,
                    }
                });
                reference.syscaps.extend(syscaps);
                reference.sources.push(file.clone());
            }
        }
    }
    for (name, capabilities) in devices.iter_mut() {
        capabilities.complete = !incomplete_devices.contains(name);
    }
    for (name, capabilities) in reference_devices.iter_mut() {
        capabilities.complete = !incomplete_devices.contains(name);
    }
    unreadable.sort();
    unreadable.dedup();
    oversized.sort();
    let generation = device_generation(
        &devices,
        &reference_devices,
        &unreadable,
        &oversized,
        skipped,
        area_declared,
    );
    DeviceCapabilityMap {
        devices,
        reference_devices,
        unreadable,
        oversized,
        skipped,
        area_declared,
        generation,
    }
}

/// The content generation of a device mapping: a digest of the parsed
/// capability sets, the files that could not be read, the files skipped as
/// non-device documents, and whether the area exists at all.
fn device_generation(
    devices: &BTreeMap<String, DeviceCapabilities>,
    reference_devices: &BTreeMap<String, DeviceCapabilities>,
    unreadable: &[PathBuf],
    oversized: &[PathBuf],
    skipped: usize,
    area_declared: bool,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(if area_declared { "declared" } else { "absent" });
    for (name, capabilities) in devices {
        hasher.update(name.as_bytes());
        for cap in &capabilities.syscaps {
            hasher.update(cap.as_bytes());
        }
    }
    hasher.update(b"reference");
    for (name, capabilities) in reference_devices {
        hasher.update(name.as_bytes());
        for cap in &capabilities.syscaps {
            hasher.update(cap.as_bytes());
        }
    }
    for path in unreadable {
        hasher.update(path.to_string_lossy().as_bytes());
    }
    for path in oversized {
        hasher.update(path.to_string_lossy().as_bytes());
    }
    hasher.update(skipped.to_le_bytes());
    format!("device-define:{:016x}", {
        let digest: [u8; 8] = hasher.finalize()[..8]
            .try_into()
            .expect("sha256 always yields at least eight bytes");
        u64::from_le_bytes(digest)
    })
}

/// Stable identity: root basename plus a digest of the model's real surface —
/// the declaration roots in precedence order and the merged package table.
///
/// Each root contributes, in order, the stable spelling key of its declaration
/// directory (see [`DeclarationRoot::spelling_key`]) and its
/// [`listed`](DeclarationRoot::listed) state. Both halves are deterministic:
/// roots are in precedence order, package keys are sorted, so the digest is
/// stable across filesystems and scan orders.
fn identity_of(
    root: &Path,
    roots: &[DeclarationRoot],
    standard_library_roots: &[PathBuf],
    packages: &BTreeMap<String, ModuleTarget>,
    package_compatibility: &BTreeMap<String, PackageCompatibility>,
) -> String {
    let name = root
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("sdk");
    let mut hasher = Sha256::new();
    for root_of in roots.iter().take(MAX_DIGEST_ROOTS) {
        hasher.update(root_of.spelling_key().to_string_lossy().as_bytes());
        hasher.update([0u8]);
        hasher.update([u8::from(root_of.listed)]);
        hasher.update([0u8]);
    }
    for standard in standard_library_roots.iter().take(MAX_DIGEST_ROOTS) {
        hasher.update(declaration_path_key(standard).to_string_lossy().as_bytes());
        hasher.update([0u8]);
    }
    // A section break keeps the root half and the package half from running
    // together ambiguously (a package name may end in the root half's
    // delimiter).
    hasher.update([1u8]);
    for package in packages.keys().take(MAX_DIGEST_PACKAGES) {
        hasher.update(package.as_bytes());
        hasher.update([0u8]);
    }
    hasher.update([2u8]);
    for (package, facts) in package_compatibility.iter().take(MAX_DIGEST_PACKAGES) {
        hasher.update(package.as_bytes());
        hasher.update([0u8]);
        hasher.update(facts.since.unwrap_or(0).to_le_bytes());
        hasher.update([u8::from(facts.form_only)]);
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut digest = String::with_capacity(64);
    for byte in hasher.finalize().iter() {
        digest.push(HEX[(*byte >> 4) as usize] as char);
        digest.push(HEX[(*byte & 0x0f) as usize] as char);
    }
    format!("{name}:{digest}")
}

/// Read one directory through the view and the cache, cloned so the caller
/// keeps scanning. A directory the view does not know contributes nothing.
fn list(view: &dyn InputView, dir: &Path, cache: &mut DirCache) -> Option<DirListing> {
    cache.read_from(view, dir).cloned()
}

/// The linter `compileSdkLevel` of an SDK root: the highest `apiVersion`
/// among the `sdk-pkg.json` entries one level below the root — the root's own
/// file (the platform-directory shape) first, then each child directory in
/// name order (the SDK-root shape) — reduced exactly like the reference's
/// `SdkManager` + `getSdkLevelForOutput` pair.
///
/// The reference first folds `sdk-pkg.json` into an SDK version string
/// (`platformVersion(apiVersion)`, or the bare `platformVersion` once
/// `apiVersion >= 26`), then maps it back to a rule option: a version whose
/// numeric API level is at least 26 is kept as written, anything else is
/// reduced to its `(API)` suffix (or its leading digits when no suffix was
/// written). `parseInt` semantics then take the leading integer. Every step
/// is reproduced here so the gate matches the reference for both the modern
/// (`26.0.0`) and the classic (`6.0.2(22)`) SDK metadata layouts.
///
/// The root's own file is read first, so an `apiVersion` tie resolves to it;
/// nothing below one child level is read, so a metadata file a grandchild
/// holds is deliberately not part of the decision.
fn compile_sdk_level_of(view: &dyn InputView, root: &Path, cache: &mut DirCache) -> Option<u32> {
    let mut candidates = vec![root.join(SDK_PKG_FILE)];
    for child in child_dirs(view, root, cache) {
        candidates.push(child.join(SDK_PKG_FILE));
    }
    let mut best: Option<(u32, u32)> = None;
    for file in &candidates {
        let Some(text) = view.text(file) else {
            continue;
        };
        let Ok(pkg) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let data = pkg.get("data");
        // The reference reads `apiVersion` and `platformVersion` off `data`
        // with a `0`/`""` fallback; a missing field never skips the entry.
        let api_version = data
            .and_then(|data| data.get("apiVersion"))
            .and_then(json_number)
            .unwrap_or(0);
        let platform_version = data
            .and_then(|data| data.get("platformVersion"))
            .and_then(|value| value.as_str())
            .unwrap_or("");
        if best.is_none_or(|(best_api, _)| api_version > best_api) {
            best = Some((
                api_version,
                compile_sdk_level(api_version, platform_version),
            ));
        }
    }
    best.map(|(_, level)| level)
}

/// `parseInt` of a JSON string or number field, mirroring the reference's
/// `parseInt(value, 10) || 0` (the field is a string in the SDK schema; a
/// numeric spelling is accepted the same way).
fn json_number(value: &serde_json::Value) -> Option<u32> {
    match value {
        serde_json::Value::Number(number) => Some(match number.as_u64() {
            Some(number) => u32::try_from(number).unwrap_or(u32::MAX),
            None => leading_int(&number.to_string()),
        }),
        serde_json::Value::String(text) => Some(leading_int(text)),
        _ => None,
    }
}

/// The rule option the reference computes from one SDK's metadata; see
/// [`compile_sdk_level_of`] for the derivation.
fn compile_sdk_level(api_version: u32, platform_version: &str) -> u32 {
    let sdk_version = if api_version >= SDK_VERSION_FOLDS_API_LEVEL {
        platform_version.to_string()
    } else {
        format!("{platform_version}({api_version})")
    };
    let level = if numeric_api_level(&sdk_version) >= SDK_VERSION_FOLDS_API_LEVEL {
        sdk_version
    } else {
        extract_api_level(&sdk_version)
    };
    leading_int(&level)
}

/// `/(\d+)/` on the first parenthesized group, else leading digits, else 0.
fn numeric_api_level(value: &str) -> u32 {
    parenthesized_int(value).unwrap_or_else(|| leading_int(value))
}

/// `/(\d+)/` on the first parenthesized group, else the value unchanged.
fn extract_api_level(value: &str) -> String {
    match parenthesized_int(value) {
        Some(level) => level.to_string(),
        None => value.to_string(),
    }
}

/// The digits of the first `(...)` group, when it contains any.
fn parenthesized_int(value: &str) -> Option<u32> {
    let open = value.find('(')?;
    let rest = &value[open + 1..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then(|| digits.parse().unwrap_or(u32::MAX))
}

/// JavaScript `parseInt` semantics for the leading ASCII digits.
fn leading_int(value: &str) -> u32 {
    let digits: String = value.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap_or(0)
}

/// Read module-level compatibility tags once, while building the SDK model, so
/// package completion stays a pure query.
fn package_compatibility_index(
    view: &dyn InputView,
    roots: &[DeclarationRoot],
    packages: &BTreeMap<String, ModuleTarget>,
) -> (BTreeMap<String, PackageCompatibility>, bool) {
    let mut compatibility = BTreeMap::new();
    let mut complete = true;
    for (name, target) in packages {
        let path = target.path();
        if !is_api_module_path(path, roots) {
            continue;
        }
        let Some(text) = view.text(path) else {
            complete = false;
            continue;
        };
        let facts = package_compatibility(&text);
        if facts != PackageCompatibility::default() {
            compatibility.insert(name.clone(), facts);
        }
    }
    (compatibility, complete)
}

/// Whether `path` is a declaration directly under one SDK root's `api/` area.
fn is_api_module_path(path: &Path, roots: &[DeclarationRoot]) -> bool {
    roots.iter().rev().any(|root| {
        let Ok(relative) = path.strip_prefix(&root.path) else {
            return false;
        };
        let mut components = relative.components();
        components
            .next()
            .is_some_and(|area| area.as_os_str() == "api")
            && components.next().is_some()
            && components.next().is_none()
    })
}

/// The compatibility facts attached to this package's module-level public
/// declarations.
fn package_compatibility(text: &str) -> PackageCompatibility {
    let lexed = lex(text);
    let mut since = None;
    let mut saw_regular_version_block = false;
    let mut saw_form_version_block = false;
    let mut depth = 0usize;
    for (index, token) in lexed.tokens.iter().enumerate() {
        if depth == 0 && starts_public_module_declaration(text, &lexed.tokens, index) {
            for block in leading_doc_blocks(text, usize::from(token.range.start())) {
                if block
                    .lines()
                    .map(clean_annotation_line)
                    .any(|line| line == "@file" || line.starts_with("@file "))
                {
                    continue;
                }
                let mut block_since = None;
                let mut block_form = false;
                for line in block.lines() {
                    let line = clean_annotation_line(line);
                    if let Some(rest) = line.strip_prefix("@since")
                        && rest.chars().next().is_some_and(char::is_whitespace)
                    {
                        let level = leading_int(rest.trim_start());
                        block_since =
                            Some(block_since.map_or(level, |current: u32| current.min(level)));
                    } else if line == "@form" {
                        block_form = true;
                    }
                }
                if block_form {
                    saw_form_version_block = true;
                } else if let Some(level) = block_since {
                    saw_regular_version_block = true;
                    since = Some(since.map_or(level, |current: u32| current.min(level)));
                }
            }
        }
        match token.kind {
            TokenKind::LBrace => depth = depth.saturating_add(1),
            TokenKind::RBrace => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    let form_only = saw_form_version_block && !saw_regular_version_block;
    PackageCompatibility { since, form_only }
}

fn clean_annotation_line(line: &str) -> &str {
    line.trim_start().trim_start_matches('*').trim_start()
}

fn starts_public_module_declaration(text: &str, tokens: &[Token], index: usize) -> bool {
    let Some(token) = tokens.get(index) else {
        return false;
    };
    let spelling = text
        .get(usize::from(token.range.start())..usize::from(token.range.end()))
        .unwrap_or_default();
    match spelling {
        "declare" | "class" | "const" | "enum" | "function" | "interface" | "let" | "module"
        | "namespace" | "type" | "var" => true,
        "export" => tokens
            .get(index + 1)
            .and_then(|next| {
                text.get(usize::from(next.range.start())..usize::from(next.range.end()))
            })
            .is_some_and(|next| {
                matches!(
                    next,
                    "abstract"
                        | "async"
                        | "class"
                        | "const"
                        | "declare"
                        | "default"
                        | "enum"
                        | "function"
                        | "interface"
                        | "let"
                        | "namespace"
                        | "type"
                        | "var"
                )
            }),
        _ => false,
    }
}

/// The contiguous `/** … */` blocks immediately preceding `at`.
fn leading_doc_blocks(text: &str, at: usize) -> Vec<&str> {
    let mut cursor = at.min(text.len());
    let mut blocks = Vec::new();
    loop {
        let prefix = text[..cursor].trim_end();
        if !prefix.ends_with("*/") {
            break;
        }
        let Some(open) = prefix[..prefix.len() - 2].rfind("/**") else {
            break;
        };
        blocks.push(&prefix[open..]);
        if open == 0 {
            break;
        }
        cursor = open;
    }
    blocks.reverse();
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn package_compatibility_skips_leading_license_comments() {
        let facts = package_compatibility(
            "/**\n * Copyright (c) 2026 Example\n */\n\
             /**\n * @since 23\n */\n\
             declare namespace future {\n  const value: number;\n}\n",
        );
        assert_eq!(
            facts,
            PackageCompatibility {
                since: Some(23),
                form_only: false,
            }
        );
    }

    #[test]
    fn qualified_form_keeps_the_regular_package_version() {
        let facts = package_compatibility(
            "/**\n * @form [since 18]\n * @since 6\n */\n\
             declare namespace qualifiedForm {\n  const value: number;\n}\n",
        );
        assert_eq!(
            facts,
            PackageCompatibility {
                since: Some(6),
                form_only: false,
            }
        );
    }

    /// One `default/sdk-pkg.json` below `root` with the given metadata.
    fn sdk_root(api_version: &str, platform_version: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temporary SDK root");
        let default = dir.path().join("default");
        std::fs::create_dir_all(&default).expect("SDK default directory");
        std::fs::write(
            default.join(SDK_PKG_FILE),
            format!(
                "{{\"meta\":{{\"version\":\"1.0.0\"}},\"data\":\
                 {{\"apiVersion\":\"{api_version}\",\"platformVersion\":\"{platform_version}\"}}}}"
            ),
        )
        .expect("sdk-pkg.json");
        dir
    }

    #[test]
    fn package_compatibility_uses_attached_public_declaration_docs() {
        let facts = package_compatibility(
            "/**\n * @file Provides the module surface.\n * @since 26\n */\n\
             import type { Base } from './base';\n\
             /**\n * First public version.\n * @since 23\n */\n\
             export declare function api(value: Base): void;\n\
             /**\n * Backport.\n * @since 18\n */\n\
             export declare function api(value: string): void;\n\
             declare namespace internal {\n\
             /**\n * A member version must not decide package availability.\n * @since 6\n */\n\
             export declare function member(): void;\n\
             }\n",
        );
        assert_eq!(
            facts,
            PackageCompatibility {
                since: Some(18),
                form_only: false,
            }
        );
    }

    #[test]
    fn package_api_boundary_uses_the_earliest_attached_declaration() {
        let io = dual_tree_io("/sdk/default");
        let api = "/sdk/default/openharmony/ets/api";
        io.add_file(
            format!("{api}/@ohos.fileHeader.d.ts"),
            "/**\n * @file\n * @since 26\n */\n\
             export declare const fileHeader: number;\n\
             /**\n * @since 23\n */\n\
             export declare const publicApi: number;\n\
             /**\n * @since 18\n */\n\
             export declare const publicApi: string;\n",
        );
        io.add_file(
            format!("{api}/@ohos.api23.d.ts"),
            "/**\n * @since 23\n */\nexport declare const api23: number;\n",
        );
        io.add_file(
            format!("{api}/@ohos.mixedForm.d.ts"),
            "/**\n * @since 6\n */\nexport declare const regularV6: number;\n\
             /**\n * @since 10\n */\nexport declare const regularV10: number;\n\
             /**\n * Form-only extension.\n * @since 12\n * @form\n */\n\
             export declare const formV12: number;\n",
        );
        io.add_file(
            format!("{api}/@ohos.formOnly.d.ts"),
            "/**\n * @since 18\n * @form\n */\nexport declare const formOnly: number;\n",
        );
        let sdk = SdkModel::load(&io, PathBuf::from("/sdk"));

        assert!(
            sdk.package_is_available("@ohos.fileHeader", 22),
            "the earliest attached declaration is API 18; the @file version is ignored"
        );
        assert!(!sdk.package_is_available("@ohos.fileHeader", 17));
        assert!(
            !sdk.package_is_available("@ohos.api23", 22),
            "API 22 is below the declaration's start"
        );
        assert!(
            sdk.package_is_available("@ohos.api23", 23),
            "API 23 is the inclusive boundary"
        );
        assert!(
            sdk.package_is_available("@ohos.mixedForm", 6),
            "a later @form declaration does not make the whole package form-only"
        );
        assert!(
            !sdk.package_is_available("@ohos.formOnly", 22),
            "a package with no regular declaration edge remains unavailable"
        );
    }

    #[test]
    fn compiler_es_libraries_share_the_ambient_index_without_dom_leaks() {
        let io = dual_tree_io("/sdk/default");
        let lib = "/sdk/default/openharmony/ets/build-tools/ets-loader/node_modules/typescript/lib";
        let es = format!("{lib}/lib.es5.d.ts");
        io.add_file(&es, "interface Array<T> {}\ninterface Uint8Array {}\n");
        io.add_file(
            format!("{lib}/lib.es2015.collection.d.ts"),
            "interface Map<K,V> {}\n",
        );
        io.add_file(format!("{lib}/lib.dom.d.ts"), "interface HTMLElement {}\n");
        let loader_global =
            "/sdk/default/openharmony/ets/build-tools/ets-loader/declarations/global.d.ts";
        io.add_file(
            loader_global,
            "declare class console { static log(message: string): void; }\ndeclare function setTimeout(handler: Function): number;\n",
        );
        let model = SdkModel::load(&io, PathBuf::from("/sdk"));
        for name in ["Array", "Uint8Array", "Map", "console", "setTimeout"] {
            assert!(model.ambient_index().get(name).is_some(), "{name}");
        }
        assert!(model.ambient_index().get("HTMLElement").is_none());
        assert!(model.ambient_index().is_complete());
        assert!(
            model.is_ambient_declaration(Path::new(loader_global)),
            "the compiler's explicit ArkTS globals are ambient"
        );
        assert!(
            model.is_ambient_declaration(Path::new(&es)),
            "the compiler's ECMAScript libraries are ambient"
        );
        assert!(
            !model
                .packages()
                .iter()
                .any(|name| name.starts_with("lib.es"))
        );

        io.fail(&es, "unreadable standard declaration");
        let failed = SdkModel::load(&io, PathBuf::from("/sdk"));
        assert!(
            !failed.ambient_index().is_complete(),
            "no negative proof over unreadable libraries"
        );
        io.fail(lib, "unreadable standard directory");
        let failed = SdkModel::load(&io, PathBuf::from("/sdk"));
        assert!(!failed.ambient_index().is_complete());
        let fresh = dual_tree_io("/sdk/default");
        let reloaded = SdkModel::load(&fresh, PathBuf::from("/sdk"));
        assert!(
            reloaded.ambient_index().get("Array").is_none(),
            "a new SDK never retains old declarations"
        );
    }

    #[test]
    fn the_ide_compiler_libraries_precede_the_sdk_copy_when_both_are_installed() {
        let io = dual_tree_io("/ide/sdk/default");
        let sdk_lib =
            "/ide/sdk/default/openharmony/ets/build-tools/ets-loader/node_modules/typescript/lib";
        let ide_lib = "/ide/plugins/openharmony/ace-server/node_modules/typescript/lib";
        let sdk_object = format!("{sdk_lib}/lib.es5.d.ts");
        let ide_object = format!("{ide_lib}/lib.es5.d.ts");
        io.add_file(&sdk_object, "interface Object { sdk: true }\n");
        io.add_file(&ide_object, "interface Object { reference: true }\n");

        let model = SdkModel::load(&io, PathBuf::from("/ide/sdk"));
        let (path, _) = model
            .ambient_index()
            .get("Object")
            .expect("the standard Object declaration is indexed");
        assert_eq!(
            path,
            Path::new(&ide_object),
            "the reference server's compiler copy has path precedence"
        );
        let standard_files: Vec<_> = model
            .ambient_files()
            .iter()
            .filter(|path| path.starts_with(ide_lib) || path.starts_with(sdk_lib))
            .collect();
        assert!(!standard_files.is_empty());
        assert!(
            standard_files.iter().all(|path| path.starts_with(ide_lib)),
            "the fallback SDK copy is not a second declaration-merging site: \
             {standard_files:?}"
        );
    }

    #[test]
    fn compiler_es2020_reference_closure_excludes_later_libraries() {
        let lib = PathBuf::from(
            "/sdk/default/openharmony/ets/build-tools/ets-loader/node_modules/typescript/lib",
        );
        let mut inputs = crate::base_db::Inputs::new();
        let mut files = Vec::new();
        for (name, text) in [
            (
                "lib.es2020.d.ts",
                "/// <reference lib=\"es2019\" />\n\
                 /// <reference lib=\"es2020.promise\" />\n",
            ),
            ("lib.es2020.promise.d.ts", "interface Promise<T> {}\n"),
            ("lib.es2019.d.ts", "/// <reference lib=\"es2018\" />\n"),
            ("lib.es2018.d.ts", "/// <reference lib=\"es2015\" />\n"),
            ("lib.es2015.d.ts", "/// <reference lib=\"es5\" />\n"),
            ("lib.es5.d.ts", "interface Array<T> {}\n"),
            ("lib.es2021.d.ts", "interface Promise<T> {}\n"),
            ("lib.esnext.d.ts", "interface Promise<T> {}\n"),
            ("lib.dom.d.ts", "interface HTMLElement {}\n"),
        ] {
            let path = lib.join(name);
            inputs.set_file(&path, Arc::<str>::from(text), None, None);
            files.push(path);
        }
        inputs.set_dir(
            &lib,
            crate::base_db::DirListing::new(files, Vec::new(), Vec::new()),
        );
        let listing = crate::base_db::InputView::dir(&inputs, &lib).expect("the library directory");
        let mut unlistable = Vec::new();
        let selected = selected_compiler_library_files(&inputs, &listing, &mut unlistable);
        let names: Vec<_> = selected
            .iter()
            .filter_map(|path| path.file_name().and_then(|name| name.to_str()))
            .collect();
        assert_eq!(
            names,
            [
                "lib.es2015.d.ts",
                "lib.es2018.d.ts",
                "lib.es2019.d.ts",
                "lib.es2020.d.ts",
                "lib.es2020.promise.d.ts",
                "lib.es5.d.ts",
            ]
        );
        assert!(unlistable.is_empty());
    }

    #[test]
    fn compiler_owned_declaration_areas_are_part_of_the_reference_surface() {
        let io = dual_tree_io("/sdk/default");
        let internal = "/sdk/default/openharmony/ets/api/@internal/full/lifecycle.d.ts";
        let internal_alias = "/sdk/default/openharmony/ets/api/@internal/full/featureability.d.ts";
        let annotation = "/sdk/default/openharmony/ets/api/@ohos.annotation.d.ets";
        let loader =
            "/sdk/default/openharmony/ets/build-tools/ets-loader/declarations/featureability.d.ts";
        io.add_file(internal, "declare const lifecycleUse: Array<string>;\n");
        io.add_file(
            internal_alias,
            "declare const internalUse: Array<string>;\n",
        );
        io.add_file(
            annotation,
            "export @interface SuppressWarnings { rules: Array<string>; }\n",
        );
        io.add_file(loader, "declare const loaderUse: Array<string>;\n");
        let model = SdkModel::load(&io, PathBuf::from("/sdk"));
        assert_eq!(
            model.compiler_declaration_files(),
            &[
                PathBuf::from(internal_alias),
                PathBuf::from(internal),
                PathBuf::from(annotation),
                PathBuf::from(loader),
            ]
        );
    }

    #[test]
    fn a_truncated_compiler_library_directory_cannot_prove_name_absence() {
        use crate::base_db::{DirCursor, DirPage, InputError};
        #[derive(Debug)]
        struct TruncatedLibrary(crate::base_db::MemLoaderIo);
        impl LoaderIo for TruncatedLibrary {
            fn read_text(&self, file: &Path) -> Result<Arc<str>, InputError> {
                self.0.read_text(file)
            }
            fn read_dir_page(
                &self,
                dir: &Path,
                limit: usize,
                after: Option<&DirCursor>,
            ) -> Result<DirPage, InputError> {
                if dir.ends_with("build-tools/ets-loader/node_modules/typescript/lib") {
                    Ok(DirPage::complete(DirListing::new_truncated(
                        Vec::new(),
                        Vec::new(),
                        Vec::new(),
                    )))
                } else {
                    self.0.read_dir_page(dir, limit, after)
                }
            }
        }
        let io = TruncatedLibrary(dual_tree_io("/sdk/default"));
        let model = SdkModel::load(&io, PathBuf::from("/sdk"));
        assert!(!model.ambient_index().is_complete());
        assert!(!model.ambient_index().discovery().unlistable.is_empty());
    }

    #[test]
    fn compile_sdk_level_reproduces_the_reference_reduction() {
        // The installed HarmonyOS 26 layout: `apiVersion >= 26` keeps the
        // bare platform version, whose leading integer is the level.
        assert_eq!(compile_sdk_level(26, "26.0.0"), 26);
        // The classic layout: `platformVersion(apiVersion)`, reduced back to
        // the parenthesized API level.
        assert_eq!(compile_sdk_level(22, "6.0.2"), 22);
        assert_eq!(compile_sdk_level(12, "5.0.0"), 12);
        assert_eq!(compile_sdk_level(11, "5.0.0"), 11);
        assert_eq!(compile_sdk_level(9, "3.2.0"), 9);
        // Non-numeric metadata stays at the reference's `parseInt` fallback.
        assert_eq!(compile_sdk_level(0, ""), 0);
    }

    #[test]
    fn sdk_model_reads_the_highest_api_version_of_the_root() {
        let dir = tempfile::tempdir().expect("temporary SDK root");
        for (name, api, platform) in [
            ("HarmonyOS-5.0.0", "11", "5.0.0"),
            ("default", "26", "26.0.0"),
        ] {
            let sdk = dir.path().join(name);
            std::fs::create_dir_all(&sdk).expect("SDK directory");
            std::fs::write(
                sdk.join(SDK_PKG_FILE),
                format!(
                    "{{\"data\":{{\"apiVersion\":\"{api}\",\"platformVersion\":\"{platform}\"}}}}"
                ),
            )
            .expect("sdk-pkg.json");
        }
        let model = SdkModel::new(dir.path().to_path_buf());
        assert_eq!(model.compile_sdk_level(), Some(26));
    }

    /// The installed DevEco layout below `root`: `default/openharmony/ets/...`
    /// with the metadata at `default/sdk-pkg.json`. The same tree is the
    /// platform directory (`default`) and the SDK root (its parent).
    fn installed_platform_dir(api: &str, platform: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temporary SDK root");
        let base = dir.path().join("default/openharmony/ets");
        std::fs::create_dir_all(base.join("api")).expect("api directory");
        std::fs::write(base.join("api/@ohos.example.d.ts"), "").expect("declaration");
        std::fs::write(
            dir.path().join("default").join(SDK_PKG_FILE),
            format!("{{\"data\":{{\"apiVersion\":\"{api}\",\"platformVersion\":\"{platform}\"}}}}"),
        )
        .expect("sdk-pkg.json");
        dir
    }

    #[test]
    fn both_installed_root_shapes_read_the_same_declarations_and_level() {
        // `…/sdk` and `…/sdk/default` are the same installation: the root that
        // holds the platform directory must resolve exactly what the platform
        // directory resolves.
        let dir = installed_platform_dir("26", "26.0.0");
        let platform = SdkModel::new(dir.path().join("default"));
        let root = SdkModel::new(dir.path().to_path_buf());

        assert_eq!(platform.packages(), vec!["@ohos.example"]);
        assert_eq!(root.packages(), vec!["@ohos.example"]);
        assert_eq!(platform.compile_sdk_level(), Some(26));
        assert_eq!(root.compile_sdk_level(), Some(26));
        assert!(platform.is_available() && root.is_available());
    }

    /// The SDK scan observes the same predicate the project walk does, and an
    /// uncancelled predicate is the plain scan.
    ///
    /// The counter places the stop at the **second** checkpoint (the root
    /// listing was already read; the declaration-root search just finished), so
    /// the test exercises a mid-scan stop rather than the entry check. The
    /// uncancelled path compares every indexed fact the caller can read, which
    /// is what "the token is an interruption channel, not a second analysis"
    /// means for this scan.
    #[test]
    fn an_uncancelled_sdk_scan_is_the_plain_scan_and_a_cancelled_one_stops() {
        let dir = installed_platform_dir("26", "26.0.0");
        let path = dir.path().to_path_buf();

        let calls = std::sync::atomic::AtomicUsize::new(0);
        let stopped = SdkModel::load_with_cancellation(&FsLoaderIo, path.clone(), &|| {
            calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1 >= 2
        });
        assert!(
            stopped.is_none(),
            "the predicate's second read stopped the scan: a partial SDK is never returned"
        );

        let plain = SdkModel::new(path.clone());
        let tokened = SdkModel::load_with_cancellation(&FsLoaderIo, path, &|| false)
            .expect("an uncancelled predicate completes the scan");
        assert_eq!(tokened.root, plain.root);
        assert_eq!(tokened.identity(), plain.identity());
        assert_eq!(tokened.packages(), plain.packages());
        assert_eq!(tokened.compile_sdk_level(), plain.compile_sdk_level());
        assert_eq!(tokened.is_available(), plain.is_available());
    }

    #[test]
    fn the_direct_subroot_wins_and_a_third_level_is_not_read() {
        let dir = tempfile::tempdir().expect("temporary SDK root");
        for (base, name) in [("", "direct"), ("default", "child"), ("a/b", "deep")] {
            let prefix = if base.is_empty() {
                String::new()
            } else {
                format!("{base}/")
            };
            let api = dir.path().join(format!("{prefix}openharmony/ets/api"));
            std::fs::create_dir_all(&api).expect("api directory");
            std::fs::write(api.join(format!("@ohos.{name}.d.ts")), "").expect("declaration");
        }
        let model = SdkModel::new(dir.path().to_path_buf());
        assert_eq!(
            model.packages(),
            vec!["@ohos.direct"],
            "the direct shape wins, and a third level is never read"
        );

        // With the direct shape absent, the children are searched in name
        // order: `a` (and not `default`) provides the subroot.
        let child = tempfile::tempdir().expect("temporary SDK root");
        for base in ["default", "a"] {
            let api = child.path().join(format!("{base}/openharmony/ets/api"));
            std::fs::create_dir_all(&api).expect("api directory");
            std::fs::write(api.join(format!("@ohos.{base}.d.ts")), "").expect("declaration");
        }
        let model = SdkModel::new(child.path().to_path_buf());
        assert_eq!(model.packages(), vec!["@ohos.a"]);
    }

    #[test]
    fn availability_means_packages_were_indexed() {
        let empty = tempfile::tempdir().expect("temporary SDK root");
        let model = SdkModel::new(empty.path().to_path_buf());
        assert!(
            !model.is_available(),
            "a directory declaring nothing is not available"
        );
        assert!(model.root_is_dir(), "but it is a directory");
        assert!(model.packages().is_empty());
        assert!(
            !model.identity().is_empty(),
            "identity stays a cache key: the root's name plus the package digest"
        );

        let missing = SdkModel::new(empty.path().join("no-sdk"));
        assert!(!missing.is_available());
        assert!(!missing.root_is_dir());
        assert_eq!(missing.identity(), "");
        assert!(!SdkModel::empty().is_available());
        assert!(!SdkModel::empty().root_is_dir());

        let dir = installed_platform_dir("26", "26.0.0");
        assert!(SdkModel::new(dir.path().join("default")).root_is_dir());
    }

    #[test]
    fn metadata_is_read_from_the_root_or_one_child_directory() {
        // `<root>/sdk-pkg.json`: the platform-directory shape.
        let platform = tempfile::tempdir().expect("temporary SDK root");
        std::fs::write(
            platform.path().join(SDK_PKG_FILE),
            "{\"data\":{\"apiVersion\":\"26\",\"platformVersion\":\"26.0.0\"}}",
        )
        .expect("sdk-pkg.json");
        assert_eq!(
            SdkModel::new(platform.path().to_path_buf()).compile_sdk_level(),
            Some(26)
        );

        // `<root>/default/sdk-pkg.json`: the SDK-root shape. The root's own
        // file wins a tie, and a grandchild's metadata is not read at all.
        let nested = tempfile::tempdir().expect("temporary SDK root");
        for (rel, api, version) in [
            ("default/sdk-pkg.json", "12", "5.0.0"),
            ("a/b/sdk-pkg.json", "26", "26.0.0"),
        ] {
            let path = nested.path().join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("metadata directory");
            std::fs::write(
                &path,
                format!(
                    "{{\"data\":{{\"apiVersion\":\"{api}\",\"platformVersion\":\"{version}\"}}}}"
                ),
            )
            .expect("sdk-pkg.json");
        }
        assert_eq!(
            SdkModel::new(nested.path().to_path_buf()).compile_sdk_level(),
            Some(12),
            "the deepest entry read is one child level down"
        );
    }

    #[test]
    fn a_missing_or_metadata_free_root_has_no_compile_sdk_level() {
        assert_eq!(SdkModel::empty().compile_sdk_level(), None);
        assert_eq!(
            SdkModel::new(PathBuf::from("/nonexistent/sdk")).compile_sdk_level(),
            None
        );
        let dir = tempfile::tempdir().expect("temporary SDK root");
        std::fs::create_dir_all(dir.path().join("default")).expect("SDK directory");
        assert_eq!(
            SdkModel::new(dir.path().to_path_buf()).compile_sdk_level(),
            None
        );
    }

    #[test]
    fn a_memory_provider_builds_the_same_model_as_the_filesystem() {
        // The SDK tree is an input: building it through a recording provider
        // must produce the same packages, identity and API level as reading a
        // real directory, and must report exactly what it read.
        let io = crate::base_db::MemLoaderIo::new();
        io.add_file(
            "/sdk/default/sdk-pkg.json",
            "{\"data\":{\"apiVersion\":\"12\",\"platformVersion\":\"5.0.0\"}}",
        )
        .add_file("/sdk/openharmony/ets/api/@ohos.ability.d.ts", "")
        .add_file("/sdk/openharmony/ets/kits/@kit.AbilityKit.d.ts", "");

        let model = SdkModel::load(&io, PathBuf::from("/sdk"));
        assert_eq!(model.packages(), vec!["@kit.AbilityKit", "@ohos.ability"]);
        assert_eq!(model.compile_sdk_level(), Some(12));
        assert_eq!(
            model.identity(),
            SdkModel::load(&io, PathBuf::from("/sdk")).identity()
        );
        assert!(
            io.text_reads()
                .contains(&PathBuf::from("/sdk/default/sdk-pkg.json")),
            "the metadata read went through the seam: {:?}",
            io.text_reads()
        );
        assert!(
            io.dir_reads()
                .contains(&PathBuf::from("/sdk/openharmony/ets/api")),
            "the declaration listing went through the seam: {:?}",
            io.dir_reads()
        );
    }

    #[test]
    fn malformed_metadata_is_ignored() {
        let dir = tempfile::tempdir().expect("temporary SDK root");
        let default = dir.path().join("default");
        std::fs::create_dir_all(&default).expect("SDK directory");
        std::fs::write(default.join(SDK_PKG_FILE), "{ not json").expect("sdk-pkg.json");
        assert_eq!(
            SdkModel::new(dir.path().to_path_buf()).compile_sdk_level(),
            None
        );

        // A numeric `apiVersion` is accepted like the reference's parseInt.
        let numeric = sdk_root("12", "5.0.0");
        assert_eq!(
            SdkModel::new(numeric.path().to_path_buf()).compile_sdk_level(),
            Some(12)
        );
    }

    // ------------------------------------------- multiple declaration roots

    /// The installed dual-tree platform below `base`: OpenHarmony's and HMS's
    /// declaration trees, each with a package only it declares, plus one name
    /// both declare.
    fn dual_tree_io(base: &str) -> crate::base_db::MemLoaderIo {
        let io = crate::base_db::MemLoaderIo::new();
        io.add_file(
            format!("{base}/openharmony/ets/api/@ohos.ability.d.ts"),
            "export declare const ability: number;\n",
        )
        .add_file(
            format!("{base}/openharmony/ets/kits/@kit.AbilityKit.d.ts"),
            "export { ability } from '@ohos.ability';\n",
        )
        .add_file(
            format!("{base}/openharmony/ets/component/text.d.ts"),
            "declare const Text: number;\n",
        )
        .add_file(
            format!("{base}/openharmony/ets/kits/@kit.SharedKit.d.ts"),
            "export declare const openHarmonySide: number;\n",
        )
        .add_file(
            format!("{base}/hms/ets/api/@hms.hds.hdsBaseComponent.d.ets"),
            "export declare enum ScrollEffectType { COMMON_BLUR }\n",
        )
        .add_file(
            format!("{base}/hms/ets/kits/@kit.UIDesignKit.d.ts"),
            "export { ScrollEffectType } from '@hms.hds.hdsBaseComponent';\n",
        )
        .add_file(
            format!("{base}/hms/ets/kits/@kit.SharedKit.d.ts"),
            "export declare const hmsSide: number;\n",
        )
        .add_file(
            format!("{base}/hms/ets/component/hds.d.ts"),
            "declare const HdsNavigation: number;\n",
        )
        .add_file(
            format!("{base}/openharmony/ets/api/global/resource.d.ts"),
            "declare interface Resource { id: number; }\n",
        )
        .add_file(
            format!("{base}/hms/ets/api/global/hms_global.d.ts"),
            "declare interface HmsResource { id: number; }\n",
        );
        io
    }

    #[test]
    fn a_platform_with_two_trees_is_modelled_as_one_sdk() {
        let io = dual_tree_io("/sdk/default");
        let model = SdkModel::load(&io, PathBuf::from("/sdk"));

        assert_eq!(
            model.declaration_roots(),
            vec![
                Path::new("/sdk/default/openharmony/ets"),
                Path::new("/sdk/default/hms/ets"),
            ],
            "both trees of the platform are declaration roots, OpenHarmony first"
        );
        assert_eq!(
            model.declaration_subroot(),
            Some(Path::new("/sdk/default/openharmony/ets")),
            "the primary root keeps the historical single-root contract"
        );
        assert_eq!(
            model.packages(),
            vec![
                "@hms.hds.hdsBaseComponent",
                "@kit.AbilityKit",
                "@kit.SharedKit",
                "@kit.UIDesignKit",
                "@ohos.ability",
                "hds",
                "text",
            ],
            "each tree's packages enter the one merged index"
        );
        assert!(model.incomplete_roots().is_empty());
        assert!(model.is_available());

        // The HMS tree's packages resolve to HMS files, and both trees answer
        // the same area vocabulary.
        assert_eq!(
            model.resolve_package("@kit.UIDesignKit"),
            Some(&PathBuf::from(
                "/sdk/default/hms/ets/kits/@kit.UIDesignKit.d.ts"
            ))
        );
        assert_eq!(
            model.area_of(Path::new("/sdk/default/hms/ets/kits/@kit.UIDesignKit.d.ts")),
            SdkArea::Kits
        );
        assert_eq!(
            model.area_of(Path::new(
                "/sdk/default/hms/ets/api/@hms.hds.hdsBaseComponent.d.ets"
            )),
            SdkArea::Api
        );
        assert_eq!(
            model.area_of(Path::new(
                "/sdk/default/openharmony/ets/kits/@kit.AbilityKit.d.ts"
            )),
            SdkArea::Kits
        );

        // Ownership covers both trees, and only them.
        assert!(model.owns_declaration_file(Path::new(
            "/sdk/default/hms/ets/api/@hms.hds.hdsBaseComponent.d.ets"
        )));
        assert!(model.owns_declaration_file(Path::new(
            "/sdk/default/openharmony/ets/api/@ohos.ability.d.ts"
        )));
        assert!(!model.owns_declaration_path(Path::new("/sdk/default/hms")));
        assert!(!model.owns_declaration_file(Path::new("/sdk/default/hms/ets/NOTICE.txt")));

        // Both trees' ambient areas are recorded and indexed.
        assert_eq!(
            model.ambient_files(),
            &[
                PathBuf::from("/sdk/default/hms/ets/api/global/hms_global.d.ts"),
                PathBuf::from("/sdk/default/hms/ets/component/hds.d.ts"),
                PathBuf::from("/sdk/default/openharmony/ets/api/global/resource.d.ts"),
                PathBuf::from("/sdk/default/openharmony/ets/component/text.d.ts"),
            ],
            "every root's ambient areas are recorded, sorted across both trees"
        );
        assert!(model.ambient_index().get("HdsNavigation").is_some());
        assert!(model.ambient_index().get("Text").is_some());
        assert!(
            model.is_ambient_declaration(Path::new("/sdk/default/hms/ets/component/hds.d.ts")),
            "an HMS ambient global is ambient by the same rule"
        );
        assert!(
            !model
                .is_ambient_declaration(Path::new("/sdk/default/hms/ets/component/nested/x.d.ts")),
            "the areas are still read exactly one level deep"
        );
    }

    /// Ownership is **wider** than ambientness, and that difference is a fact
    /// callers must choose between.
    ///
    /// [`is_ambient_declaration`](SdkModel::is_ambient_declaration) describes the
    /// three ambient/global areas only — the root's top level, `component/**`
    /// and `api/global/**` — and answers `false` for the `api/**` module tree
    /// (`@ohos.*`/`@hms.*`) and the `kits/**` barrels even though the SDK
    /// declares those files too. Ownership
    /// ([`owns_declaration_file`](SdkModel::owns_declaration_file)) is the
    /// predicate that answers "the SDK declares this" for every area, and only
    /// for the SDK's own trees; a project file answers `false` for both. The
    /// analysis layer's project-vs-SDK fact therefore reads ownership: asking
    /// ambientness read an SDK module class as a project declaration.
    #[test]
    fn sdk_ownership_is_wider_than_the_ambient_areas() {
        let io = crate::base_db::MemLoaderIo::new();
        io.add_file(
            "/sdk/default/openharmony/ets/index.d.ts",
            "declare const moduleGlobal: number;\n",
        )
        .add_file(
            "/sdk/default/openharmony/ets/component/text.d.ts",
            "declare const Text: number;\n",
        )
        .add_file(
            "/sdk/default/openharmony/ets/api/global/resource.d.ts",
            "declare interface Resource { id: number; }\n",
        )
        .add_file(
            "/sdk/default/openharmony/ets/api/@ohos.util.d.ts",
            "export declare class TextDecoder { constructor(a: string); }\n",
        )
        .add_file(
            "/sdk/default/openharmony/ets/kits/@kit.ArkTS.d.ts",
            "export { TextDecoder } from '@ohos.util';\n",
        )
        .add_file(
            "/project/entry/src/main/ets/Index.ets",
            "export class Project { }\n",
        );
        let model = SdkModel::load(&io, PathBuf::from("/sdk"));

        // Every area of the SDK's tree is owned, in both the ambient pair and
        // the module pair.
        let owned = [
            "/sdk/default/openharmony/ets/index.d.ts",
            "/sdk/default/openharmony/ets/component/text.d.ts",
            "/sdk/default/openharmony/ets/api/global/resource.d.ts",
            "/sdk/default/openharmony/ets/api/@ohos.util.d.ts",
            "/sdk/default/openharmony/ets/kits/@kit.ArkTS.d.ts",
        ];
        for path in owned {
            assert!(
                model.owns_declaration_file(Path::new(path)),
                "{path} is the SDK's declaration"
            );
        }

        // Only the three ambient areas are ambient; the module pair is not,
        // which is exactly what made the ambient predicate the wrong question.
        for path in [
            "/sdk/default/openharmony/ets/index.d.ts",
            "/sdk/default/openharmony/ets/component/text.d.ts",
            "/sdk/default/openharmony/ets/api/global/resource.d.ts",
        ] {
            assert!(
                model.is_ambient_declaration(Path::new(path)),
                "{path} is an ambient global"
            );
        }
        assert_eq!(
            model.area_of(Path::new(
                "/sdk/default/openharmony/ets/api/@ohos.util.d.ts"
            )),
            SdkArea::Api
        );
        assert_eq!(
            model.area_of(Path::new(
                "/sdk/default/openharmony/ets/kits/@kit.ArkTS.d.ts"
            )),
            SdkArea::Kits
        );
        for path in [
            "/sdk/default/openharmony/ets/api/@ohos.util.d.ts",
            "/sdk/default/openharmony/ets/kits/@kit.ArkTS.d.ts",
        ] {
            assert!(
                !model.is_ambient_declaration(Path::new(path)),
                "{path}: the SDK declares it, but it is a module, not an ambient global"
            );
        }

        // And the other direction: a project file, and the root directory
        // itself, are not the SDK's declarations.
        assert!(!model.owns_declaration_file(Path::new("/project/entry/src/main/ets/Index.ets")));
        assert_eq!(
            model.area_of(Path::new("/project/entry/src/main/ets/Index.ets")),
            SdkArea::Other,
            "outside every declaration root"
        );
        assert!(!model.owns_declaration_path(Path::new("/sdk/default/openharmony/ets")));
    }

    /// The two spellings of one platform directory model the same packages and
    /// the same digest, and the identity follows the merged package set.
    #[test]
    fn the_two_presentations_of_one_platform_agree() {
        let io = dual_tree_io("/sdk/default");
        let root = SdkModel::load(&io, PathBuf::from("/sdk"));
        let platform = SdkModel::load(&io, PathBuf::from("/sdk/default"));
        assert_eq!(root.packages(), platform.packages());
        assert_eq!(root.declaration_roots(), platform.declaration_roots());
        assert_eq!(
            root.identity().split(':').next_back(),
            platform.identity().split(':').next_back(),
            "the identity digest covers the merged package set"
        );

        // Dropping the HMS tree changes the digest: a reload that removed it is
        // not allowed to reuse the dual-root cache identity.
        let single = crate::base_db::MemLoaderIo::new();
        single.add_file(
            "/sdk/default/openharmony/ets/api/@ohos.ability.d.ts",
            "export declare const ability: number;\n",
        );
        let single = SdkModel::load(&single, PathBuf::from("/sdk"));
        assert_ne!(single.identity(), root.identity());
        assert_eq!(
            single.declaration_roots(),
            vec![Path::new("/sdk/default/openharmony/ets")]
        );
    }

    /// The fixed tree order decides a same-named package, whatever order the
    /// store hands its entries back in. The reversed fixture registers the same
    /// surface in the opposite order — HMS first, OpenHarmony last — which is
    /// the one thing a directory enumeration can vary.
    #[test]
    fn a_shared_package_name_selects_by_the_fixed_tree_order() {
        let shared = "/sdk/default/openharmony/ets/kits/@kit.SharedKit.d.ts";
        let forward = dual_tree_io("/sdk/default");
        let reversed = crate::base_db::MemLoaderIo::new();
        for (path, text) in [
            (
                "/sdk/default/hms/ets/api/@hms.hds.hdsBaseComponent.d.ets",
                "export declare enum ScrollEffectType { COMMON_BLUR }\n",
            ),
            (
                "/sdk/default/hms/ets/kits/@kit.UIDesignKit.d.ts",
                "export { ScrollEffectType } from '@hms.hds.hdsBaseComponent';\n",
            ),
            (
                "/sdk/default/hms/ets/kits/@kit.SharedKit.d.ts",
                "export declare const hmsSide: number;\n",
            ),
            (
                "/sdk/default/hms/ets/component/hds.d.ts",
                "declare const HdsNavigation: number;\n",
            ),
            (
                "/sdk/default/openharmony/ets/api/@ohos.ability.d.ts",
                "export declare const ability: number;\n",
            ),
            (
                "/sdk/default/openharmony/ets/kits/@kit.AbilityKit.d.ts",
                "export { ability } from '@ohos.ability';\n",
            ),
            (
                "/sdk/default/openharmony/ets/kits/@kit.SharedKit.d.ts",
                "export declare const openHarmonySide: number;\n",
            ),
            (
                "/sdk/default/openharmony/ets/component/text.d.ts",
                "declare const Text: number;\n",
            ),
        ] {
            reversed.add_file(path, text);
        }

        for io in [&forward, &reversed] {
            let model = SdkModel::load(io, PathBuf::from("/sdk"));
            assert_eq!(
                model.resolve_package("@kit.SharedKit"),
                Some(&PathBuf::from(shared)),
                "the OpenHarmony tree owns the shared name"
            );
        }
        assert_eq!(
            SdkModel::load(&forward, PathBuf::from("/sdk")).identity(),
            SdkModel::load(&reversed, PathBuf::from("/sdk")).identity(),
            "the identity is a function of the package set, not of the store's order"
        );
    }

    /// A declaration root that exists but cannot be listed is *unknown* surface:
    /// it is recorded, reported, and never silently treated as empty or as
    /// absent.
    #[test]
    fn an_unreadable_declaration_root_is_reported_not_guessed() {
        let io = dual_tree_io("/sdk/default");
        io.fail("/sdk/default/hms/ets", "injected");
        let model = SdkModel::load(&io, PathBuf::from("/sdk"));

        assert_eq!(
            model.declaration_roots(),
            vec![
                Path::new("/sdk/default/openharmony/ets"),
                Path::new("/sdk/default/hms/ets"),
            ],
            "the unreadable root is still a root"
        );
        assert_eq!(
            model.incomplete_roots(),
            vec![Path::new("/sdk/default/hms/ets")],
            "and it is reported as unknown surface"
        );
        assert_eq!(
            model.packages(),
            vec!["@kit.AbilityKit", "@kit.SharedKit", "@ohos.ability", "text"],
            "the readable tree still answers; no HMS package is fabricated"
        );
        assert_eq!(model.resolve_package("@kit.UIDesignKit"), None);
        assert!(
            !model.ambient_index().is_complete(),
            "an unreadable area makes the ambient surface honestly incomplete"
        );
        assert!(model.ambient_index().get("Text").is_some());

        // The same tree, readable, is complete and answers the HMS packages.
        let readable = dual_tree_io("/sdk/default");
        let readable = SdkModel::load(&readable, PathBuf::from("/sdk"));
        assert!(readable.incomplete_roots().is_empty());
        assert!(readable.ambient_index().is_complete());
        assert!(readable.resolve_package("@kit.UIDesignKit").is_some());
    }

    /// A base whose OpenHarmony candidate is unreadable still prefers a readable
    /// later candidate, which is the historical "first readable shape wins"
    /// contract — the unreadable probe must not silently become the root.
    #[test]
    fn an_unreadable_candidate_does_not_shadow_a_readable_later_shape() {
        let io = crate::base_db::MemLoaderIo::new();
        io.add_file("/sdk/ets/api/@ohos.direct.d.ts", "")
            .add_dir("/sdk/openharmony/ets")
            .fail("/sdk/openharmony/ets", "injected");
        let model = SdkModel::load(&io, PathBuf::from("/sdk"));
        assert_eq!(
            model.declaration_roots(),
            vec![Path::new("/sdk/ets")],
            "the readable legacy shape wins over the unreadable modern one"
        );
        assert_eq!(model.packages(), vec!["@ohos.direct"]);
        assert!(model.incomplete_roots().is_empty());
    }

    /// The pinned SDK's device metadata: `api/device-define/<device>.json` is a
    /// `{SysCaps: [...]}` document, and the same areas also hold arrays that are
    /// not device maps (`api-white-list.json`, `kit-version.json`).
    #[test]
    fn device_capabilities_come_from_the_sdk_files_and_skip_non_device_documents() {
        let io = dual_tree_io("/sdk/default");
        io.add_file(
            "/sdk/default/openharmony/ets/api/device-define/default.json",
            "{\"SysCaps\":[\"SystemCapability.Example.Core\"]}",
        )
        .add_file(
            "/sdk/default/openharmony/ets/api/device-define/tablet.json",
            "{\"SysCaps\":[\"SystemCapability.Example.Core\"]}",
        )
        .add_file(
            "/sdk/default/hms/ets/api/device-define/tablet.json",
            "{\"SysCaps\":[\"SystemCapability.Example.Core\",\"SystemCapability.Example.Extra\"]}",
        )
        .add_file(
            "/sdk/default/hms/ets/api/device-define/phone.json",
            "{\"SysCaps\":[\"SystemCapability.Example.Core\"]}",
        )
        .add_file(
            "/sdk/default/hms/ets/api/device-define/api-white-list.json",
            "[]",
        )
        .add_file(
            "/sdk/default/hms/ets/api/device-define/kit-version.json",
            "[]",
        );
        let model = SdkModel::load(&io, PathBuf::from("/sdk"));
        let map = model.device_capabilities();
        assert!(map.has_device_area());
        assert!(map.is_complete());
        assert_eq!(
            map.names().collect::<Vec<_>>(),
            vec!["default", "phone", "tablet"],
            "the device set is exactly what the SDK declares, never a hard-coded list"
        );
        assert_eq!(map.skipped(), 2, "the non-device documents are counted");
        let DeviceLookup::Known(tablet) = map.lookup("tablet") else {
            panic!("the SDK declares the tablet device");
        };
        assert_eq!(
            tablet
                .syscaps()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![
                "SystemCapability.Example.Core",
                "SystemCapability.Example.Extra"
            ],
            "both trees' declarations for one device name are merged"
        );
        assert_eq!(tablet.sources().len(), 2);
        let DeviceLookup::Known(reference) = map.reference_lookup("tablet") else {
            panic!("the OpenHarmony tree declares the tablet device");
        };
        assert_eq!(
            reference
                .syscaps()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["SystemCapability.Example.Core"],
            "the reference map excludes the HMS-only capability"
        );
        assert_eq!(map.lookup("car"), DeviceLookup::Undeclared);
        assert!(map.generation().starts_with("device-define:"));
    }

    #[test]
    fn a_malformed_device_file_makes_the_mapping_incomplete() {
        let io = dual_tree_io("/sdk/default");
        io.add_file(
            "/sdk/default/openharmony/ets/api/device-define/default.json",
            "{ this is not json",
        )
        .add_file(
            "/sdk/default/openharmony/ets/api/device-define/tablet.json",
            "{\"SysCaps\":[1, 2]}",
        );
        let model = SdkModel::load(&io, PathBuf::from("/sdk"));
        let map = model.device_capabilities();
        assert!(!map.is_complete());
        assert_eq!(
            map.unreadable().len(),
            2,
            "corrupt JSON and a corrupt capability list are both reported"
        );
        assert!(
            map.lookup("default") == DeviceLookup::Undeclared,
            "an unreadable device file never becomes a known empty capability set"
        );
        assert!(
            map.lookup("tablet") == DeviceLookup::Undeclared,
            "a corrupt capability list does not declare a device either"
        );
        // An unreadable file is still part of the generation: a later readable
        // generation must not be mistaken for this one.
        let clean = dual_tree_io("/sdk/default");
        clean.add_file(
            "/sdk/default/openharmony/ets/api/device-define/default.json",
            "{\"SysCaps\":[\"SystemCapability.Example.Core\"]}",
        );
        let readable = SdkModel::load(&clean, PathBuf::from("/sdk"));
        assert_ne!(
            map.generation(),
            readable.device_capabilities().generation()
        );
    }

    #[test]
    fn an_oversized_device_file_is_not_parsed_and_declares_nothing() {
        // The pinned `hms` tree ships a 7.4 MB `api-white-list.json` beside its
        // device maps; the bound keeps the SDK scan from parsing documents that
        // are not device maps, and an oversized file never becomes a capability
        // set.
        let oversized_text = format!(
            "{{\"SysCaps\":[\"{}\"]}}",
            "x".repeat(MAX_DEVICE_DEFINE_BYTES)
        );
        let io = dual_tree_io("/sdk/default");
        io.add_file(
            "/sdk/default/openharmony/ets/api/device-define/default.json",
            oversized_text,
        );
        let model = SdkModel::load(&io, PathBuf::from("/sdk"));
        let map = model.device_capabilities();
        assert!(map.has_device_area());
        assert!(
            !map.is_complete(),
            "an oversized file is unread content, so it cannot be a complete mapping"
        );
        assert_eq!(map.oversized().len(), 1);
        assert!(map.unreadable().is_empty());
        assert_eq!(map.lookup("default"), DeviceLookup::Undeclared);
        assert_eq!(
            map.names().collect::<Vec<_>>(),
            Vec::<&str>::new(),
            "an unparsed file declares no device"
        );
        // The oversized file still distinguishes this generation from a tree
        // that never had it.
        let absent = SdkModel::load(&dual_tree_io("/sdk/default"), PathBuf::from("/sdk"));
        assert_ne!(map.generation(), absent.device_capabilities().generation());
    }

    #[test]
    fn a_partially_read_device_is_incomplete_not_known() {
        // One root's file for `tablet` is readable and one is corrupt: the
        // capability set is only the readable half, so the device is
        // `Incomplete` and a missing capability must stay unknown.
        let io = dual_tree_io("/sdk/default");
        io.add_file(
            "/sdk/default/openharmony/ets/api/device-define/tablet.json",
            "{\"SysCaps\":[\"SystemCapability.Example.Core\"]}",
        )
        .add_file(
            "/sdk/default/hms/ets/api/device-define/tablet.json",
            "{ this is not json",
        );
        let model = SdkModel::load(&io, PathBuf::from("/sdk"));
        let map = model.device_capabilities();
        assert!(!map.is_complete());
        let DeviceLookup::Incomplete(tablet) = map.lookup("tablet") else {
            panic!("a device with an unread file is not a complete `Known` set");
        };
        assert!(!tablet.is_complete());
        assert_eq!(
            tablet
                .syscaps()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec!["SystemCapability.Example.Core"],
            "the readable half is still reported as a fact"
        );
        assert_eq!(tablet.sources().len(), 1);
        assert_eq!(map.unreadable().len(), 1);
        // The incomplete device distinguishes this generation from a tree
        // whose two files were both readable.
        let clean = dual_tree_io("/sdk/default");
        clean
            .add_file(
                "/sdk/default/openharmony/ets/api/device-define/tablet.json",
                "{\"SysCaps\":[\"SystemCapability.Example.Core\"]}",
            )
            .add_file(
                "/sdk/default/hms/ets/api/device-define/tablet.json",
                "{\"SysCaps\":[\"SystemCapability.Example.Extra\"]}",
            );
        let readable = SdkModel::load(&clean, PathBuf::from("/sdk"));
        assert!(
            readable.device_capabilities().is_complete(),
            "both files were read"
        );
        assert_ne!(
            map.generation(),
            readable.device_capabilities().generation()
        );
    }

    #[test]
    fn the_device_generation_follows_the_content() {
        let build = |capability: &str| {
            let io = dual_tree_io("/sdk/default");
            io.add_file(
                "/sdk/default/openharmony/ets/api/device-define/default.json",
                format!("{{\"SysCaps\":[\"{capability}\"]}}"),
            );
            SdkModel::load(&io, PathBuf::from("/sdk"))
        };
        let core = build("SystemCapability.Example.Core");
        let same = build("SystemCapability.Example.Core");
        let extra = build("SystemCapability.Example.Extra");
        assert_eq!(
            core.device_capabilities().generation(),
            same.device_capabilities().generation(),
            "identical content is one generation"
        );
        assert_ne!(
            core.device_capabilities().generation(),
            extra.device_capabilities().generation(),
            "changed capability content is a new generation"
        );
        let absent = SdkModel::load(&dual_tree_io("/sdk/default"), PathBuf::from("/sdk"));
        assert!(!absent.device_capabilities().has_device_area());
        assert_eq!(
            absent.device_capabilities().lookup("default"),
            DeviceLookup::NoMapping
        );
        assert_ne!(
            absent.device_capabilities().generation(),
            core.device_capabilities().generation()
        );
    }

    #[test]
    fn the_device_generation_includes_the_reference_tree_when_the_union_is_unchanged() {
        let build = |openharmony: &str, hms: &str| {
            let io = dual_tree_io("/sdk/default");
            io.add_file(
                "/sdk/default/openharmony/ets/api/device-define/phone.json",
                format!("{{\"SysCaps\":[\"{openharmony}\"]}}"),
            )
            .add_file(
                "/sdk/default/hms/ets/api/device-define/phone.json",
                format!("{{\"SysCaps\":[\"{hms}\"]}}"),
            );
            SdkModel::load(&io, PathBuf::from("/sdk"))
        };
        let first = build(
            "SystemCapability.Example.Core",
            "SystemCapability.Example.Extra",
        );
        let second = build(
            "SystemCapability.Example.Extra",
            "SystemCapability.Example.Core",
        );
        let first_map = first.device_capabilities();
        let second_map = second.device_capabilities();
        let DeviceLookup::Known(first_phone) = first_map.lookup("phone") else {
            panic!("the first model declares phone");
        };
        let DeviceLookup::Known(second_phone) = second_map.lookup("phone") else {
            panic!("the second model declares phone");
        };
        assert_eq!(
            first_phone.syscaps(),
            second_phone.syscaps(),
            "the merged device view is byte-for-byte equivalent"
        );
        assert_ne!(
            first.device_capabilities().generation(),
            second.device_capabilities().generation(),
            "a reference-tree ownership change must invalidate cached applicability"
        );
    }

    #[cfg(windows)]
    #[test]
    fn a_verbatim_sdk_spelling_has_the_same_declaration_identity() {
        let plain = Path::new(r"C:\sdk\default\openharmony\ets\api\@ohos.fixture.d.ts");
        let verbatim = Path::new(r"\\?\C:\sdk\default\openharmony\ets\api\@ohos.fixture.d.ts");
        assert_eq!(declaration_path_key(plain), declaration_path_key(verbatim));
    }
}
