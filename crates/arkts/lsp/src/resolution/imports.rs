//! Resolving a module specifier to files (design §12.1).
//!
//! Pure over its inputs: takes an [`InputView`] (the snapshot's frozen inputs,
//! or a provider-backed view at the loader boundary), the project model, an SDK
//! model, the importing file, and returns candidates with deterministic
//! ordering. No function here touches the filesystem: a directory the view does
//! not know is simply not a candidate.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::base_db::{DirAnswer, FsLoaderIo, InputView, SeamView, normalize_lexically};
use crate::index::memory::DirCache;
use crate::project::model::{ModuleModel, ProjectModel};
use crate::text::TextRange;

use super::packages::{PackageIndex, ResolutionIndex, split_package_subpath};
use super::sdk::SdkModel;
use super::target::ModuleTarget;

/// What a module specifier named.
///
/// Every *resolved* answer is a [`ModuleTarget`], so the kind of thing the
/// specifier named travels with the answer: a relative ladder yields the
/// established candidate files ([`ModuleTarget::File`]), an SDK declaration
/// yields the declaration file, and an installed `oh_modules` package yields
/// its directory ([`ModuleTarget::Directory`]) whose entry is still to be
/// resolved. A bare [`PathBuf`] never means two things, and a consumer obtains
/// the entry file with [`ModuleTarget::resolve_entry`] rather than by probing
/// the path itself (`docs/arkts-lsp-design.md`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportResolution {
    /// One or more resolved module targets, in priority order; the first entry
    /// is the selected one. A relative specifier reports every established
    /// candidate, a package or SDK specifier reports exactly one target.
    Found(Vec<ModuleTarget>),
    /// Could not be resolved; closest candidates for diagnostics.
    NotFound(Vec<PathBuf>),
    /// A language built-in (`import { ... } from 'xxx'` that is intrinsic).
    Builtin,
}

/// One resolution outcome plus what the candidate ladder could not establish.
///
/// A [`ImportResolution::NotFound`] lists the candidates the ladder tried, but
/// that list alone does not say whether every candidate was really probed: a
/// directory the view could not list answers each probe below it with "not a
/// file" while saying nothing about what is actually there. A caller that
/// turns the outcome into *published absence* (the loader) must check
/// [`unlistable`](Self::unlistable) first; a caller that only needs
/// diagnostics can use [`resolve_import_in`], which drops it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportProbe {
    pub resolution: Result<ImportResolution, ImportResolutionError>,
    /// Directories the view could not list while probing, in probe order and
    /// deduplicated. When non-empty, the candidates of a `NotFound` below any
    /// of them are not established absences.
    pub unlistable: Vec<PathBuf>,
    /// Whether the resolved answer is a legal import for the importing file
    /// under its declared module context. Only the bare-package
    /// branches set this; every other outcome is [`ImportLegality::Legal`].
    pub legality: ImportLegality,
}

impl ImportProbe {
    fn new(resolution: Result<ImportResolution, ImportResolutionError>) -> ImportProbe {
        ImportProbe {
            resolution,
            unlistable: Vec::new(),
            legality: ImportLegality::Legal,
        }
    }
}

/// Whether a resolved specifier is a **legal** import for the importing file
/// under its module configuration.
///
/// Resolution stays installation-keyed on purpose: the fixed-toolchain oracle
/// resolves an installed package no manifest declares, and requires
/// that navigation/explanation survive. Declaration legality is therefore a
/// second, explicit fact on the probe — the consumer decides whether to
/// diagnose it — and the direct-candidate/offer surfaces filter on the declared
/// set ([`crate::analysis::dependency_plan::DeclaredSurface`]).
///
/// This is an **intentional divergence** from the reference analyser, which
/// offers only declared packages but resolves any installed one. hapx
/// additionally reports the undeclared import, because the issue requires an
/// explicit dependency diagnostic instead of silently accepting a package the
/// module never declared.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ImportLegality {
    /// The specifier names a package this module configuration declares (or the
    /// file has no declared context at all).
    #[default]
    Legal,
    /// The package is installed and resolvable, but the importing module's
    /// manifest does not declare it.
    Undeclared {
        /// The importing module, when the file belongs to one.
        module: Option<String>,
        /// The package name the specifier's root spells.
        name: String,
    },
    /// The importing module declares the name but no installed entity answers
    /// it.
    DeclaredNotInstalled {
        /// The importing module, when the file belongs to one.
        module: Option<String>,
        /// The declared package name.
        name: String,
    },
}

/// The declared set a bare specifier is checked against.
///
/// [`Unrestricted`](Self::Unrestricted) is the detached case: a file in no
/// module and no package (`src/test`, a standalone file) has no declaration
/// context to test against, so resolution keeps its historical answer and no
/// dependency diagnostic is invented.
#[derive(Debug, Clone, Copy)]
pub enum ImportVisibility<'a> {
    /// No declared context: every installed package is legal.
    Unrestricted,
    /// A module's declared surface (or, inside a package, that package's own
    /// context).
    Declared {
        /// The importing module, when the file belongs to one.
        module: Option<&'a str>,
        /// The names the file may name.
        names: &'a BTreeSet<String>,
    },
}

/// The resolution context of one importing file: which package indexes answer
/// its bare specifiers and which declared set they are checked against.
#[derive(Debug, Clone, Copy)]
pub struct ImportContext<'a> {
    /// A setting already parsed from this request's immutable project inputs.
    /// Loaders may leave it absent and use the project owner's normal lookup.
    pub case_sensitive_check: Option<bool>,
    pub index: ResolutionIndex<'a>,
    pub visibility: ImportVisibility<'a>,
}

