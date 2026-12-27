//! The `ProjectModel`: a stable, deterministic project view consumed by
//! `resolution` and `analysis` (design §12.2). LSP-free.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use hapx_project::dependencies::{self as project_dependencies, ModuleDirectory};
use hapx_project::facts::{self as project_facts, SourceLanguage};
use hapx_project::paths;

use crate::syntax::LanguageMode;
use crate::text::{LanguageKind, path_to_uri};

use super::discover::WalkBudget;
use super::layout;
use super::manifest::{self, BuildProfile, ManifestError, SdkVersions};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleModel {
    pub name: String,
    /// Module directory (contains `src/`, `oh-package.json5`).
    pub root: PathBuf,
    /// Source root (usually `<root>/src/main/ets`).
    pub source_root: PathBuf,
    /// Default language kind for source files in this module.
    pub language: LanguageKind,
    /// `oh-package.json5` dependencies: name -> constraint.
    pub dependencies: BTreeMap<String, String>,
    /// `oh_modules` directories for this module (package resolution roots).
    pub oh_modules_roots: Vec<PathBuf>,
    /// Module-level SDK overrides when present.
    pub sdk: Option<SdkVersions>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProductModel {
    pub name: String,
    pub modules: Vec<String>,
}

/// The effective facts a project context keeps beside its module/product
/// declarations: the declared device set of each module and the canonical
/// build options of each product. Vendor defaults and API applicability are
/// derived by the consumers that own those rules (/); this record is
/// the retained, isolated input they read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EffectiveProjectContext {
    /// Module name -> its declared `deviceTypes` set, sorted and deduplicated.
    pub modules: BTreeMap<String, ModuleEffectiveContext>,
    /// Product name -> its declared `buildOption` entries as canonical JSON.
    pub products: BTreeMap<String, ProductEffectiveContext>,
    /// Project-wide `AppScope/app.json5` facts that outlive the document read.
    pub app: AppEffectiveContext,
    /// `app.buildModeSet[].name`, in declaration order. A request may select
    /// one of these names; the list is the declared vocabulary, never a
    /// default the model picks for the caller.
    pub build_modes: Vec<String>,
    /// An explicit session selection for the `.ets` grammar, overriding the
    /// project's own `arkTSVersion` opt-in.
    ///
    /// `None` lets the project declaration decide; `Some(EtsStatic)` forces
    /// static ETS for the session and `Some(ArkTs)` forces ordinary ArkTS 1.1.
    /// Only an explicit CLI/initialize choice sets this; no `.ets` path does.
    pub language_mode_override: Option<LanguageMode>,
}

