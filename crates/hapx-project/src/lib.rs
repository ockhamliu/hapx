//! The HarmonyOS project model shared by the `hapx` CLI and `arkts-lsp`.
//!
//! This crate owns the **one** implementation of the project's manifest
//! vocabulary and the pure facts derived from it:
//!
//! * [`layout`]/[`paths`] — on-disk path arithmetic, lexical normalization,
//!   project-root confinement of a manifest `srcPath`, and display paths;
//! * [`manifest`] — pure JSON5 parsing/validation of `build-profile.json5`,
//!   `AppScope/app.json5`, `module.json5` (Stage wrapper and flat spelling),
//!   `oh-package.json5`, `oh_modules/.ohpm/lock.json5` and the project lock;
//! * [`facts`]/[`dependencies`]/[`dependency`] — source-root/language rules,
//!   declared HSP/package facts, and the pure per-configuration graph (with
//!   each edge's category and site);
//! * [`package`]/[`config`] — installed package identity, the ohpm layout
//!   grammar and package entry rule, and the module-configuration identity and
//!   dependency generation;
//! * [`target_selection`] — hvigor's product/target rule and the merged
//!   `applyToProducts` binding of one target;
//! * [`compat`] — the CLI's **lenient** projection of the same documents.
//!
//! # Boundaries
//!
//! The crate is a leaf: it depends on `serde`, `serde_json` and `json5` only.
//! It never depends on `hapx`, `arkts-lsp`, an LSP protocol type, an analysis
//! database, a cache or a language service. It performs **no implicit IO**: the
//! parsers take text, the layout/path helpers are pure arithmetic, and the one
//! observation the source-root rule needs (whether a directory exists) is
//! injected by the caller.
//!
//! Filesystem discovery, walk budgets, cancellation, bounded manifest reads,
//! config digests, project issues and reload ownership stay with each consumer
//! (`arkts-lsp` and `hapx` project modules). This crate describes *what a
//! valid document means*, not *where to look for one*.
//!
//! # Two acceptance conditions, deliberately
//!
//! The CLI and the LSP do not accept the same documents, and does
//! not unify them (``/``/`` own any behaviour change):
//!
//! * [`manifest`] is the **strict** typed model: `modules` and each module's
//!   `name`/`srcPath` are required, duplicate names are rejected, and optional
//!   manifests surface as warnings in the LSP model layer;
//! * [`compat`] is the CLI's **lenient** projection: module entries without a
//!   `name` are skipped, `srcPath` defaults to the module name, duplicate names
//!   are tolerated, and `type`/`abilities` are read only from the Stage
//!   `module` wrapper.
//!
//! Each consumer names the projection it uses; neither silently gets the other.
//! `crates/hapx/src/project/parity.rs` records both projections' observable
//! results at the pre-extraction base and asserts they are unchanged.

pub mod compat;
pub mod config;
pub mod dependencies;
pub mod dependency;
pub mod facts;
pub mod layout;
pub mod manifest;
pub mod package;
pub mod paths;
pub mod target_selection;

pub use config::{
    ConfigFacts, ConfigGeneration, ModuleConfig, ModuleConfigId, ProductSelection, SelectionError,
    SelectionRequest,
};
pub use dependencies::{ModuleDependency, ModuleDirectory, module_dependencies};
pub use dependency::{
    DeclaredDependency, DependencyCategory, DependencyEdge, DependencyGraph, DependencyKind,
    DependencyTarget, Evidence, ManifestSite, ValueRange,
};
pub use facts::{SourceLanguage, module_refs_in_name_order, resolve_language, resolve_source_root};
pub use manifest::{
    AppManifest, BuildProfile, LockFile, ManifestError, ModuleDependencyRef,
    ModuleDependencySpelling, ModuleManifest, ModuleRef, OhPackage, ProductRef, ProjectLock,
    ProjectLockEvidence, ProjectLockPackage, ScopeLockEvidence, SdkVersions, StrictMode, TargetRef,
};
pub use package::{
    DEFAULT_OH_MODULES_DIR, ENTRY_INDEX_NAMES, ENTRY_SUFFIXES, EntryError, EntryRule,
    OH_MODULES_DIR, OHPM_STORE_DIR, OhpmEntry, PackageEntityId, PackageEntry, PackageEntryManifest,
    PackageKey, classify_entry, container_name, is_analyzable, parse_package_entry_manifest,
    select_entry, strip_version, version_in_path,
};
pub use paths::{module_root, normalize_lexically, relative};
pub use target_selection::{
    DEFAULT_PRODUCT, OHOS_TEST_TARGET, merged_target_bindings, target_selected,
};