impl ImportVisibility<'_> {
    /// The declared root name of `specifier` (`top/sub` -> `top`), when the
    /// visibility has a declared set.
    fn declared_root<'a>(&'a self, specifier: &'a str) -> Option<(&'a str, Option<&'a str>)> {
        let ImportVisibility::Declared { module, names } = self else {
            return None;
        };
        let root = split_package_subpath(specifier)
            .map(|(name, _)| name)
            .unwrap_or(specifier);
        names.contains(root).then_some((root, *module))
    }

    /// The legality of a **found** installed package `name`.
    fn found(&self, specifier: &str) -> ImportLegality {
        let root = split_package_subpath(specifier)
            .map(|(name, _)| name)
            .unwrap_or(specifier);
        match self.declared_root(specifier) {
            Some(_) => ImportLegality::Legal,
            None => match self {
                ImportVisibility::Declared { module, .. } => ImportLegality::Undeclared {
                    module: module.map(str::to_string),
                    name: root.to_string(),
                },
                ImportVisibility::Unrestricted => ImportLegality::Legal,
            },
        }
    }

    /// The legality of a specifier the declared surface names but no installed
    /// entity answers.
    fn missing(&self, specifier: &str) -> ImportLegality {
        match self.declared_root(specifier) {
            Some((root, module)) => ImportLegality::DeclaredNotInstalled {
                module: module.map(str::to_string),
                name: root.to_string(),
            },
            None => ImportLegality::Legal,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportResolutionError {
    pub message: String,
}

impl ImportResolutionError {
    pub fn new(message: impl Into<String>) -> ImportResolutionError {
        ImportResolutionError {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ImportResolutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ImportResolutionError {}

/// [`resolve_import_in`] against the production filesystem provider.
///
/// Kept for the loader boundary and for callers outside the query path (the
/// frozen diagnostic stage resolves specifiers this way until it consumes
/// snapshot inputs); a query passes the snapshot's [`InputView`] instead.
pub fn resolve_import(
    project: &ProjectModel,
    sdk: &SdkModel,
    packages: &PackageIndex,
    specifier: &str,
    from_file: &Path,
    at: TextRange,
) -> Result<ImportResolution, ImportResolutionError> {
    resolve_import_in(
        &SeamView::new(&FsLoaderIo),
        project,
        sdk,
        packages,
        specifier,
        from_file,
        at,
    )
}

/// Resolve `specifier` imported from `from_file` (which belongs to
/// `project`), reading directory listings and manifests from `view`. `at` is
/// the byte range of the specifier for diagnostics.
///
/// Resolution rules (in order):
/// 1. relative specifiers (`.`, `..`) -> files under the importing
///    module's source root, trying `.ets`, `.ts`, `.d.ets`, `.d.ts`,
///    `index.*`, and `package.json`-less directory resolution;
/// 2. `@ohos/*` / `@kit.*` / SDK package names -> SDK declarations;
/// 3. anything else -> `oh_modules` and module dependencies.
///
/// Concretely:
/// 1. relative specifiers are joined onto the importing file's directory and
///    normalized lexically (no filesystem, no symlinks). The importing file
///    must belong to a module or its test sources, be an SDK declaration, be a module barrel, or
///    sit inside an indexed package ([`PackageIndex::package_for_file`]);
///    otherwise an [`ImportResolutionError`] is returned. A file inside an
///    indexed package is additionally bounded by that package's lexical root,
///    so a relative re-export of an installed copy cannot escape it; every
///    other file is bounded by the project root. Candidates are tried in
///    [`RELATIVE_SUFFIXES`] then [`INDEX_NAMES`] order; `Found` lists
///    *every* existing candidate in that order as a [`ModuleTarget::File`]
///    (the first entry is the selected file), `NotFound` lists the same
///    candidates for diagnostics.
/// 2. an SDK package (`sdk.resolve_target`) wins, then an `oh_modules` package
///    (`packages.resolve`), then a **sub-path of an installed package** — a
///    bare specifier whose package-name half the shared index knows is split
///    off and walked inside that package directory
///    ([`resolve_package_subpath`]), so `@ohos/pulltorefresh/index` reaches
///    `index.ets` the way hvigor does, while a missing package or a missing
///    sub-path still fails and `..` is refused, then a **workspace package** — a
///    module of this project whose `oh-package.json5` `name` is the specifier
///    ([`ProjectModel::workspace_package`]) — then the [`BUILTIN_SPECIFIERS`]
///    language modules.
/// 3. a package that is neither declared nor installed nor a workspace module
///    is `NotFound` with no candidates: there is no path worth suggesting.
///
/// # Workspace packages
///
/// A project whose `build-profile.json5` lists several modules normally
/// declares one module as a `file:../sibling` dependency of another. ohpm then
/// links the sibling under `oh_modules` **only when it actually installs**, so
/// a checked-out workspace routinely has no `oh_modules/@ohos/common` at all —
/// and until this branch existed, the specifier resolved nowhere while Zed
/// could still open the sibling's files.
///
/// The workspace branch resolves the name to the owning module through its
/// manifest rather than through a directory listing, then resolves that
/// module's **entry**: the module root's `oh-package.json5` `main` when it
/// names an existing file (the installed-package rule, reused verbatim through
/// [`package_entry_in`]), otherwise the lowercase [`INDEX_NAMES`] and then the
/// capitalized [`MODULE_BARREL_NAMES`] at the module root, and finally the same
/// two groups under the source root. The answer is a [`ModuleTarget::File`]:
/// the entry is a file of the workspace, already established by the ladder, so
/// a consumer resolves nothing further.
///
/// Priority is deliberate: a name that is *both* installed and a workspace
/// module resolves to the installed copy, because that is the copy the build
/// reads. Two modules declaring one name resolve to the smallest
/// `(module name, root)` pair (see [`ProjectModel::workspace_package`]), so the
/// answer is deterministic. A module whose manifest names nothing usable and
/// whose entry probes all miss is simply not a candidate for the name, and the
/// specifier falls through to the builtins and then to `NotFound`.
///
/// `at` is only meaningful to callers (it anchors diagnostics); resolution
/// itself is independent of it, and the half-open range invariant is asserted
/// in debug builds so a bad caller range fails tests instead of users.
pub fn resolve_import_in(
    view: &dyn InputView,
    project: &ProjectModel,
    sdk: &SdkModel,
    packages: &PackageIndex,
    specifier: &str,
    from_file: &Path,
    at: TextRange,
) -> Result<ImportResolution, ImportResolutionError> {
    resolve_import_probed_in(view, project, sdk, packages, specifier, from_file, at).resolution
}

/// [`resolve_import_in`] with the directories the ladder could not list.
///
/// Same rules, same outcome; the returned [`ImportProbe`] additionally says
/// which directories answered "I cannot tell". A caller must not publish a
/// `NotFound` candidate as an absent input when that list is non-empty (see
/// [`ImportProbe`]).
pub fn resolve_import_probed_in(
    view: &dyn InputView,
    project: &ProjectModel,
    sdk: &SdkModel,
    packages: &PackageIndex,
    specifier: &str,
    from_file: &Path,
    at: TextRange,
) -> ImportProbe {
    resolve_import_scoped_probed_in(
        view,
        project,
        sdk,
        ImportContext {
            case_sensitive_check: None,
            index: ResolutionIndex::single(packages),
            visibility: ImportVisibility::Unrestricted,
        },
        specifier,
        from_file,
        at,
    )
}

/// [`resolve_import_scoped_probed_in`] with the importing file's own
/// module/package resolution context.
///
/// `index` is the file's resolution context — a module's own index, or an
/// installed package's own roots plus the project-root hoisting namespace — and
/// `visibility` is the declared set its bare specifiers are checked against.
/// The resolution outcome is unchanged; the declared check only sets
/// [`ImportProbe::legality`], so navigation still works for an installed but
/// undeclared package while the offer surfaces filter on the declared set.
pub fn resolve_import_scoped_probed_in(
    view: &dyn InputView,
    project: &ProjectModel,
    sdk: &SdkModel,
    context: ImportContext<'_>,
    specifier: &str,
    from_file: &Path,
    at: TextRange,
) -> ImportProbe {
    let ImportContext {
        index,
        visibility,
        case_sensitive_check,
    } = context;
    debug_assert!(
        at.start() <= at.end(),
        "specifier range {at:?} must be half-open"
    );

    if specifier.is_empty() {
        return ImportProbe::new(Err(ImportResolutionError::new("empty import specifier")));
    }
    if is_relative(specifier) {
        // A project file must belong to a module or its test sources: a relative specifier outside
        // the source-root plan is an error the diagnostic stage reports. A file
        // **inside the SDK's declaration tree** is the one exception, and it
        // is not a loophole: the SDK is a self-contained declaration tree whose
        // own modules import each other relatively (`export { X } from
        // './arkui/LayoutAlgorithm'` is the shape every `@ohos.*` aggregator
        // uses), and the project-root guard exists to keep *project* code from
        // walking out of the workspace, which an SDK declaration cannot do.
        //
        // A project module's **own barrel** is the second: the workspace entry
        // a sibling package publishes sits at the module root (next to `src/`,
        // outside the source root), and its whole purpose is to re-export
        // relatively into the source root — DevEco's shared-library template
        // ships exactly `Index.ets` with `export { add } from
        // './src/main/ets/utils/Calc'`. The exception is **lexical**
        // ([`is_module_barrel`] compares paths against the module's own roots
        // and index names and probes nothing), so module ownership is still
        // decided without a read, and it is narrow: only a file that *is* one
        // of the module root's or source root's index/barrel spellings, never
        // an arbitrary file below a module root.
        //
        // A file **inside an indexed package** is the third: an installed
        // package's entry re-exports its own source files relatively
        // (`Index.ets` with `export { X } from './src/...'`), and an `ohpm`
        // install may link the package directory into `oh_modules` from
        // elsewhere, so the lexical entry path belongs to no module of this
        // project. [`PackageIndex::package_for_file`] answers the package
        // ownership lexically from the frozen index (no read), and the target
        // is then bounded by that package's root (see [`resolve_relative`]) so
        // `..` cannot walk out of the installed copy.
        //
        // The ownership question is the model's, not a path prefix spelled
        // here: a platform can declare several sibling roots (OpenHarmony and
        // HMS), and each of them is internal to the same SDK.
        let sdk_internal = sdk.owns_declaration_path(from_file);
        let module_owned = module_for_file(project, from_file).is_some();
        // The package that owns the importing file: the lexical context answer
        // when the scope knows it, else the historical index probe (an
        // unrestricted caller may pass any index).
        let package_root = index
            .owner
            .map(PathBuf::as_path)
            .or_else(|| index.primary.package_for_file(from_file));
        if !sdk_internal
            && !module_owned
            && !is_module_barrel(project, from_file)
            && !is_module_test_source(project, from_file)
            && package_root.is_none()
        {
            return ImportProbe::new(Err(ImportResolutionError::new(format!(
                "{} does not belong to any module",
                from_file.display()
            ))));
        }
        // A file legal only because it sits inside an installed package is
        // bounded by that package, not by the whole project.
        let package_bound = package_root.filter(|_| !module_owned && !sdk_internal);
        return resolve_relative(
            view,
            project,
            sdk,
            specifier,
            from_file,
            package_bound,
            case_sensitive_check.unwrap_or_else(|| project.case_sensitive_check(view)),
        );
    }
    let specifier_path = Path::new(specifier);
    if specifier_path.is_absolute() || specifier_path.has_root() {
        return ImportProbe::new(Err(ImportResolutionError::new(format!(
            "absolute import specifier {specifier} is not supported"
        ))));
    }
    if let Some(target) = sdk.resolve_target(specifier) {
        return ImportProbe::new(Ok(ImportResolution::Found(vec![target.clone()])));
    }
    if let Some(dir) = index.resolve(specifier) {
        let mut probe =
            ImportProbe::new(Ok(ImportResolution::Found(vec![ModuleTarget::Directory(
                dir.clone(),
            )])));
        probe.legality = visibility.found(specifier);
        return probe;
    }
    // A bare specifier may name a path *below* an installed package, scoped or
    // not (`@ohos/pulltorefresh/index`, `mylib/utils`). The shared index is
    // keyed by package **names**, so the exact-name probe above can never see
    // one; the name half is looked up there and the sub-path walked inside the
    // package directory ([`resolve_package_subpath`]). A package that is not
    // installed at all stays exactly as unresolvable as before — the branch
    // falls through and the specifier lands in `NotFound` like any missing
    // dependency.
    if let Some((name, subpath)) = split_package_subpath(specifier)
        && let Some(dir) = index.resolve(name)
    {
        let mut probe = resolve_package_subpath(
            view,
            dir,
            subpath,
            specifier,
            case_sensitive_check.unwrap_or_else(|| project.case_sensitive_check(view)),
        );
        if matches!(probe.resolution, Ok(ImportResolution::Found(_))) {
            probe.legality = visibility.found(specifier);
        }
        return probe;
    }
    if let Some(entry) = workspace_entry_of(view, project, specifier) {
        return ImportProbe::new(Ok(ImportResolution::Found(vec![ModuleTarget::File(entry)])));
    }
    if BUILTIN_SPECIFIERS.contains(&specifier) {
        return ImportProbe::new(Ok(ImportResolution::Builtin));
    }
    // Declared but no installed entity and no workspace sibling: an explicit
    // miss, never a fabricated symbol and never another module's
    // copy.
    let mut probe = ImportProbe::new(Ok(ImportResolution::NotFound(Vec::new())));
    probe.legality = visibility.missing(specifier);
    probe
}

/// The entry file a **workspace sibling module** publishes for `specifier`.
///
/// The module is the one whose `oh-package.json5` declares `specifier`
/// ([`ProjectModel::workspace_package`]); the entry is resolved in priority
/// order by [`workspace_entry_candidates`], each candidate probed through
/// `view`.
///
/// A module that is not a workspace package, or one whose every candidate
/// misses, answers `None` and leaves the caller's ladder unchanged.
fn workspace_entry_of(
    view: &dyn InputView,
    project: &ProjectModel,
    specifier: &str,
) -> Option<PathBuf> {
    let module = project.workspace_package(view, specifier)?;
    workspace_module_entry(view, module)
}

/// The entry file `module` publishes for its own package name.
///
/// [`workspace_entry_of`] is this after the specifier-to-module lookup; the
/// loader calls it directly once it knows which modules declare a package name
/// (`oh-package.json5`), so a workspace sibling's entry joins the load's
/// closure exactly as an installed package's entry does. The candidate ladder
/// is [`workspace_entry_candidates`], probed through `view`.
pub fn workspace_module_entry(view: &dyn InputView, module: &ModuleModel) -> Option<PathBuf> {
    let mut cache = DirCache::new();
    let mut probe = Probe::new(view, &mut cache);
    workspace_entry_candidates(view, module)
        .into_iter()
        .find(|candidate| probe.is_file(candidate))
}

/// Candidate entry files of a workspace sibling module, in priority order: the
/// package-shaped entry of the module root, the capitalized module barrel at
/// the module root, then the capitalized barrel at the source root.
///
/// The first group is [`package_entry_in`]'s answer for the module root, so a
/// sibling honors its own `main` exactly as an installed copy of it would
/// (DevEco's shared-library template writes `"main": "Index.ets"`, and a
/// library may equally write `"main": "./lib/entry.ets"`). The two barrel
/// groups are the template's own fallback: `Index.ets` sits at the module root
/// next to `src/`, so a sibling without a usable `main` is still reachable by
/// the one name its author published.
///
/// Every candidate is a pure function of the module's paths, and duplicates are
/// dropped in first-seen order (a module whose source root *is* its root would
/// otherwise name each barrel twice), so the sequence one module yields is
/// always the same sequence.
fn workspace_entry_candidates(view: &dyn InputView, module: &ModuleModel) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(entry) = package_entry_in(view, &module.root) {
        out.push(entry);
    }
    for root in [&module.root, &module.source_root] {
        for name in MODULE_BARREL_NAMES {
            let candidate = root.join(name);
            if !out.contains(&candidate) {
                out.push(candidate);
            }
        }
    }
    out
}

/// Test sources can import production code without inheriting its package
/// installation context. Keep this permission separate from module ownership:
/// resources and arbitrary files below a module root remain outside the plan.
fn is_module_test_source(project: &ProjectModel, from_file: &Path) -> bool {
    let file = normalize_lexically(from_file);
    project.modules.iter().any(|module| {
        [
            module.root.join("src/test"),
            module.root.join("src/ohosTest/ets"),
        ]
        .iter()
        .any(|root| file.starts_with(root))
    })
}

/// Candidate suffixes tried for relative resolution, in priority order.
pub const RELATIVE_SUFFIXES: &[&str] = &[".ets", ".ts", ".d.ets", ".d.ts"];

/// Directory-index names tried after [`RELATIVE_SUFFIXES`], in priority order.
pub const INDEX_NAMES: &[&str] = &["index.ets", "index.ts", "index.d.ets", "index.d.ts"];

/// Capitalized directory-index names: the barrel a **workspace sibling**
/// module publishes at its own root.
///
/// The DevEco shared-library template ships exactly this shape — an
/// `oh-package.json5` whose `main` is `Index.ets`, with `Index.ets` sitting at
/// the module root (next to `src/`) rather than inside the source root, and
/// re-exporting the module's public surface from `./src/main/ets/...`. It is
/// tried at the module root for that reason, and it is a *second* group rather
/// than a spelling added to [`INDEX_NAMES`] so the two casing conventions stay
/// distinguishable: lowercase `index.*` keeps meaning "the directory's index",
/// which is the one thing a relative import of a directory resolves to.
pub const MODULE_BARREL_NAMES: &[&str] = &["Index.ets", "Index.ts", "Index.d.ets", "Index.d.ts"];

/// The entry file of an installed package directory: the target of the
/// package's `oh-package.json5` `main` field when it names an existing file,
/// otherwise the first existing candidate in [`INDEX_NAMES`] order.
///
/// The manifest is parsed with the `json5` crate (HarmonyOS manifests are
/// JSON5). A missing, unreadable, malformed, non-string, empty, or
/// out-of-package `main` falls back to the index probe, as does a `main` that
/// names a path which does not exist (or resolves to no file). The fallback
/// keeps the previous behavior for packages that carry no usable manifest, and
/// a package without any entry still does not resolve.
///
/// # `main` containment and symlinks
///
/// The boundary `main` must respect is **lexical containment**: both the
/// package directory and the joined target are normalized textually
/// ([`normalize_lexically`], no filesystem access), and the target must start
/// with the normalized directory. That rejects `..` escapes and absolute
/// paths that leave the package, while accepting spellings that normalize
/// back inside (`./sub/../lib/Index.ets`, or an absolute spelling of the
/// package's own file) — the check is containment, not the spelling.
///
/// Symlinks are neither resolved nor rejected: the returned path is the
/// lexical candidate *inside* the package directory, exactly like every other
/// resolution path in this module (module identity is lexical, and `ohpm`
/// installs link package directories into a shared store — see
/// [`DirCache`](crate::index::memory::DirCache), whose entry kinds follow
/// symlinks). A `main` that is a symlink to a file outside the package
/// therefore resolves to the in-package link path, and reading that path
/// follows the link, which is the resolver-wide policy rather than a
/// `main`-specific one. A dangling symlink, a self-referential symlink, and a
/// symlink cycle are simply "not a file" and take the index probe (locked by
/// `package_entry_keeps_the_lexical_main_spelling_through_symlinks` and
/// `package_entry_treats_symlink_loops_as_unusable_main`).
pub fn package_entry(dir: &Path) -> Option<PathBuf> {
    package_entry_in(&SeamView::new(&FsLoaderIo), dir)
}

/// [`package_entry`] against an explicit input view.
///
/// The rule itself is the **shared** one (-A,
/// [`hapx_project::package::select_entry`]), verified against DevEco
/// 26.0.0.851: a non-empty `types` is authoritative and strict (a missing
/// `types` file makes the package unresolved), a non-`types` `main` wins when
/// it is not a `.js` bundle, a `.js` `main` is deferred behind the index
/// ladder, and a `main` naming a directory answers that directory's index.
/// This function is the path-returning compatibility wrapper; consumers that
/// need *why* an entry was chosen (or why none was) call
/// [`package_entry_result_in`].
pub fn package_entry_in(view: &dyn InputView, dir: &Path) -> Option<PathBuf> {
    package_entry_result_in(view, dir)
        .ok()
        .map(|entry| entry.analysis)
}

/// The typed entry answer of an installed package: the analysis file, the
/// runtime file and the rule that chose them, or the reason nothing was chosen.
pub fn package_entry_result_in(
    view: &dyn InputView,
    dir: &Path,
) -> Result<hapx_project::package::PackageEntry, hapx_project::package::EntryError> {
    use hapx_project::package::{EntryError, parse_package_entry_manifest, select_entry};
    let manifest_path = dir.join("oh-package.json5");
    // A manifest that is **present and unreadable** is a fact, not "declares
    // no entry": falling back to the index ladder would hide a corrupt
    // declaration.
    let manifest = match view.text(&manifest_path) {
        Some(text) => match parse_package_entry_manifest(&text, &manifest_path) {
            Ok(manifest) => Some(manifest),
            Err(error) => {
                return Err(EntryError::Corrupt {
                    detail: error.to_string(),
                });
            }
        },
        None => None,
    };
    let result = select_entry(manifest.as_ref(), dir, &|candidate| view.is_file(candidate));
    match result {
        // No manifest and no candidate: distinguish "the package directory is
        // not installed" from "installed but entryless". The probe only runs on
        // this failure path.
        Err(EntryError::Missing)
            if manifest.is_none() && view.answer_dir(dir) == crate::base_db::DirAnswer::Missing =>
        {
            Err(EntryError::NotInstalled)
        }
        other => other,
    }
}

/// Resolve the `subpath` of specifier `specifier` inside the installed package
/// directory `package_dir` (both from the **shared** [`PackageIndex`], never
/// from a per-package special case).
///
/// The candidate ladder is [`relative_candidates`] reused verbatim — the exact
/// path, then [`RELATIVE_SUFFIXES`], then [`INDEX_NAMES`] — which is what makes
/// `@ohos/pulltorefresh/index` reach `index.ets` and a directory sub-path reach
/// its own `index.*`, exactly like a relative import would inside the package.
///
/// Containment is decided **before** any probe: a sub-path with a `.` or `..`
/// segment is refused with an error (the diagnostics layer reports it as a
/// resolution failure; nothing is read), so an import cannot walk out of an
/// installed package, and every candidate below a clean sub-path is
/// structurally inside it.
///
/// A package specifier reports **exactly one** target (see the
/// [`resolve_import_in`] rules): the first established candidate as a
/// [`ModuleTarget::File`], because the ladder already established the file and
/// a named sub-path bypasses the entry manifest ([`package_entry_in`] stays
/// the rule for the bare package name). When no candidate is established the
/// outcome is `NotFound` carrying the probed candidates — a missing sub-path
/// keeps reporting the real 4001, and a directory the view could not list is
/// surfaced through [`ImportProbe::unlistable`] so no established absence is
/// published from an unanswerable probe.
///
/// `case_sensitive` is the project's `strictMode.caseSensitiveCheck`
/// ([`ProjectModel::case_sensitive_check`]): on, the sub-path segments are
/// established only if each names an entry the package directory really holds,
/// exactly like a relative specifier's own segments (see
/// [`Probe::spelled_exactly`]) — the sub-path is spelled by the same import
/// statement, so it is judged by the same rule.
///
/// [`ProjectModel::case_sensitive_check`]: crate::project::model::ProjectModel::case_sensitive_check
fn resolve_package_subpath(
    view: &dyn InputView,
    package_dir: &Path,
    subpath: &str,
    specifier: &str,
    case_sensitive: bool,
) -> ImportProbe {
    for segment in subpath.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return ImportProbe::new(Err(ImportResolutionError::new(format!(
                "package sub-path of '{specifier}' must stay inside the package"
            ))));
        }
    }
    let mut target = package_dir.to_path_buf();
    for segment in subpath.split('/') {
        target.push(segment);
    }
    let candidates = relative_candidates(&target);
    let mut cache = DirCache::new();
    let mut probe = Probe {
        view,
        cache: &mut cache,
        unlistable: Vec::new(),
        case_base: case_sensitive.then_some(package_dir),
    };
    let found = candidates
        .iter()
        .find(|candidate| probe.is_file(candidate))
        .cloned();
    let unlistable = std::mem::take(&mut probe.unlistable);
    let resolution = match found {
        Some(file) => Ok(ImportResolution::Found(vec![ModuleTarget::File(file)])),
        None => Ok(ImportResolution::NotFound(candidates)),
    };
    ImportProbe {
        resolution,
        unlistable,
        legality: ImportLegality::Legal,
    }
}

/// Language modules the toolchain provides without a declaration file, so an
/// import of one is neither a file nor a package.
pub const BUILTIN_SPECIFIERS: &[&str] = &["arkts"];

/// Whether `specifier` is a relative import (`./x`, `../x`, `.`, `..`).
pub fn is_relative(specifier: &str) -> bool {
    specifier == "."
        || specifier == ".."
        || specifier.starts_with("./")
        || specifier.starts_with("../")
}

/// Resolve a relative specifier against the importing file's directory.
///
/// The containment bound is two-sided: a project file is bounded by the project
/// root, and an SDK declaration is bounded by the SDK's declaration tree(s).
/// Asking only about the importing file would make an SDK declaration a key to
/// the filesystem — a declaration containing `export { X } from
/// '../../../../../../outside/util'` could read any file. Both sides must be
/// SDK-owned for the project-root bound to be lifted, so an SDK declaration may
/// cross between the platform's own sibling roots (OpenHarmony and HMS) but
/// never reach outside them. The ownership question is asked of the model's
/// [`SdkModel::owns_declaration_path`] rather than of one root path, because a
/// platform can declare several sibling trees.
///
/// `package_root` is `Some` when the importing file is legal *because* it sits
/// inside an indexed package ([`PackageIndex::package_for_file`]): the target
/// is then bounded by that package's lexical root rather than by the project
/// root, so a relative re-export inside an installed copy cannot climb out of
/// it. The SDK declaration tree keeps its own containment, and every other
/// file is bounded by the project root.
///
/// `case_sensitive` is the project's `strictMode.caseSensitiveCheck`
/// ([`ProjectModel::case_sensitive_check`]). When it is on, the candidates below
/// the importing file's directory are established only if every segment the
/// specifier spells is a directory entry the view really holds — see
/// [`Probe::spelled_exactly`].
///
/// [`SdkModel::owns_declaration_path`]: crate::resolution::sdk::SdkModel::owns_declaration_path
/// [`ProjectModel::case_sensitive_check`]: crate::project::model::ProjectModel::case_sensitive_check
fn resolve_relative(
    view: &dyn InputView,
    project: &ProjectModel,
    sdk: &SdkModel,
    specifier: &str,
    from_file: &Path,
    package_root: Option<&Path>,
    case_sensitive: bool,
) -> ImportProbe {
    let base_dir = normalize_lexically(from_file.parent().unwrap_or_else(|| Path::new("")));
    let target = normalize_lexically(&base_dir.join(specifier));
    // Both sides must be SDK-owned: the importing declaration and the target it
    // names. The importer-only test this replaces let an SDK declaration escape
    // its own trees.
    let sdk_internal = sdk.owns_declaration_path(from_file) && sdk.owns_declaration_path(&target);
    if let Some(root) = package_root {
        // The package root comes from the index as a joined path; normalize it
        // so a caller that passed a lexically noisy root still compares equal.
        let root = normalize_lexically(root);
        let source_in_package = normalize_lexically(from_file).starts_with(&root);
        if !source_in_package || !target.starts_with(&root) {
            return ImportProbe::new(Err(ImportResolutionError::new(format!(
                "relative import {specifier} escapes the package root {}",
                root.display()
            ))));
        }
    } else if !target.starts_with(&project.root) && !sdk_internal {
        return ImportProbe::new(Err(ImportResolutionError::new(format!(
            "relative import {specifier} escapes the project root {}",
            project.root.display()
        ))));
    }
    let candidates = relative_candidates(&target);
    let mut cache = DirCache::new();
    let mut probe = Probe {
        view,
        cache: &mut cache,
        unlistable: Vec::new(),
        case_base: case_sensitive.then_some(base_dir.as_path()),
    };
    let found: Vec<PathBuf> = candidates
        .iter()
        .filter(|candidate| probe.is_file(candidate))
        .cloned()
        .collect();
    let unlistable = std::mem::take(&mut probe.unlistable);
    let resolution = if found.is_empty() {
        Ok(ImportResolution::NotFound(candidates))
    } else {
        Ok(ImportResolution::Found(
            found.into_iter().map(ModuleTarget::File).collect(),
        ))
    };
    ImportProbe {
        resolution,
        unlistable,
        legality: ImportLegality::Legal,
    }
}

/// Candidate paths for a normalized relative target, in priority order: the
/// exact path, `<name><suffix>` for [`RELATIVE_SUFFIXES`], then
/// `<target>/<index>` for [`INDEX_NAMES`].
fn relative_candidates(target: &Path) -> Vec<PathBuf> {
    let mut out = Vec::with_capacity(1 + RELATIVE_SUFFIXES.len() + INDEX_NAMES.len());
    let candidates = std::iter::once(target.to_path_buf())
        .chain(
            RELATIVE_SUFFIXES
                .iter()
                .map(|suffix| append_suffix(target, suffix)),
        )
        .chain(INDEX_NAMES.iter().map(|index| target.join(index)));
    for candidate in candidates {
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    out
}

/// `<dir>/helper` + `.ets` -> `<dir>/helper.ets` (never `helper/.ets`).
fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    match path.file_name() {
        Some(file_name) => {
            let mut name = file_name.to_os_string();
            name.push(suffix);
            path.with_file_name(name)
        }
        None => path.to_path_buf(),
    }
}

/// The module owning `file`: the deepest `source_root` containing it, ties
/// broken by module name then root.
///
/// This mirrors [`ProjectModel::module_for_file`], which the project backend
/// owns; resolution keeps its own lookup so it stays usable (and testable)
/// from an explicitly constructed [`ProjectModel`].
fn module_for_file<'a>(project: &'a ProjectModel, file: &Path) -> Option<&'a ModuleModel> {
    let file = crate::text::normalize_path_spelling(file);
    let mut candidates: Vec<&ModuleModel> = project
        .modules
        .iter()
        .filter(|module| file.starts_with(&module.source_root))
        .collect();
    candidates.sort_by(|a, b| {
        depth(&b.source_root)
            .cmp(&depth(&a.source_root))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.root.cmp(&b.root))
    });
    candidates.into_iter().next()
}