/// The project-wide app facts applicability reads.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AppEffectiveContext {
    /// `app.bundleType`; `None` when the app manifest does not state one. A
    /// product-level value wins over this one.
    pub bundle_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ModuleEffectiveContext {
    pub device_types: Vec<String>,
    /// `module.type` from the module manifest. It identifies the application's
    /// entry module, whose `requestPermissions` describe the package grant set.
    pub module_type: Option<String>,
    /// `module.requestPermissions[].name`; `None` means the manifest was
    /// unreadable or the field was malformed. An empty vector is a readable,
    /// explicit grant set and therefore has different consumer semantics.
    pub request_permissions: Option<Vec<String>>,
    /// Target name -> its merged `applyToProducts` binding (`None` = the
    /// `default` product's target, `Some([])` = bound to nothing). The
    /// selection rule itself stays [`super::target_selection`]'s, so a context
    /// built from this record applies the same predicate as the product plan.
    pub targets: BTreeMap<String, Option<Vec<String>>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProductEffectiveContext {
    /// Each declared `buildOption` entry, `key -> canonical JSON value`.
    pub build_option: BTreeMap<String, String>,
    /// The SDK versions a build of this product reads, including the
    /// project-level and `app` fallbacks. Another product's declaration never
    /// fills these.
    pub sdk: SdkVersions,
    /// `products[].bundleType`; `None` leaves the app-level fallback.
    pub bundle_type: Option<String>,
    /// `products[].runtimeOS`; `None` is not inferred.
    pub runtime_os: Option<String>,
    /// `products[].compatibleSdkVersionStage`, kept verbatim for the version
    /// identity; no stage is invented when absent.
    pub compatible_stage: Option<String>,
    /// `products[].arkTSVersion`, kept verbatim (`"1.0"`, `"1.1"`, `"1.2"`).
    pub ark_ts_version: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectSeverity {
    Warning,
    Error,
}

/// Soft project problem: missing optional file, inconsistent field, etc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectIssue {
    pub severity: ProjectSeverity,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageDependency {
    pub name: String,
    pub version: String,
}

/// One declared HSP dependency of a module, resolved against **this** project.
///
/// The type lives in the shared project model (`hapx_project::dependencies`),
/// because resolving a `srcPath` or `moduleName` against the project's module
/// list is the same fact for every consumer; the language server re-exports it
/// at its long-standing path.
pub use hapx_project::dependencies::ModuleDependency;

/// The stable project model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectModel {
    pub root: PathBuf,
    /// Normalized `file://` URI of the project root.
    pub workspace_uri: String,
    pub modules: Vec<ModuleModel>,
    pub products: Vec<ProductModel>,
    /// Device sets and product build options retained with this context.
    pub effective: EffectiveProjectContext,
    /// Resolved SDK versions affecting analysis.
    pub sdk: SdkVersions,
    /// Soft issues found during discovery (missing optional files etc.).
    pub issues: Vec<ProjectIssue>,
    /// Stable digest of the manifests feeding this model; used for result
    /// IDs and cache keys.
    pub config_digest: String,
}

/// Whether `message` names the module identity `(relative_path, name)`.
///
/// A relative path must occur as a complete path component (`entry` matches
/// `entry/...`, not `entry2/...`); a module name must occur exactly in the
/// exact backticked spelling discovery uses, never as a bare substring.
fn issue_names_module(message: &str, relative_path: &str, name: &str) -> bool {
    let name_spelling = format!("module `{name}`");
    if message.contains(&name_spelling) {
        return true;
    }
    let path = relative_path.trim_matches('/');
    if path.is_empty() {
        return false;
    }
    let mut start = 0;
    while let Some(found) = message[start..].find(path) {
        let index = start + found;
        let before = message[..index].chars().next_back();
        let after = message[index + path.len()..].chars().next();
        let before_ok = before.is_none_or(|character| {
            !(character.is_alphanumeric()
                || character == '_'
                || character == '-'
                || character == '.')
        });
        let after_ok = after.is_none_or(|character| {
            character == '/'
                || character == '\\'
                || character.is_whitespace()
                || character == '`'
                || character == ':'
                || character == '('
                || character == ')'
        });
        if before_ok && after_ok {
            return true;
        }
        start = index + path.len();
    }
    false
}

impl ProjectModel {
    /// Record an explicit session-wide `.ets` grammar selection.
    ///
    /// The override is the explicit CLI / initialization choice. It is kept
    /// with the project's effective inputs so every consumer that builds source
    /// roots from the project (the host, the loader and the checker) reads the
    /// same derivation. `None` clears it and returns the decision to the
    /// project's `arkTSVersion` declarations.
    #[must_use]
    pub fn with_language_mode_override(mut self, mode: Option<LanguageMode>) -> Self {
        self.effective.language_mode_override = mode;
        self
    }

    /// Keep only the named modules.
    ///
    /// The checker's target-set scope: source roots, resource roots and
    /// module-level configuration are derived from `modules`, so retaining the
    /// selected modules plus their dependency closure is the whole scoping
    /// decision. A name that is not a project module is ignored rather than
    /// invented.
    pub fn retain_modules(mut self, names: &BTreeSet<String>) -> ProjectModel {
        let removed: Vec<(String, String)> = self
            .modules
            .iter()
            .filter(|module| !names.contains(&module.name))
            .map(|module| {
                (
                    paths::relative(&self.root, &module.root),
                    module.name.clone(),
                )
            })
            .collect();
        self.modules.retain(|module| names.contains(&module.name));
        self.effective
            .modules
            .retain(|name, _| names.contains(name));
        // Discovery ran over the whole project before the scope was known.
        // Its issues are part of the project model, so an unselected module's
        // broken manifest would otherwise make a scoped run incomplete even
        // though neither its sources nor its module config are in scope.
        //
        // Match path identities at a path boundary and module names only in
        // backticks: a bare substring would let unselected `entry` swallow a
        // selected `entry2` issue (or `shared`/`shared2`), which is the bug
        // this filter must not reintroduce.
        self.issues.retain(|issue| {
            !removed
                .iter()
                .any(|(path, name)| issue_names_module(&issue.message, path, name))
        });
        self
    }

    /// Discover and validate the project rooted at `root` under the default
    /// [`WalkBudget`](super::discover::WalkBudget).
    ///
    /// Pure traversal (`collect_files`) + pure manifest parsing; errors are
    /// structured [`ManifestError`]s for missing required files/fields.
    ///
    /// # What the traversal decides, and what it does not
    ///
    /// The enumeration is bounded ([`WalkReport`](super::discover::WalkReport)),
    /// and it is consulted for one thing only: whether the root holds
    /// `build-profile.json5`. Everything else the model exposes is derived from
    /// the manifests — the module roots from `modules[].srcPath` (confined by
    /// [`module_root`]), the source roots from the module manifest — so the
    /// project's *shape* never depends on how far the walk got. A truncated walk
    /// is recorded as a warning [`ProjectIssue`] rather than hidden, and it never
    /// turns into a claim that a root file is absent: the required manifest is
    /// probed directly in that case, because a spent entry cap in a subtree that
    /// sorts before `build-profile.json5` is not evidence about the file.
    ///
    /// This is not the completeness signal a whole-project answer is gated on.
    /// That one ([`InputCompleteness`](crate::analysis::snapshot::InputCompleteness))
    /// is the loader's own bounded enumeration over the source-root plan, which
    /// reads the project through the [`LoaderIo`](crate::base_db::LoaderIo) seam
    /// and reports its own truncation; the walk here reads no file contents and
    /// contributes no target to it.
    pub fn discover(root: &Path) -> Result<ProjectModel, ManifestError> {
        Self::discover_within(root, WalkBudget::default())
    }

    /// [`discover`](Self::discover) under an explicit walk budget.
    ///
    /// The bound is a value the operation is *given*, in the shape of
    /// [`LoadBudget`](crate::analysis::loader::LoadBudget): production always
    /// takes the default (no CLI flag or config field plumbs another value), and
    /// a caller that knows its tree — or a test that has to reach a cap with a
    /// hermetic fixture — can name another.
    pub fn discover_within(
        root: &Path,
        walk_budget: WalkBudget,
    ) -> Result<ProjectModel, ManifestError> {
        Self::discover_within_with_cancellation(root, walk_budget, &|| false)
            .map(|model| model.expect("an uncancellable discovery always produces a model"))
    }

    /// [`discover_within`](Self::discover_within) observing a cancellation
    /// predicate at its natural boundaries.
    ///
    /// `Ok(None)` means the predicate fired: the walk stopped at its next
    /// checkpoint (every [`CANCEL_CHECK_ENTRIES`](super::discover::CANCEL_CHECK_ENTRIES)
    /// entries) or a later phase found the flag set before doing its work. The
    /// caller must not read a partial model as the project's: this constructor
    /// never returns one.
    ///
    /// The checkpoints are the walk, the manifest reads that follow it, and
    /// each module in the named order. No cancellation **decision** lives here:
    /// the predicate is the caller's token, read exactly as the walk reads it.
    pub fn discover_within_with_cancellation(
        root: &Path,
        walk_budget: WalkBudget,
        cancel: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<ProjectModel>, ManifestError> {
        let root = std::path::absolute(root).map_err(|err| ManifestError {
            path: root.to_path_buf(),
            field: None,
            message: format!("failed to resolve project root: {err}"),
        })?;
        let root = crate::text::normalize_path_spelling(root);
        if cancel() {
            return Ok(None);
        }

        let (files, walk) =
            super::discover::collect_files_with_cancellation(&root, walk_budget, cancel).map_err(
                |err| ManifestError {
                    path: root.clone(),
                    field: None,
                    message: format!("failed to scan project root: {err}"),
                },
            )?;
        if walk.cancelled {
            return Ok(None);
        }
        // A walk that ended inside its last density window cannot know whether
        // the token fired just after its final read: the phase boundary asks
        // again before it interprets the (possibly complete) file list.
        if cancel() {
            return Ok(None);
        }

        let build_profile_path = root.join("build-profile.json5");
        // A complete walk saw the root's own entries, so membership answers the
        // required-file question; a truncated one cannot, and a direct probe is
        // the only honest source then.
        let profile_present = if walk.truncated {
            build_profile_path.is_file()
        } else {
            files.contains(&build_profile_path)
        };
        if !profile_present {
            return Err(ManifestError {
                path: build_profile_path,
                field: None,
                message: "missing required file build-profile.json5".to_string(),
            });
        }
        let build_profile_bytes = crate::base_db::read_bytes_within_limit(&build_profile_path)
            .map_err(|err| ManifestError {
                path: build_profile_path.clone(),
                field: None,
                message: format!("failed to read build-profile.json5: {err}"),
            })?;
        let text = String::from_utf8(build_profile_bytes).map_err(|err| ManifestError {
            path: build_profile_path.clone(),
            field: None,
            message: format!("failed to read build-profile.json5: not valid UTF-8: {err}"),
        })?;
        let profile = manifest::parse_build_profile(&text, &build_profile_path)?;
        // A stop that arrived while the manifest was being read wins over the
        // phases below: the walk may have completed before the next density
        // checkpoint, and those phases are not work a cancelled constructor
        // should spend.
        if cancel() {
            return Ok(None);
        }

        let config_digest = digest_for(&root, Some(&profile));
        let workspace_uri = path_to_uri(&root);
        let mut issues = Vec::new();

        // The walk's truncation is a soft project problem like a missing
        // optional file: it is reported, never thrown, and the message names the
        // bound it hit so an operator can tell a cap from a broken tree. The
        // issue is what `arkts check` renders as `project_issues`; a session
        // that never runs the checker still cannot be misled by the list,
        // because nothing below reads it as the project's files.
        if walk.truncated {
            issues.push(ProjectIssue {
                severity: ProjectSeverity::Warning,
                message: walk.truncation_message(),
            });
        }

        // `AppScope/app.json5`: missing is a warning; present-but-bad is an
        // error that makes the checker report incomplete.
        let app_scope = layout::app_scope_manifest_path(&root);
        let mut app_manifest = None;
        match optional_manifest(&root, &app_scope, manifest::parse_app_json5) {
            Ok(manifest) => app_manifest = Some(manifest),
            Err(issue) => issues.push(issue),
        }

        // Resolve modules in named order so issue generation and the final
        // `modules` list share one deterministic sequence (the rule is the
        // shared model's, so another consumer cannot order them differently).
        let module_refs = project_facts::module_refs_in_name_order(&profile);

        let mut effective = EffectiveProjectContext {
            build_modes: profile.build_modes.clone(),
            ..EffectiveProjectContext::default()
        };
        // The build-profile's own `app` object is the project file a build
        // reads; `AppScope/app.json5` is the fallback project-wide declaration.
        effective.app.bundle_type = profile
            .app
            .as_ref()
            .and_then(|app| app.bundle_type.clone())
            .or_else(|| {
                app_manifest
                    .as_ref()
                    .and_then(|manifest| manifest.bundle_type.clone())
            });
        let mut modules = Vec::with_capacity(module_refs.len());
        for (index, module_ref) in module_refs {
            // One checkpoint per module: the manifests and directory probes
            // below are the only per-module IO, and a project with many small
            // modules must not postpone a stop until all of them are read.
            if cancel() {
                return Ok(None);
            }
            let module_root =
                paths::module_root(&root, &module_ref.src_path).ok_or_else(|| ManifestError {
                    path: build_profile_path.clone(),
                    field: Some(format!("modules[{index}].srcPath")),
                    message: format!(
                        "module srcPath {} escapes the project root {}",
                        module_ref.src_path,
                        root.display()
                    ),
                })?;
            if !module_root.is_dir() {
                return Err(ManifestError {
                    path: build_profile_path.clone(),
                    field: Some(format!("modules[{index}].srcPath")),
                    message: format!("module directory does not exist: {}", module_root.display()),
                });
            }

            let oh_package_path = module_root.join("oh-package.json5");
            let oh_package =
                match optional_manifest(&root, &oh_package_path, manifest::parse_oh_package) {
                    Ok(pkg) => Some(pkg),
                    Err(issue) => {
                        issues.push(issue);
                        None
                    }
                };

            let module_manifest_path = layout::module_manifest_path(&module_root);
            let module_manifest =
                match optional_manifest(&root, &module_manifest_path, manifest::parse_module_json5)
                {
                    Ok(manifest) => Some(manifest),
                    Err(issue) => {
                        issues.push(issue);
                        None
                    }
                };
            let mut device_types = module_manifest
                .as_ref()
                .map(|manifest| manifest.device_types.clone())
                .unwrap_or_default();
            device_types.sort();
            device_types.dedup();
            effective.modules.insert(
                module_ref.name.clone(),
                ModuleEffectiveContext {
                    device_types: device_types.clone(),
                    module_type: module_manifest
                        .as_ref()
                        .and_then(|manifest| manifest.module_type.clone()),
                    request_permissions: module_manifest
                        .as_ref()
                        .and_then(|manifest| manifest.request_permissions.clone()),
                    targets: super::target_selection::merged_target_bindings(&module_ref.targets),
                },
            );

            let lock_path = module_root.join("oh_modules/.ohpm/lock.json5");
            match optional_manifest(&root, &lock_path, manifest::parse_lock_json5) {
                Ok(_) => {}
                Err(issue) => issues.push(issue),
            }

            let source_root = project_facts::resolve_source_root(
                &module_root,
                module_manifest.as_ref(),
                |path| path.is_dir(),
            );
            if !source_root.is_dir() {
                issues.push(ProjectIssue {
                    severity: ProjectSeverity::Warning,
                    message: format!(
                        "missing source root {} for module `{}`",
                        paths::relative(&root, &source_root),
                        module_ref.name
                    ),
                });
            }
            let language =
                match project_facts::resolve_language(module_manifest.as_ref(), &source_root) {
                    SourceLanguage::ArkTs => LanguageKind::ArkTs,
                    SourceLanguage::TypeScript => LanguageKind::TypeScript,
                };

            let mut oh_modules_roots = Vec::new();
            for candidate in [
                module_root.join("oh_modules"),
                module_root.join("oh_modules/default"),
            ] {
                if candidate.is_dir() {
                    oh_modules_roots.push(candidate);
                }
            }

            modules.push(ModuleModel {
                name: module_ref.name.clone(),
                root: module_root,
                source_root,
                language,
                dependencies: oh_package.map(|pkg| pkg.dependencies).unwrap_or_default(),
                oh_modules_roots,
                // No module-level SDK source is modeled yet; the project-wide
                // `sdk` covers analysis inputs.
                sdk: None,
            });
        }

        let mut products: Vec<ProductModel> = profile
            .products
            .into_iter()
            .map(|product| {
                let build_option = product
                    .build_option
                    .into_iter()
                    .map(|(key, value)| (key, canonical_json(&value)))
                    .collect();
                effective.products.insert(
                    product.name.clone(),
                    ProductEffectiveContext {
                        build_option,
                        sdk: product.resolved_sdk.clone(),
                        bundle_type: product.bundle_type.clone(),
                        runtime_os: product.runtime_os.clone(),
                        compatible_stage: product.compatible_sdk_version_stage.clone(),
                        ark_ts_version: product.ark_ts_version.clone(),
                    },
                );
                ProductModel {
                    name: product.name,
                    modules: product.modules,
                }
            })
            .collect();
        products.sort_by(|a, b| a.name.cmp(&b.name));

        issues.sort_by(|a, b| a.message.cmp(&b.message));

        Ok(Some(ProjectModel {
            root: root.clone(),
            workspace_uri,
            modules,
            products,
            effective,
            sdk: profile.sdk,
            issues,
            config_digest,
        }))
    }

    /// The **detached** model of `root`: no project manifest was found, so the
    /// session serves the workspace as a bounded file service.
    ///
    /// The model is deliberately empty rather than approximate. It carries no
    /// module, no source root and no product, because this session observed
    /// none — inventing one from the workspace's directory shape is exactly the
    /// "stitch every file into one semantic project" failure the design
    /// forbids. What it does carry is the root and a digest of that root, so
    /// two detached sessions over different workspaces never share a result id.
    ///
    /// There is no IO and nothing to fail: an empty directory, a directory of
    /// loose sources and a directory whose manifest is *corrupt* all reach here
    /// identically only if the caller already decided there is no usable
    /// manifest. A corrupt manifest is the caller's error to report, not a
    /// detached model's to hide — see [`crate::project::scope`], which is the
    /// only caller and makes that distinction.
    pub fn detached(root: &Path) -> ProjectModel {
        let root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
        ProjectModel {
            workspace_uri: path_to_uri(&root),
            config_digest: format!(
                "{:x}",
                Sha256::digest(
                    [
                        b"arkts-lsp:detached:".as_slice(),
                        root.as_os_str().as_encoded_bytes()
                    ]
                    .concat()
                )
            ),
            root,
            modules: Vec::new(),
            products: Vec::new(),
            effective: EffectiveProjectContext::default(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
        }
    }

    /// Also allows a generic error type when traversal fails (io).
    pub fn discover_with_error(root: &Path) -> Result<ProjectModel, anyhow::Error> {
        Self::discover(root).map_err(anyhow::Error::from)
    }

    /// [`discover_with_error`](Self::discover_with_error) observing a
    /// cancellation predicate.
    ///
    /// `Ok(None)` is a stopped discovery, not an empty project: the caller
    /// must build a detached model or report the cancellation, never treat the
    /// partial read as the tree. The errors keep their meaning — a missing or
    /// malformed manifest is still an error when the predicate has not fired at
    /// the checkpoint before it is inspected.
    pub fn discover_with_error_with_cancellation(
        root: &Path,
        cancel: &(dyn Fn() -> bool + Sync),
    ) -> Result<Option<ProjectModel>, anyhow::Error> {
        Self::discover_within_with_cancellation(root, WalkBudget::default(), cancel)
            .map_err(anyhow::Error::from)
    }

    /// The module owning `file` (deepest matching `source_root`). Relative
    /// paths are resolved against the project root.
    pub fn module_for_file(&self, file: &Path) -> Option<&ModuleModel> {
        let file = if file.is_absolute() {
            file.to_path_buf()
        } else {
            self.root.join(file)
        };
        let file = crate::text::normalize_path_spelling(file);
        let lexical = self
            .modules
            .iter()
            .filter(|module| file.starts_with(&module.source_root))
            .max_by_key(|module| module.source_root.components().count());
        if lexical.is_some() {
            return lexical;
        }
        #[cfg(windows)]
        {
            let identity = crate::project::scope::canonical_identity(&file);
            self.modules
                .iter()
                .filter(|module| {
                    identity.starts_with(crate::project::scope::canonical_identity(
                        &module.source_root,
                    ))
                })
                .max_by_key(|module| module.source_root.components().count())
        }
        #[cfg(not(windows))]
        {
            None
        }
    }

    /// All modules, sorted by name (already deterministic).
    pub fn module_names(&self) -> Vec<&str> {
        self.modules
            .iter()
            .map(|module| module.name.as_str())
            .collect()
    }

    /// The `requestPermissions` declared by the selected product's application
    /// entry module(s).
    ///
    /// HarmonyOS packages permission grants at the entry-module boundary.
    /// Feature-module source files use that package grant set even when their
    /// own manifest also carries a `requestPermissions` block. Product
    /// selection is authoritative: a non-empty product module list admits only
    /// those modules and another product's entry does not lend its grants to
    /// this build. An empty list covers the project's declared modules.
    /// `None` means the grant set is unknown because the product or an entry
    /// module was not identified, `module.type` is not the explicit `entry`
    /// value, or one of its permission lists could not be read.
    pub fn entry_request_permissions_for_product(&self, product: &str) -> Option<BTreeSet<String>> {
        let product = self
            .products
            .iter()
            .find(|candidate| candidate.name == product)?;
        // An omitted/empty `products[].modules` means the product build covers
        // the project's declared modules. A non-empty list is authoritative and
        // may not silently borrow another product's entry grants.
        if product
            .modules
            .iter()
            .any(|module| !self.effective.modules.contains_key(module))
        {
            return None;
        }
        let mut found = false;
        let mut permissions = BTreeSet::new();
        for (name, facts) in &self.effective.modules {
            if !product.modules.is_empty()
                && !product.modules.iter().any(|selected| selected == name)
            {
                continue;
            }
            if facts.module_type.as_deref() != Some("entry") {
                continue;
            }
            found = true;
            permissions.extend(facts.request_permissions.as_ref()?.iter().cloned());
        }
        found.then_some(permissions)
    }

    /// The module whose `oh-package.json5` declares `name`, or `None` when no
    /// module of this workspace claims it.
    ///
    /// A workspace sibling is a module of *this* project that is also a
    /// package: its `oh-package.json5` `name` (`@ohos/common`) is the
    /// specifier another module spells after declaring it as a `file:../common`
    /// dependency. Resolution needs that mapping because the sibling has no
    /// `oh_modules` link — ohpm links only what it installs — so nothing under
    /// an `oh_modules` root names it.
    ///
    /// # Why this reads the manifest instead of storing the name
    ///
    /// The name lives in `<module.root>/oh-package.json5`, which discovery
    /// already reads as an input; it is deliberately **not** a
    /// [`ModuleModel`] field, because a package name is a property of the
    /// manifest rather than of the module's identity, and this query is the
    /// only consumer. The text comes from `view` — the snapshot's frozen inputs
    /// on the query path, the memoizing provider-backed view at the loader
    /// boundary — so a caller that published the manifest needs no read here,
    /// exactly like [`crate::resolution::imports::package_entry_in`].
    ///
    /// A manifest that is missing, unreadable, not valid UTF-8, malformed, or
    /// carries no (or an empty) `name` simply claims nothing: the module is
    /// then reachable only through `oh_modules`, which is what a package
    /// without a usable name deserves. Parsing is the shared
    /// [`manifest::parse_oh_package`], so the spelling of `name` is read one
    /// way in this crate.
    ///
    /// # Determinism
    ///
    /// Two modules may legitimately declare one package name (a duplicated
    /// manifest). The answer is then the module with the smallest
    /// `(name, root)` pair — the same total order [`module_for_file`] breaks
    /// ties with — so one project always yields one module.
    ///
    /// [`module_for_file`]: Self::module_for_file
    pub fn workspace_package(
        &self,
        view: &dyn crate::base_db::InputView,
        name: &str,
    ) -> Option<&ModuleModel> {
        if name.is_empty() {
            return None;
        }
        let mut candidates: Vec<&ModuleModel> = self
            .modules
            .iter()
            .filter(|module| module_package_name(view, module).as_deref() == Some(name))
            .collect();
        candidates.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.root.cmp(&b.root)));
        candidates.into_iter().next()
    }

    /// The HSP modules `module` declares a dependency on, resolved against this
    /// project and read through the frozen inputs.
    ///
    /// # What this reads, and why it reads the manifests again
    ///
    /// The edges live in two manifests and in neither [`ModuleModel`] field:
    /// `build-profile.json5`'s module entries carry `dependencies` with a
    /// project-relative `srcPath`, and each `src/main/module.json5` carries
    /// `dependencies` with a `moduleName`. They are deliberately **not** a
    /// [`ModuleModel`] field for the same reason [`workspace_package`](Self::workspace_package)
    /// does not store a package name: the spelling belongs to the manifest, and
    /// storing it would give every module a graph edge whether or not anything
    /// consumes it. Both texts come from `view` — the snapshot's frozen inputs
    /// on the query path, the memoizing provider-backed view at the loader
    /// boundary — through [`InputView::held_text`], so a caller that published
    /// the manifests needs no read here.
    ///
    /// [`InputView::held_text`]: crate::base_db::InputView::held_text
    ///
    /// # Total by construction
    ///
    /// A manifest that is missing, unreadable, malformed, or that declares no
    /// dependencies contributes nothing; a dependency whose `srcPath` escapes
    /// the project root, or whose `moduleName` names no module of this project,
    /// is still **returned** with [`ModuleDependency::root`] `None`. The
    /// alternative — dropping it — would let a consumer report a complete
    /// answer over a dependency the project simply cannot place.
    ///
    /// # Order
    ///
    /// `(spelling, name)`, deduplicated by the resolved name: the project-wide
    /// `srcPath` edges first, then the by-name edges, each group in name order,
    /// and a declaration that placed a module keeping the entry over an unplaced
    /// spelling of the same name. The order is a pure function of the manifests,
    /// so two loads of the same project produce the same list regardless of how
    /// the documents were written.
    pub fn module_dependencies(
        &self,
        view: &dyn crate::base_db::InputView,
        module: &str,
    ) -> Vec<ModuleDependency> {
        let Some(owner) = self
            .modules
            .iter()
            .find(|candidate| candidate.name == module)
        else {
            return Vec::new();
        };
        let modules: Vec<ModuleDirectory> = self
            .modules
            .iter()
            .map(|candidate| ModuleDirectory {
                name: candidate.name.clone(),
                root: candidate.root.clone(),
            })
            .collect();
        let owner_directory = ModuleDirectory {
            name: owner.name.clone(),
            root: owner.root.clone(),
        };

        let profile_path = self.root.join("build-profile.json5");
        let profile = view
            .held_text(&profile_path)
            .and_then(|text| manifest::parse_build_profile(&text, &profile_path).ok());

        let manifest_path = layout::module_manifest_path(&owner.root);
        let owner_manifest = view
            .held_text(&manifest_path)
            .and_then(|text| manifest::parse_module_json5(&text, &manifest_path).ok());

        project_dependencies::module_dependencies(
            &self.root,
            &modules,
            &owner_directory,
            profile.as_ref(),
            owner_manifest.as_ref(),
        )
    }

    /// Whether the project turns `strictMode.caseSensitiveCheck` on.
    ///
    /// The flag is a **build option of a product**
    /// (`products[].buildOption.strictMode.caseSensitiveCheck`, in either the
    /// flat or the DevEco `app.products` spelling), and it decides how an import
    /// path is matched: on, every path segment of a specifier must be spelled
    /// exactly as the directory entry the project holds; off, the host
    /// filesystem's own case semantics decide, which on macOS answers a
    /// wrongly-cased spelling. It is read one way everywhere — through
    /// [`manifest::parse_build_profile`] over the project's own
    /// `build-profile.json5` — and it is deliberately **not** a
    /// [`ModuleModel`]/[`ProjectModel`] field, exactly like the package name
    /// [`workspace_package`](Self::workspace_package) reads and the HSP edges
    /// [`module_dependencies`](Self::module_dependencies) reads: the spelling
    /// belongs to the manifest, and a field would duplicate it.
    ///
    /// The text comes from `view` through [`InputView::held_text`], **not**
    /// [`InputView::text`]: the resolution ladder asks this on the query path,
    /// where a provider round trip would violate `R1-NO-QUERY-IO`. A load
    /// publishes the build profile as an input (the loader reads it as the first
    /// project manifest), so a query over a preloaded snapshot answers from the
    /// frozen manifest; a view with no input layer (a bare provider seam) holds
    /// nothing and answers `false` — the flag is then simply not declared, which
    /// is the off state, never an invented one.
    ///
    /// [`InputView::held_text`]: crate::base_db::InputView::held_text
    /// [`InputView::text`]: crate::base_db::InputView::text
    pub fn case_sensitive_check(&self, view: &dyn crate::base_db::InputView) -> bool {
        let path = self.root.join("build-profile.json5");
        view.held_text(&path)
            .and_then(|text| manifest::parse_build_profile(&text, &path).ok())
            .is_some_and(|profile| profile.strict_mode.case_sensitive_check)
    }

    /// Stable project input fingerprint scoped to diagnostics for `file`.
    ///
    /// A project reload must not invalidate every open document merely
    /// because an unrelated module was added or removed.  The owning module
    /// and project boundary are the project inputs currently consulted by
    /// per-file diagnostics; parser configuration is fingerprinted
    /// separately by the analysis layer.
    pub fn diagnostic_fingerprint_for(&self, file: &Path) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"arkts-project-file-diagnostics-v1\0");
        update_path_digest(&mut hasher, &self.root);
        if let Some(module) = self.module_for_file(file) {
            hasher.update(b"module\0");
            hasher.update(module.name.as_bytes());
            update_path_digest(&mut hasher, &module.root);
            update_path_digest(&mut hasher, &module.source_root);
            for (name, constraint) in &module.dependencies {
                hasher.update(name.as_bytes());
                hasher.update([0]);
                hasher.update(constraint.as_bytes());
                hasher.update([0]);
            }
            for root in &module.oh_modules_roots {
                update_path_digest(&mut hasher, root);
            }
        } else {
            hasher.update(b"outside-module\0");
        }
        hex_digest(hasher.finalize())
    }
}

