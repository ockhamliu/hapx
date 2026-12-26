//! HarmonyOS project model.
//!
//! Parses and validates project JSON5 (always via the `json5` crate per
//! repo guidance) and produces a stable, LSP-free [`model::ProjectModel`].
//! Parsing/validation are pure functions; file traversal is provided by
//! [`discover`] and called by [`model::ProjectModel::discover`].
//!
//! Since the manifest vocabulary, the on-disk layout and hvigor's
//! target rule are **re-exported** from the shared `hapx-project` crate: the
//! language server and the `hapx` CLI read one implementation. The language
//! server still owns everything that is its own: bounded discovery, walk
//! budgets/cancellation, optional-manifest issues, the config digest, the
//! frozen-input seams and the source-set plan. [`manifest`] is the strict
//! typed model; the CLI's lenient projection lives in
//! `hapx_project::compat` and is not used here.

pub mod compiler_settings;
pub mod discover;
pub mod model;
pub mod product;
pub mod scope;

// The shared project model. Re-exported as modules so the
// crate's long-standing paths (`arkts_lsp::project::manifest::…`,
// `project::layout::…`, `project::target_selection::…`) stay valid.
pub use hapx_project::{layout, manifest, target_selection};

pub use compiler_settings::{CompilerSettings, MAX_CONFIG_FILES, MAX_EXTENDS_DEPTH, TSCONFIG_FILE};
pub use discover::{
    CANCEL_CHECK_ENTRIES, WalkBudget, WalkReport, collect_files, collect_files_with_cancellation,
    is_source_file, walk_and_collect, walk_and_collect_with_cancellation,
};
pub use manifest::{
    AppManifest, BuildProfile, LockFile, ManifestError, ModuleDependencyRef,
    ModuleDependencySpelling, ModuleManifest, ModuleRef, OhPackage, ProductRef, SdkVersions,
    TargetRef,
};
pub use model::{
    ModuleDependency, ModuleModel, PackageDependency, ProductModel, ProjectIssue, ProjectModel,
    ProjectSeverity,
};
pub use product::{DEFAULT_MAX_TARGETS_PER_MODULE, ProductLimits, ProductPlan, SourceSetFact};
pub use scope::{
    AttachmentSource, DetachedReason, DiscoveredProject, DiscoveryCoverage, DiscoveryIssue,
    DiscoveryOutcome, EnclosingSearch, FileDetachedReason, FileProject, FileScopes,
    MAX_SCAN_ENTRIES, ManifestProblem, ProjectProfileKind, ProjectScope, ScopeError, ScopeReport,
    TruncationCause, WorkspaceSource, classify_project_profile, discover_projects, normalize_roots,
    resolve_file_project, resolve_scope,
};
pub use target_selection::{DEFAULT_PRODUCT, OHOS_TEST_TARGET, target_selected};

pub mod environment;