fn depth(path: &Path) -> usize {
    path.components().count()
}

/// Whether `file` is a module **barrel**: a file at a module's own root or
/// source root whose name is one of the lowercase index or capitalized barrel
/// spellings.
///
/// This is the lexical exception the relative ladder makes for a file that
/// belongs to a module without living under its source root (see the caller).
/// It reads no input and probes nothing: the question is answered entirely from
/// `project`'s paths plus the two name lists, which is what keeps the
/// module-ownership error a *lexical* verdict
/// (`R1-NO-QUERY-IO`: "a lexically rejected specifier needs no probe").
///
/// The two lists are the ones the workspace-entry ladder probes
/// ([`INDEX_NAMES`] for the lowercase spellings, [`MODULE_BARREL_NAMES`] for
/// the capitalized ones). A module whose `main` names an arbitrarily-spelled
/// file at its root is therefore *not* covered: admitting it would need the
/// manifest, and a read on this path is exactly what the guard must not do.
fn is_module_barrel(project: &ProjectModel, file: &Path) -> bool {
    let Some(name) = file.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    if !INDEX_NAMES.contains(&name) && !MODULE_BARREL_NAMES.contains(&name) {
        return false;
    }
    let Some(parent) = file.parent() else {
        return false;
    };
    project
        .modules
        .iter()
        .any(|module| parent == module.root || parent == module.source_root)
}