/// The package name `module`'s own `oh-package.json5` declares, read through
/// `view`.
///
/// `None` for every manifest that names nothing usable — absent, unreadable,
/// not valid UTF-8, malformed, `name` missing, or `name` empty. The empty case
/// is rejected here rather than at the caller because `""` is not a specifier
/// anyone can write: an empty `name` must not make a module the answer for a
/// query that can never legitimately ask for it.
///
/// The text comes from [`InputView::held_text`], **not** `InputView::text`:
/// this question is asked on the query path, where a provider round trip would
/// violate `R1-NO-QUERY-IO`. A manifest a load published (or the editor opened)
/// is therefore read, and one no load ever read simply claims no name here —
/// the specifier then falls through to the builtins and to `NotFound`, exactly
/// as it did before this lookup existed.
///
/// [`InputView::held_text`]: crate::base_db::InputView::held_text
fn module_package_name(
    view: &dyn crate::base_db::InputView,
    module: &ModuleModel,
) -> Option<String> {
    let path = module.root.join("oh-package.json5");
    let text = view.held_text(&path)?;
    let package = manifest::parse_oh_package(&text, &path).ok()?;
    let name = package.name.trim();
    (!name.is_empty()).then(|| name.to_string())
}

fn update_path_digest(hasher: &mut Sha256, path: &Path) {
    hasher.update(path.to_string_lossy().as_bytes());
    hasher.update([0]);
}

fn hex_digest(bytes: impl AsRef<[u8]>) -> String {
    bytes
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// SHA-256 over the canonical sorted list of `(relative path, file content)`
/// of the manifest files only (build profile, app scope, per-module
/// `module.json5`/`oh-package.json5`/lock file). Source files do not feed
/// the digest.
pub fn config_digest(root: &Path) -> String {
    let profile = crate::base_db::read_bytes_within_limit(&root.join("build-profile.json5"))
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| {
            manifest::parse_build_profile(&text, &root.join("build-profile.json5")).ok()
        });
    digest_for(root, profile.as_ref())
}

/// Why an existing manifest could not become text.
enum OptionalReadError {
    /// The bounded read failed. The message is the provider's reason without
    /// the absolute path, so the issue text stays root-relative.
    Unreadable(String),
    /// The bytes are not valid UTF-8.
    NotUtf8,
}

/// Read an optional manifest: `Ok(None)` when absent, `Err` when it is past
/// the per-file input limit, unreadable, or its bytes are not valid UTF-8.
///
/// The read goes through [`crate::base_db::read_bytes_within_limit`] — the
/// crate's one bounded content read — so a manifest cannot be materialised
/// past the limit [`crate::base_db::MAX_INPUT_FILE_BYTES`] sets for every other
/// input. The error deliberately carries no absolute path: [`optional_manifest`]
/// formats the root-relative path into the issue, which is what makes
/// discovery reproducible across machines.
fn read_optional(path: &Path) -> Result<Option<String>, OptionalReadError> {
    match crate::base_db::read_bytes_within_limit(path) {
        Err(error) if error.is_not_found() => Ok(None),
        Err(crate::base_db::InputError::Unreadable { message, .. }) => {
            Err(OptionalReadError::Unreadable(message))
        }
        Err(error) => Err(OptionalReadError::Unreadable(error.to_string())),
        Ok(bytes) => String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| OptionalReadError::NotUtf8),
    }
}