/// Existence checks backed by a short-lived [`DirCache`].
///
/// Candidates share parents (`<target>`, `<target>/index.*`), so one cached
/// listing answers several probes. A directory the view does not know is not a
/// failure to report: nothing can be found there — but a directory the view
/// *could not* list is recorded, because its `false` answers establish
/// nothing.
struct Probe<'a> {
    view: &'a dyn InputView,
    cache: &'a mut DirCache,
    /// Directories the view could not list, in first-probed order.
    unlistable: Vec<PathBuf>,
    /// The directory a specifier was joined onto, when the project turns
    /// `strictMode.caseSensitiveCheck` on: the top of the range of path
    /// components the specifier itself spells. `None` carries no exact-spelling
    /// rule (the flag is off, or the probe belongs to a ladder whose segments
    /// come from a manifest or an index rather than from an import).
    case_base: Option<&'a Path>,
}

impl<'a> Probe<'a> {
    /// A probe with no exact-spelling rule: the segments of every candidate are
    /// the ones a manifest, an index or a lowercase constant spells, not the
    /// ones an import statement spells.
    fn new(view: &'a dyn InputView, cache: &'a mut DirCache) -> Probe<'a> {
        Probe {
            view,
            cache,
            unlistable: Vec::new(),
            case_base: None,
        }
    }

    /// Whether `path` is a file.
    ///
    /// Two observations decide it, and the newer one wins:
    ///
    /// * a **published file input** for this exact path
    ///   ([`InputView::holds_file`]) — the store read this path as a file, a
    ///   positive observation of its own name that outranks a listing read
    ///   before the file existed (`R1-PUBLISHED-FILE-VS-LISTING`);
    /// * otherwise the parent's listing, the store's observation of every name
    ///   inside that directory.
    ///
    /// A directory the view could not list records itself in `unlistable` and
    /// answers `false` (nothing can be found through an unreadable directory);
    /// the caller must consult [`unlistable`](Self::unlistable) before reading
    /// that `false` as absence. An `Unavailable` parent therefore stays "cannot
    /// tell" even for a path the store did publish, which is the F1 boundary
    /// (only the listing can connect a specifier to a file below it).
    ///
    /// An `Unknown` parent — a frozen view with no layer and no provider to ask
    /// — is not a store answer at all, so the **overlay** still decides: an open
    /// document below a directory nothing has listed is reachable, while a
    /// directory the store *proved* missing (`Missing`) blocks every path below
    /// it and a published file input alone does not connect a specifier to a
    /// file below an `Unavailable` parent (the loader's unlistable case). That
    /// is what lets two open buffers import each other before any load has
    /// listed their folder.
    ///
    /// When [`case_base`](Self::case_base) is set, the exact-spelling rule runs
    /// **first** ([`spelled_exactly`]): a candidate whose specifier-derived
    /// segments no directory really holds is not established, whatever the host
    /// filesystem answers for the joined spelling.
    fn is_file(&mut self, path: &Path) -> bool {
        if let Some(base) = self.case_base
            && !self.spelled_exactly(path, base)
        {
            return false;
        }
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return false;
        };
        let Some(name) = name.to_str() else {
            return false;
        };
        let (found, unlistable) = match self.cache.get(parent) {
            Some(listing) => Self::listed_candidate(self.view, listing, path, name),
            None => match self.cache.read_answer(self.view, parent) {
                DirAnswer::Listed(listing) => {
                    Self::listed_candidate(self.view, &listing, path, name)
                }
                DirAnswer::Missing => (false, false),
                DirAnswer::Unavailable(_) => (false, true),
                DirAnswer::Unknown => (self.view.holds_document(path), true),
            },
        };
        if unlistable {
            self.record_unlistable(parent);
        }
        found
    }

    /// The listing's own file verdict and whether a dropped candidate remains
    /// unknown. Both cached and newly observed listings use the same rule.
    fn listed_candidate(
        view: &dyn InputView,
        listing: &crate::base_db::DirListing,
        path: &Path,
        name: &str,
    ) -> (bool, bool) {
        let found = listing.has_file(name) || view.holds_file(path);
        (found, !found && listing.truncated())
    }

    /// Record `dir` as one the probe could not fully answer, once.
    fn record_unlistable(&mut self, dir: &Path) {
        if !self.unlistable.iter().any(|held| held == dir) {
            self.unlistable.push(dir.to_path_buf());
        }
    }

    /// Whether every component of `path` that the specifier spelled names an
    /// entry the view's listing for its parent really holds, spelled exactly.
    ///
    /// This is what `strictMode.caseSensitiveCheck` means, and it is the one
    /// question the ordinary probe cannot answer: [`is_file`](Self::is_file)
    /// compares the candidate's **last** component against the parent listing,
    /// but the *intermediate* directories are only ever opened, never compared.
    /// A host whose filesystem answers a wrongly-cased directory — macOS's
    /// default APFS/HFS+ volume is case-insensitive — therefore makes
    /// `../routerModule` reach `RouterModule/index.ets`, and the import hvigor
    /// refuses as 00309003 resolves here. Reading the directory entry names and
    /// comparing them is the only evidence that survives such a host, so that is
    /// what this does: for each segment, the listing of the directory above it
    /// decides whether the name is there at all.
    ///
    /// The range judged is the one the **specifier** controls, which is not
    /// simply "below `base`": a `..` segment climbs out of the directory the
    /// specifier was joined onto, so the range starts at the deepest directory
    /// the candidate and the base still spell identically and covers every
    /// component after it. The components before that point are the model's own
    /// — established when discovery read them — and re-judging them here would
    /// report a manifest's spelling as an import error.
    ///
    /// Two deliberate limits:
    ///
    /// * A directory the view could not list is **not** a verdict. Without the
    ///   listing the rule has nothing to compare against, so this answers
    ///   `true` and the ordinary probe decides — recording the directory as
    ///   `unlistable` when it cannot answer either. The rule can therefore only
    ///   make resolution stricter where the project's own listings can prove
    ///   the spelling, never stricter on a directory nobody could read.
    /// * A segment that is not a plain name (a `.`, a `..` that survived
    ///   normalization, a root or a prefix) is navigation rather than a name,
    ///   so nothing is judged for it.
    fn spelled_exactly(&mut self, path: &Path, base: &Path) -> bool {
        // The deepest directory both spellings still name identically.
        let mut shared = PathBuf::new();
        for (component, own) in path.components().zip(base.components()) {
            if component != own {
                break;
            }
            shared.push(component.as_os_str());
        }
        let Ok(rest) = path.strip_prefix(&shared) else {
            return true;
        };
        let mut dir = shared;
        for component in rest.components() {
            let std::path::Component::Normal(name) = component else {
                return true;
            };
            let Some(name) = name.to_str() else {
                return false;
            };
            match self.segment_refuted(&dir, name) {
                // The name is not an entry of `dir`: the segment is not spelled
                // exactly, so nothing below it is established.
                Some(true) => return false,
                Some(false) => {}
                // The view could not list `dir`. Nothing below an unreadable
                // directory can be judged either, so the rule makes no claim at
                // all and the ordinary probe decides.
                None => return true,
            }
            dir.push(name);
        }
        true
    }

    /// The exact-spelling verdict for one segment: whether the view's answer
    /// for `dir` establishes that `name` is **not** one of its entries.
    ///
    /// `None` — no claim — only for a directory no layer of the view answered
    /// at all. That is the state an open document below an unlisted folder lives
    /// in, and refusing it here would break the overlay the ordinary probe
    /// deliberately honors. Every other answer is decided the way the ordinary
    /// probe itself decides it, so the two cannot disagree about what a
    /// directory means:
    ///
    /// * a **listing** is the evidence this rule exists to read;
    /// * a directory the view **proved is not one** holds no entries at all,
    ///   which the probe also answers `false` for;
    /// * a directory the view **could not read** is recorded as `unlistable` —
    ///   the probe's own discipline — so the candidate is neither established
    ///   nor published as an absent file the load never proved absent.
    fn segment_refuted(&mut self, dir: &Path, name: &str) -> Option<bool> {
        // Exact-spelling probes revisit ancestors for every suffix candidate.
        // A cached listing is immutable: borrow it instead of cloning all its
        // entry paths for each component. Misses retain the structured answer
        // and retry policy of the shared directory cache.
        if let Some(listing) = self.cache.get(dir) {
            return Some(!listing.has_entry(name));
        }
        match self.cache.read_answer(self.view, dir) {
            DirAnswer::Listed(listing) => Some(!listing.has_entry(name)),
            DirAnswer::Missing => Some(true),
            DirAnswer::Unavailable(_) => {
                self.record_unlistable(dir);
                Some(true)
            }
            DirAnswer::Unknown => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::base_db::{DirListing, Inputs, LayeredView, MemLoaderIo};
    use crate::project::SdkVersions;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    fn project(root: &str) -> ProjectModel {
        ProjectModel {
            effective: Default::default(),
            root: PathBuf::from(root),
            workspace_uri: crate::text::path_to_uri(Path::new(root)),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: PathBuf::from(root),
                source_root: PathBuf::from(root).join("src/main/ets"),
                language: crate::text::LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: vec![PathBuf::from(root).join("oh_modules")],
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "test".to_string(),
        }
    }

    fn file(name: &str) -> PathBuf {
        PathBuf::from("/p/src/main/ets").join(name)
    }

    /// One hermetic project: a main file importing `./helper` and `mylib`.
    fn fixture() -> MemLoaderIo {
        let io = MemLoaderIo::new();
        io.add_file(file("main.ets"), "")
            .add_file(file("helper.ets"), "")
            .add_file("/p/oh_modules/mylib/index.ets", "")
            .add_file(
                "/p/oh_modules/manifested/oh-package.json5",
                "{ main: './lib/entry.ets' }",
            )
            .add_file("/p/oh_modules/manifested/lib/entry.ets", "");
        io
    }

    fn find(view: &dyn InputView, specifier: &str) -> ImportResolution {
        let project = project("/p");
        let packages = PackageIndex::scan_from(view, &[PathBuf::from("/p/oh_modules")]);
        resolve_import_in(
            view,
            &project,
            &SdkModel::empty(),
            &packages,
            specifier,
            &file("main.ets"),
            TextRange::empty(0u32.into()),
        )
        .expect("resolution")
    }

    #[test]
    fn a_provider_backed_view_resolves_relative_and_package_specifiers() {
        let io = fixture();
        let view = SeamView::new(&io);
        assert_eq!(
            find(&view, "./helper"),
            ImportResolution::Found(vec![ModuleTarget::File(file("helper.ets"))])
        );
        match find(&view, "mylib") {
            ImportResolution::Found(targets) => {
                let target = targets.first().expect("one package target");
                assert_eq!(
                    target.as_directory(),
                    Some(Path::new("/p/oh_modules/mylib"))
                );
                assert_eq!(
                    target.resolve_entry(&view),
                    Some(PathBuf::from("/p/oh_modules/mylib/index.ets"))
                );
            }
            other => panic!("expected a resolved package target, got {other:?}"),
        }
    }

    #[test]
    fn frozen_inputs_answer_the_same_resolution_without_touching_the_provider() {
        let io = fixture();
        let view = SeamView::new(&io);
        let packages = PackageIndex::scan_from(&view, &[PathBuf::from("/p/oh_modules")]);
        // The gather step a loader performs: resolve through the provider so
        // every directory and manifest the resolution reads lands in the memo.
        let relative = find(&view, "./helper");
        let package = find(&view, "mylib");
        let manifest_entry = match &package {
            ImportResolution::Found(targets) => targets
                .first()
                .and_then(|target| target.resolve_entry(&view)),
            other => panic!("expected a resolved package target, got {other:?}"),
        };
        let manifested_entry = package_entry_in(&view, Path::new("/p/oh_modules/manifested"));
        let mut inputs = Inputs::new();
        for (path, text) in view.memo().texts() {
            inputs.set_file_text(&path, text, None, None);
        }
        for (path, listing) in view.memo().dirs() {
            inputs.set_dir(&path, listing);
        }
        let reads_before = io.read_count();

        let project = project("/p");
        let packages_from_inputs =
            PackageIndex::scan_from(&inputs, &[PathBuf::from("/p/oh_modules")]);
        assert_eq!(packages, packages_from_inputs);
        assert_eq!(
            resolve_import_in(
                &inputs,
                &project,
                &SdkModel::empty(),
                &packages_from_inputs,
                "./helper",
                &file("main.ets"),
                TextRange::empty(0u32.into()),
            ),
            Ok(relative)
        );
        assert_eq!(
            resolve_import_in(
                &inputs,
                &project,
                &SdkModel::empty(),
                &packages_from_inputs,
                "mylib",
                &file("main.ets"),
                TextRange::empty(0u32.into()),
            ),
            Ok(package)
        );
        assert_eq!(
            package_entry_in(&inputs, Path::new("/p/oh_modules/mylib")),
            manifest_entry
        );
        assert_eq!(
            package_entry_in(&inputs, Path::new("/p/oh_modules/manifested")),
            manifested_entry,
            "the manifest text is an input, not a read"
        );
        assert_eq!(
            manifested_entry,
            Some(PathBuf::from("/p/oh_modules/manifested/lib/entry.ets"))
        );
        assert_eq!(
            io.read_count(),
            reads_before,
            "frozen inputs must not consult the provider"
        );
    }

    #[test]
    fn a_missing_dependency_is_not_found_and_never_panics() {
        let io = MemLoaderIo::new();
        io.add_file(file("main.ets"), "");
        let view = SeamView::new(&io);
        let resolution = find(&view, "./gone");
        assert!(matches!(resolution, ImportResolution::NotFound(_)));
        assert_eq!(
            package_entry_in(&view, Path::new("/p/oh_modules/absent")),
            None
        );
        // A manifest that is present and unreadable is a fact, not "declares
        // no entry": it does not fall back to the index ladder.
        io.add_file("/p/oh_modules/broken/index.ets", "")
            .add_dir("/p/oh_modules/broken-with-main")
            .add_file(
                "/p/oh_modules/broken-with-main/oh-package.json5",
                "{ main: 1 }",
            )
            .add_file("/p/oh_modules/broken-with-main/index.ets", "");
        assert_eq!(
            package_entry_in(&view, Path::new("/p/oh_modules/broken-with-main")),
            None
        );
    }

    /// The shape: installed scoped package `@ohos/pulltorefresh`
    /// with its root `index.ets`, a nested source file and an indexable
    /// sub-directory, plus an unscoped `mylib` exposing a below-root path.
    fn scoped_fixture() -> MemLoaderIo {
        let io = MemLoaderIo::new();
        io.add_file(file("main.ets"), "")
            .add_file("/p/oh_modules/@ohos/pulltorefresh/index.ets", "")
            .add_file(
                "/p/oh_modules/@ohos/pulltorefresh/src/main/ets/Refresh.ets",
                "",
            )
            .add_file("/p/oh_modules/@ohos/pulltorefresh/subdir/index.ets", "")
            .add_file("/p/oh_modules/mylib/utils/helper.ets", "");
        io
    }

    /// Success + boundary batch: every legal sub-path spelling of an installed
    /// package resolves to exactly one established file, while the bare names
    /// keep answering the package directory (the pre-split behavior).
    #[test]
    fn legal_sub_paths_of_installed_packages_resolve_to_files() {
        let io = scoped_fixture();
        let view = SeamView::new(&io);
        for (specifier, expected) in [
            // The exact sample location: `@ohos/pulltorefresh/index` names
            // the root `index.ets` through the file-suffix rung.
            (
                "@ohos/pulltorefresh/index",
                "/p/oh_modules/@ohos/pulltorefresh/index.ets",
            ),
            // A deeper scoped sub-path, spelled exactly.
            (
                "@ohos/pulltorefresh/src/main/ets/Refresh",
                "/p/oh_modules/@ohos/pulltorefresh/src/main/ets/Refresh.ets",
            ),
            // A directory sub-path reaches its own `index.*` (the
            // `INDEX_NAMES` rung of the shared candidate ladder).
            (
                "@ohos/pulltorefresh/subdir",
                "/p/oh_modules/@ohos/pulltorefresh/subdir/index.ets",
            ),
            // Same semantics unscoped — the defect never cared about scope.
            ("mylib/utils/helper", "/p/oh_modules/mylib/utils/helper.ets"),
        ] {
            match find(&view, specifier) {
                ImportResolution::Found(targets) => assert_eq!(
                    targets,
                    vec![ModuleTarget::File(PathBuf::from(expected))],
                    "a package specifier reports exactly one established file, {specifier}"
                ),
                other => panic!("{specifier} should resolve to a file, got {other:?}"),
            }
        }
        // The bare names are unchanged: each still answers its indexed
        // directory, whose entry the consumer resolves separately.
        match find(&view, "@ohos/pulltorefresh") {
            ImportResolution::Found(targets) => assert_eq!(
                targets.first().and_then(|t| t.as_directory()),
                Some(Path::new("/p/oh_modules/@ohos/pulltorefresh"))
            ),
            other => panic!("the bare scoped name still resolves, got {other:?}"),
        }
        // A near-miss casing stays a miss: `Index` is not the file the
        // package carries, and the candidate ladder is case-exact like the
        // project's `caseSensitiveCheck=true` (the legal/near-legal pair).
        match find(&view, "@ohos/pulltorefresh/Index") {
            ImportResolution::NotFound(candidates) => {
                assert!(!candidates.is_empty(), "the probed ladder is reported");
                assert_eq!(
                    candidates.first(),
                    Some(&PathBuf::from("/p/oh_modules/@ohos/pulltorefresh/Index")),
                    "the first candidate is exactly what the specifier named"
                );
            }
            other => panic!("a casing near-miss must stay unresolved, got {other:?}"),
        }
    }

    /// Failure batch: a package that is not installed and a sub-path an
    /// installed package does not carry both keep reporting the real miss —
    /// the fix must not turn absence into success.
    #[test]
    fn missing_packages_and_missing_sub_paths_still_fail() {
        let io = scoped_fixture();
        let view = SeamView::new(&io);
        // Missing package: no candidates, exactly like before this branch.
        assert_eq!(
            find(&view, "@ohos/absent/index"),
            ImportResolution::NotFound(Vec::new()),
            "an uninstalled scoped package is not made resolvable by a sub-path"
        );
        assert_eq!(
            find(&view, "absent/index"),
            ImportResolution::NotFound(Vec::new()),
            "the unscoped spelling behaves identically"
        );
        // Installed package, missing sub-path: NotFound carrying the probed
        // ladder, so the diagnostic and the loader's absence publication
        // stay truthful.
        match find(&view, "@ohos/pulltorefresh/nothere") {
            ImportResolution::NotFound(candidates) => {
                assert_eq!(
                    candidates.first(),
                    Some(&PathBuf::from("/p/oh_modules/@ohos/pulltorefresh/nothere")),
                );
                assert!(
                    candidates.contains(&PathBuf::from(
                        "/p/oh_modules/@ohos/pulltorefresh/nothere/index.ets"
                    )),
                    "the directory-index rung is probed too"
                );
            }
            other => panic!("a missing sub-path must stay unresolved, got {other:?}"),
        }
    }

    /// Failure batch: path traversal is refused before any probe, so a
    /// sub-path can never read outside the installed package directory, and
    /// degenerate spellings never resolve either.
    #[test]
    fn package_sub_paths_cannot_traverse_outside_the_package() {
        let io = scoped_fixture();
        io.add_file("/p/secret.ets", "");
        let view = SeamView::new(&io);
        let packages = PackageIndex::scan_from(&view, &[PathBuf::from("/p/oh_modules")]);
        let project = project("/p");
        let resolved = |specifier: &str| {
            resolve_import_in(
                &view,
                &project,
                &SdkModel::empty(),
                &packages,
                specifier,
                &file("main.ets"),
                TextRange::empty(0u32.into()),
            )
        };
        // `..` and `.` segments are refused outright, before any probe.
        for specifier in [
            "@ohos/pulltorefresh/../../secret",
            "@ohos/pulltorefresh/../index.ets",
            "mylib/../@ohos/pulltorefresh/index.ets",
            "@ohos/pulltorefresh/./index.ets",
        ] {
            let err = match resolved(specifier) {
                Ok(resolution) => panic!("{specifier} must not resolve, got {resolution:?}"),
                Err(err) => err,
            };
            assert!(
                err.message.contains("must stay inside the package"),
                "{specifier}: {err}"
            );
        }
        // Degenerate empty-segment spellings never reach a file either (the
        // splitter declines them, so the ladder keeps its honest miss).
        for specifier in ["@ohos/pulltorefresh//index.ets", "mylib//utils/helper.ets"] {
            assert!(
                !matches!(resolved(specifier), Ok(ImportResolution::Found(_))),
                "{specifier} must not resolve"
            );
        }
    }

    /// Failure batch (honest probe): a package directory the view cannot list
    /// yields `unlistable`, so a `NotFound` below it is never an established
    /// absence the loader may publish.
    #[test]
    fn an_unlistable_package_directory_is_reported_not_published() {
        let io = scoped_fixture();
        io.fail("/p/oh_modules/@ohos/pulltorefresh", "unreadable");
        let view = SeamView::new(&io);
        let probe = resolve_import_probed_in(
            &view,
            &project("/p"),
            &SdkModel::empty(),
            &PackageIndex::scan_from(&view, &[PathBuf::from("/p/oh_modules")]),
            "@ohos/pulltorefresh/index",
            &file("main.ets"),
            TextRange::empty(0u32.into()),
        );
        assert!(
            matches!(probe.resolution, Ok(ImportResolution::NotFound(_))),
            "{:?}",
            probe.resolution
        );
        assert!(
            !probe.unlistable.is_empty(),
            "the un-readable listing must surface, not masquerade as absence"
        );
    }

    /// Frozen-input batch: a sub-path resolution gathered through the
    /// provider replays identically from frozen inputs with zero provider
    /// reads — the new ladder reads nothing the gather step did not capture.
    #[test]
    fn a_sub_path_resolution_replays_from_frozen_inputs() {
        let io = scoped_fixture();
        let view = SeamView::new(&io);
        let packages = PackageIndex::scan_from(&view, &[PathBuf::from("/p/oh_modules")]);
        let project = project("/p");
        let first = resolve_import_in(
            &view,
            &project,
            &SdkModel::empty(),
            &packages,
            "@ohos/pulltorefresh/index",
            &file("main.ets"),
            TextRange::empty(0u32.into()),
        )
        .expect("resolves");
        let mut inputs = Inputs::new();
        for (path, text) in view.memo().texts() {
            inputs.set_file_text(&path, text, None, None);
        }
        for (path, listing) in view.memo().dirs() {
            inputs.set_dir(&path, listing);
        }
        let reads_before = io.read_count();
        assert_eq!(
            resolve_import_in(
                &inputs,
                &project,
                &SdkModel::empty(),
                &PackageIndex::scan_from(&inputs, &[PathBuf::from("/p/oh_modules")]),
                "@ohos/pulltorefresh/index",
                &file("main.ets"),
                TextRange::empty(0u32.into()),
            ),
            Ok(first)
        );
        assert_eq!(
            io.read_count(),
            reads_before,
            "frozen inputs must not consult the provider"
        );
    }

    // ------------------------------------------ strictMode.caseSensitiveCheck

    /// The project's own `build-profile.json5`, spelled the way DevEco writes
    /// it (`app.products[].buildOption.strictMode`) and published as a **file
    /// input** — which is what a load's snapshot holds and what
    /// [`InputView::held_text`] reads without touching a provider.
    fn publish_build_profile(inputs: &mut Inputs, root: &str, case_sensitive_check: bool) {
        let text = format!(
            "{{\n  \"modules\": [],\n  \"app\": {{\n    \"products\": [\n      {{\n        \
             \"name\": \"default\",\n        \"buildOption\": {{\n          \
             \"strictMode\": {{ \"caseSensitiveCheck\": {case_sensitive_check} }}\n        \
             }}\n      }}\n    ]\n  }}\n}}\n"
        );
        inputs.set_file(
            &Path::new(root).join("build-profile.json5"),
            Arc::from(text),
            None,
            None,
        );
    }

    /// `<dir>` listing `names` as directories and no files.
    fn listing_of(dir: &str, names: &[&str]) -> DirListing {
        let dirs = names
            .iter()
            .map(|name| PathBuf::from(dir).join(name))
            .collect();
        DirListing::new(Vec::new(), dirs, Vec::new())
    }

    /// `<dir>` listing `names` as files and no directories.
    fn files_of(dir: &str, names: &[&str]) -> DirListing {
        let files = names
            .iter()
            .map(|name| PathBuf::from(dir).join(name))
            .collect();
        DirListing::new(files, Vec::new(), Vec::new())
    }

    /// The shape in miniature: the sample `sampleFeatureE` layout, with
    /// the real spellings **and** the listings a case-insensitive host answers
    /// for the wrongly-cased spellings.
    ///
    /// `RouterModule/index.ets` and `home/Util/UtilTools.ets` are the real
    /// entries. `routerModule/` and `home/util/` are what macOS answers when a
    /// specifier asks for them — `read_dir` succeeds there and echoes the
    /// spelling the caller used. Publishing those listings is what makes this
    /// fixture the bug rather than a restatement of it: without the
    /// exact-spelling rule the ladder opens the mis-cased directory, finds the
    /// exact file name inside it, and resolves the import hvigor refuses.
    fn case_store(case_sensitive_check: bool) -> Inputs {
        let mut inputs = Inputs::new();
        publish_build_profile(&mut inputs, "/p", case_sensitive_check);
        // The importing files and the real entries.
        for source in [
            file("pages/Index.ets"),
            file("home/pages/HomePage.ets"),
            file("RouterModule/index.ets"),
            file("home/Util/UtilTools.ets"),
        ] {
            inputs.set_file(&source, Arc::from(""), None, None);
        }
        // The real directory entries, spelled as the project holds them.
        inputs.set_dir(
            &PathBuf::from("/p/src/main/ets"),
            listing_of("/p/src/main/ets", &["RouterModule", "home", "pages"]),
        );
        inputs.set_dir(
            &PathBuf::from("/p/src/main/ets/RouterModule"),
            files_of("/p/src/main/ets/RouterModule", &["index.ets"]),
        );
        inputs.set_dir(
            &PathBuf::from("/p/src/main/ets/home"),
            listing_of("/p/src/main/ets/home", &["Util", "pages"]),
        );
        inputs.set_dir(
            &PathBuf::from("/p/src/main/ets/home/Util"),
            files_of("/p/src/main/ets/home/Util", &["UtilTools.ets"]),
        );
        inputs.set_dir(
            &PathBuf::from("/p/src/main/ets/pages"),
            files_of("/p/src/main/ets/pages", &["Index.ets"]),
        );
        inputs.set_dir(
            &PathBuf::from("/p/src/main/ets/home/pages"),
            files_of("/p/src/main/ets/home/pages", &["HomePage.ets"]),
        );
        // What a case-insensitive host answers for the two mis-cased spellings.
        inputs.set_dir(
            &PathBuf::from("/p/src/main/ets/routerModule"),
            files_of("/p/src/main/ets/routerModule", &["index.ets"]),
        );
        inputs.set_dir(
            &PathBuf::from("/p/src/main/ets/home/util"),
            files_of("/p/src/main/ets/home/util", &["UtilTools.ets"]),
        );
        inputs
    }

    /// Every wrongly-cased import the sample reports, with the file that spells
    /// it: one level up, two levels up, and a two-segment sub-path.
    const CASE_MISSES: &[(&str, &str)] = &[
        // `pages/Index.ets`: the directory's `R` is spelled lowercase.
        ("pages/Index.ets", "../routerModule"),
        // `home/pages/HomePage.ets`: the same directory, one level deeper, so
        // the specifier climbs with `../..`.
        ("home/pages/HomePage.ets", "../../routerModule"),
        // `home/pages/HomePage.ets`: the directory's `U` is spelled lowercase.
        ("home/pages/HomePage.ets", "../util/UtilTools"),
        // A `..` that climbs back down through the importer's own directory
        // names the same mis-cased target by another spelling.
        ("pages/Index.ets", "../pages/../routerModule"),
    ];

    /// The exact spellings of the same targets.
    const CASE_HITS: &[(&str, &str)] = &[
        ("pages/Index.ets", "../RouterModule"),
        ("home/pages/HomePage.ets", "../../RouterModule"),
        ("home/pages/HomePage.ets", "../Util/UtilTools"),
        ("pages/Index.ets", "../pages/../RouterModule"),
    ];

    fn resolve_in_store(inputs: &Inputs, from: &str, specifier: &str) -> ImportResolution {
        let packages = PackageIndex::scan_from(inputs, &[PathBuf::from("/p/oh_modules")]);
        resolve_import_in(
            inputs,
            &project("/p"),
            &SdkModel::empty(),
            &packages,
            specifier,
            &file(from),
            TextRange::empty(0u32.into()),
        )
        .expect("resolution")
    }

    /// Success: with `caseSensitiveCheck` on, the exact spellings still resolve,
    /// including the multi-segment and the `..`-climbing ones.
    #[test]
    fn exact_spellings_resolve_with_case_sensitive_check_on() {
        let inputs = case_store(true);
        for (from, specifier) in CASE_HITS {
            match resolve_in_store(&inputs, from, specifier) {
                ImportResolution::Found(targets) => assert!(
                    targets
                        .iter()
                        .all(|target| matches!(target, ModuleTarget::File(_))),
                    "{specifier} from {from} must resolve to files, got {targets:?}"
                ),
                other => panic!("{specifier} from {from} should resolve, got {other:?}"),
            }
        }
        // The selected file is the real one, not a mis-cased twin: the fixture
        // publishes both directories, so only the exact spelling can be right.
        match resolve_in_store(&inputs, "pages/Index.ets", "../RouterModule") {
            ImportResolution::Found(targets) => assert_eq!(
                targets.first(),
                Some(&ModuleTarget::File(file("RouterModule/index.ets")))
            ),
            other => panic!("expected the real index, got {other:?}"),
        }
        match resolve_in_store(&inputs, "home/pages/HomePage.ets", "../Util/UtilTools") {
            ImportResolution::Found(targets) => assert_eq!(
                targets.first(),
                Some(&ModuleTarget::File(file("home/Util/UtilTools.ets")))
            ),
            other => panic!("expected the real utility, got {other:?}"),
        }
    }

    /// The regression itself: with `caseSensitiveCheck` on, a specifier whose
    /// directory segments are mis-cased does **not** resolve, even though the
    /// view holds a listing for the mis-cased spelling — which is exactly what
    /// a case-insensitive filesystem answers, and exactly what made the
    /// sample's imports invisible.
    #[test]
    fn mis_cased_segments_do_not_resolve_with_case_sensitive_check_on() {
        let inputs = case_store(true);
        for (from, specifier) in CASE_MISSES {
            match resolve_in_store(&inputs, from, specifier) {
                ImportResolution::NotFound(candidates) => assert!(
                    !candidates.is_empty(),
                    "{specifier} from {from}: the probed ladder is reported"
                ),
                other => panic!(
                    "{specifier} from {from} must not resolve with \
                     caseSensitiveCheck on, got {other:?}"
                ),
            }
        }
        // The reported ladder is the ordinary one, unchanged: the rule refuses
        // to *establish* a candidate, it does not hide what was probed.
        match resolve_in_store(&inputs, "pages/Index.ets", "../routerModule") {
            ImportResolution::NotFound(candidates) => {
                assert_eq!(
                    candidates.first(),
                    Some(&PathBuf::from("/p/src/main/ets/routerModule")),
                    "the first candidate is exactly what the specifier named"
                );
                assert!(
                    candidates.contains(&PathBuf::from("/p/src/main/ets/routerModule/index.ets")),
                    "the directory-index rung is probed too: {candidates:?}"
                );
            }
            other => panic!("expected a NotFound ladder, got {other:?}"),
        }
    }

    /// Boundary: the same fixture with the flag **off** resolves the mis-cased
    /// spellings — the host filesystem's own answer, and the behavior the flag
    /// being absent means. The two states differ only in the flag, so the rule
    /// is what makes the difference and nothing else.
    #[test]
    fn mis_cased_segments_still_resolve_with_the_flag_off() {
        let inputs = case_store(false);
        for (from, specifier) in CASE_MISSES {
            match resolve_in_store(&inputs, from, specifier) {
                ImportResolution::Found(targets) => assert!(
                    targets
                        .iter()
                        .all(|target| matches!(target, ModuleTarget::File(_))),
                    "{specifier} from {from} resolves when the flag is off, got {targets:?}"
                ),
                other => panic!(
                    "{specifier} from {from} should resolve with the flag off, got {other:?}"
                ),
            }
        }
        // A project that declares no readable profile at all is the same state.
        let unconfigured = Inputs::new();
        for (from, specifier) in CASE_MISSES {
            // Without the listings there is nothing to resolve, which is the
            // point: an unconfigured project gains no rule from silence.
            assert!(
                matches!(
                    resolve_in_store(&unconfigured, from, specifier),
                    ImportResolution::NotFound(_)
                ),
                "{specifier} from {from}: an unconfigured view holds no entries"
            );
        }
    }

    /// Failure: a genuinely absent target keeps reporting the same honest miss
    /// with the flag on — the rule never turns a real absence into something
    /// else.
    #[test]
    fn an_absent_target_stays_absent_with_the_flag_on() {
        let inputs = case_store(true);
        match resolve_in_store(&inputs, "pages/Index.ets", "../nope") {
            ImportResolution::NotFound(candidates) => assert_eq!(
                candidates.first(),
                Some(&PathBuf::from("/p/src/main/ets/nope")),
                "the first candidate is exactly what the specifier named"
            ),
            other => panic!("a missing directory must stay unresolved, got {other:?}"),
        }
        // A mis-cased **file** name is refused by the ordinary last-component
        // comparison already; the flag adds nothing and must not change it.
        match resolve_in_store(&inputs, "pages/Index.ets", "../RouterModule/INDEX.ets") {
            ImportResolution::NotFound(candidates) => assert!(
                candidates.contains(&PathBuf::from("/p/src/main/ets/RouterModule/INDEX.ets")),
                "{candidates:?}"
            ),
            other => panic!("a mis-cased file name must stay unresolved, got {other:?}"),
        }
    }

    /// Failure: a directory the view **could not read** is not a spelling
    /// verdict either. The rule records it as `unlistable` — the probe's own
    /// discipline — so the candidate is neither established nor published as an
    /// absent file no load ever proved absent.
    #[test]
    fn an_unreadable_listing_is_unlistable_rather_than_a_case_verdict() {
        let mut inputs = Inputs::new();
        publish_build_profile(&mut inputs, "/p", true);
        inputs.set_file(&file("pages/Index.ets"), Arc::from(""), None, None);
        // Nothing lists the directory the specifier climbs into, and the
        // provider cannot either: the rule has no evidence about the spelling
        // of a name inside it.
        let io = MemLoaderIo::new();
        io.fail("/p/src/main/ets", "unreadable");
        let view = LayeredView::new(&inputs, &io);
        let packages = PackageIndex::scan_from(&view, &[PathBuf::from("/p/oh_modules")]);
        let probe = resolve_import_probed_in(
            &view,
            &project("/p"),
            &SdkModel::empty(),
            &packages,
            "../routerModule",
            &file("pages/Index.ets"),
            TextRange::empty(0u32.into()),
        );
        assert!(
            matches!(probe.resolution, Ok(ImportResolution::NotFound(_))),
            "{:?}",
            probe.resolution
        );
        assert!(
            probe
                .unlistable
                .iter()
                .any(|dir| dir == &PathBuf::from("/p/src/main/ets")),
            "the unreadable listing must surface, not masquerade as absence: {:?}",
            probe.unlistable
        );
    }

    /// The host-faithful half: a **real** directory tree, resolved through the
    /// production filesystem provider. On a case-insensitive host the mis-cased
    /// spelling really is answerable there, so the flag — read from the
    /// published manifest — is the only thing that can refuse it, and this test
    /// fails without it on such a host. On a case-sensitive one the same
    /// assertion holds for the opposite reason, so it is honest everywhere.
    #[test]
    fn a_real_tree_refuses_mis_cased_segments_with_the_flag_on() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = temp.path();
        let ets = root.join("src/main/ets");
        std::fs::create_dir_all(ets.join("pages")).expect("dir");
        std::fs::create_dir_all(ets.join("home/pages")).expect("dir");
        std::fs::create_dir_all(ets.join("RouterModule")).expect("dir");
        std::fs::create_dir_all(ets.join("home/Util")).expect("dir");
        std::fs::write(ets.join("pages/Index.ets"), "").expect("write");
        std::fs::write(ets.join("home/pages/HomePage.ets"), "").expect("write");
        std::fs::write(ets.join("RouterModule/index.ets"), "").expect("write");
        std::fs::write(ets.join("home/Util/UtilTools.ets"), "").expect("write");

        let mut inputs = Inputs::new();
        publish_build_profile(&mut inputs, root.to_str().expect("utf-8 root"), true);
        let view = LayeredView::new(&inputs, &FsLoaderIo);
        let project = ProjectModel {
            effective: Default::default(),
            root: root.to_path_buf(),
            workspace_uri: crate::text::path_to_uri(root),
            modules: vec![ModuleModel {
                name: "entry".to_string(),
                root: root.to_path_buf(),
                source_root: ets.clone(),
                language: crate::text::LanguageKind::ArkTs,
                dependencies: BTreeMap::new(),
                oh_modules_roots: vec![root.join("oh_modules")],
                sdk: None,
            }],
            products: Vec::new(),
            sdk: SdkVersions::default(),
            issues: Vec::new(),
            config_digest: "test".to_string(),
        };
        let packages = PackageIndex::scan(&[root.join("oh_modules")]);
        let resolve = |from: &Path, specifier: &str| {
            resolve_import_in(
                &view,
                &project,
                &SdkModel::empty(),
                &packages,
                specifier,
                from,
                TextRange::empty(0u32.into()),
            )
            .expect("resolution")
        };
        // A case-insensitive host answers the mis-cased spelling; the rule
        // refuses it all the same.
        for specifier in ["../routerModule", "../pages/../routerModule"] {
            assert!(
                matches!(
                    resolve(&ets.join("pages/Index.ets"), specifier),
                    ImportResolution::NotFound(_)
                ),
                "{specifier} must not resolve on a real tree with the flag on"
            );
        }
        assert!(
            matches!(
                resolve(&ets.join("home/pages/HomePage.ets"), "../util/UtilTools"),
                ImportResolution::NotFound(_)
            ),
            "the two-segment mis-cased sub-path must not resolve either"
        );
        // The exact spellings still resolve through the real provider.
        assert_eq!(
            resolve(&ets.join("pages/Index.ets"), "../RouterModule"),
            ImportResolution::Found(vec![ModuleTarget::File(ets.join("RouterModule/index.ets"))])
        );
        assert_eq!(
            resolve(&ets.join("home/pages/HomePage.ets"), "../Util/UtilTools"),
            ImportResolution::Found(vec![ModuleTarget::File(
                ets.join("home/Util/UtilTools.ets")
            )])
        );
    }
}