/// Run a pure parser over a manifest.
///
/// A **missing** file is optional and produces the long-standing soft
/// [`ProjectSeverity::Warning`]. A file that **exists** but cannot be read or
/// parsed is a different fact: the project declared an input the analysis
/// cannot interpret, so ignoring it would silently change the model. That case
/// is [`ProjectSeverity::Error`], which makes the checker's report incomplete
/// instead of letting a broken configuration look clean. Messages embed the
/// root-relative path so discovery is reproducible across machines.
fn optional_manifest<T>(
    root: &Path,
    path: &Path,
    parse: impl FnOnce(&str, &Path) -> Result<T, ManifestError>,
) -> Result<T, ProjectIssue> {
    let rel = paths::relative(root, path);
    match read_optional(path) {
        Ok(None) => Err(ProjectIssue {
            severity: ProjectSeverity::Warning,
            message: format!("missing optional file {rel}"),
        }),
        Ok(Some(text)) => match parse(&text, path) {
            Ok(value) => Ok(value),
            Err(err) => Err(ProjectIssue {
                severity: ProjectSeverity::Error,
                message: format!(
                    "required project input {rel} could not be parsed: {}",
                    err.message
                ),
            }),
        },
        Err(OptionalReadError::Unreadable(reason)) => Err(ProjectIssue {
            severity: ProjectSeverity::Error,
            message: format!("required project input {rel} could not be read: {reason}"),
        }),
        Err(OptionalReadError::NotUtf8) => Err(ProjectIssue {
            severity: ProjectSeverity::Error,
            message: format!(
                "required project input {rel} could not be read: file is not valid UTF-8"
            ),
        }),
    }
}

/// Canonical JSON text for one retained build option value. `serde_json`'s
/// default map is ordered, so the same declaration always yields the same
/// string and the context's equality/digest cannot depend on key order.
fn canonical_json(value: &serde_json::Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "null".to_owned())
}

/// SHA-256 over the raw bytes of every manifest the model knows about, in a
/// canonical order, length-framed over sorted `(relative path, content)` pairs
/// so adjacent-file concatenation cannot collide.
///
/// The reads are bounded like every other content read
/// ([`crate::base_db::read_bytes_within_limit`]): a manifest past the per-file
/// input limit is **excluded** from the digest rather than materialised. That
/// is consistent with what the digest is for — it is a fingerprint of the
/// manifests the model *holds*, and a manifest no reader will accept (an
/// oversized one is refused by [`read_optional`] and by the required build
/// profile's read) contributes nothing to the model, so nothing derived from it
/// can change when its bytes change.
fn digest_for(root: &Path, profile: Option<&BuildProfile>) -> String {
    let mut paths = vec![
        root.join("build-profile.json5"),
        layout::app_scope_manifest_path(root),
    ];
    if let Some(profile) = profile {
        for module in &profile.modules {
            // A `srcPath` that escapes the root names no project manifest:
            // discovery refuses the manifest outright ([`module_root`]), and the
            // standalone [`config_digest`] must not read a file outside the
            // project to fingerprint it.
            let Some(module_root) = paths::module_root(root, &module.src_path) else {
                continue;
            };
            paths.push(module_root.join("oh-package.json5"));
            paths.push(layout::module_manifest_path(&module_root));
            paths.push(module_root.join("oh_modules/.ohpm/lock.json5"));
        }
    }
    let mut entries: Vec<(String, Vec<u8>)> = paths
        .into_iter()
        .filter_map(|path| {
            let bytes = crate::base_db::read_bytes_within_limit(&path).ok()?;
            let rel = paths::relative(root, &path);
            Some((rel, bytes))
        })
        .collect();
    entries.sort();
    let mut buffer = Vec::new();
    for (rel, bytes) in &entries {
        buffer.extend_from_slice(&(rel.len() as u32).to_le_bytes());
        buffer.extend_from_slice(rel.as_bytes());
        buffer.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        buffer.extend_from_slice(bytes);
    }
    format!("{:x}", Sha256::digest(&buffer))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(
        modules: &[(&str, &str, Option<Vec<&str>>)],
        products: &[(&str, &[&str])],
    ) -> ProjectModel {
        let mut effective = EffectiveProjectContext::default();
        for (name, module_type, permissions) in modules {
            effective.modules.insert(
                (*name).to_owned(),
                ModuleEffectiveContext {
                    module_type: Some((*module_type).to_owned()),
                    request_permissions: permissions.as_ref().map(|permissions| {
                        permissions
                            .iter()
                            .map(|value| (*value).to_owned())
                            .collect()
                    }),
                    ..ModuleEffectiveContext::default()
                },
            );
        }
        ProjectModel {
            root: PathBuf::from("/p"),
            workspace_uri: "file:///p".to_owned(),
            modules: Vec::new(),
            products: products
                .iter()
                .map(|(name, modules)| ProductModel {
                    name: (*name).to_owned(),
                    modules: modules.iter().map(|name| (*name).to_owned()).collect(),
                })
                .collect(),
            effective,
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "permissions".to_owned(),
        }
    }

    #[test]
    fn entry_request_permissions_are_product_scoped_and_fail_closed_when_unknown() {
        let known = project(
            &[
                ("entry", "entry", Some(vec!["ohos.permission.CAMERA"])),
                (
                    "feature",
                    "feature",
                    Some(vec!["ohos.permission.MICROPHONE"]),
                ),
            ],
            &[("default", &["entry", "feature"])],
        );
        assert_eq!(
            known.entry_request_permissions_for_product("default"),
            Some(BTreeSet::from(["ohos.permission.CAMERA".to_owned()]))
        );

        let unknown = project(&[("entry", "entry", None)], &[("default", &["entry"])]);
        assert_eq!(
            unknown.entry_request_permissions_for_product("default"),
            None
        );
        let no_entry = project(
            &[(
                "feature",
                "feature",
                Some(vec!["ohos.permission.MICROPHONE"]),
            )],
            &[("default", &["feature"])],
        );
        assert_eq!(
            no_entry.entry_request_permissions_for_product("default"),
            None
        );

        let unscoped_name = project(
            &[("entry", "", Some(vec!["ohos.permission.CAMERA"]))],
            &[("default", &["entry"])],
        );
        assert_eq!(
            unscoped_name.entry_request_permissions_for_product("default"),
            None,
            "the module name is not evidence that its type is entry"
        );

        let two_products = project(
            &[
                ("entry_a", "entry", Some(vec!["ohos.permission.CAMERA"])),
                ("entry_b", "entry", Some(vec!["ohos.permission.MICROPHONE"])),
            ],
            &[("a", &["entry_a"]), ("b", &["entry_b"])],
        );
        assert_eq!(
            two_products.entry_request_permissions_for_product("a"),
            Some(BTreeSet::from(["ohos.permission.CAMERA".to_owned()]))
        );
        assert_eq!(
            two_products.entry_request_permissions_for_product("b"),
            Some(BTreeSet::from(["ohos.permission.MICROPHONE".to_owned()]))
        );
    }
}
