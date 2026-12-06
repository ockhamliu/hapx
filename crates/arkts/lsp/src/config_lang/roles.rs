//! Which configuration role a path plays, decided from the project layout.
//!
//! # Why a layout value and not the project model
//!
//! The role is a pure function of the project's shape: the project root, its
//! module roots, and the file's position inside them. Taking a small
//! [`ConfigLayout`] instead of the heavier `ProjectModel` keeps `config_lang` a
//! leaf module — it reads no manifests and needs no discovery — and makes the
//! mapping testable with nothing but string paths. The host builds the layout
//! from the project model it already owns.
//!
//! # What this recognises
//!
//! | path | role |
//! | --- | --- |
//! | `<root>/build-profile.json5` | [`ConfigRole::ProjectBuildProfile`] |
//! | `<module>/build-profile.json5` | [`ConfigRole::ModuleBuildProfile`] |
//! | `<root>/oh-package.json5` | [`ConfigRole::ProjectPackage`] |
//! | `<module>/oh-package.json5` | [`ConfigRole::ModulePackage`] |
//! | `<root>/AppScope/app.json5` | [`ConfigRole::AppManifest`] |
//! | `<module>/src/main/module.json5` | [`ConfigRole::ModuleManifest`] |
//! | `<module>/src/main/config.json` | [`ConfigRole::FaModuleConfig`] |
//! | `<source set>/module.json5` (visible source set) | [`ConfigRole::ModuleManifest`] |
//! | `<root>/hvigor/hvigor-config.json5` | [`ConfigRole::ProjectHvigorConfig`] |
//! | `<root>/code-linter.json5` | [`ConfigRole::ProjectCodeLinter`] |
//! | `<resource root>/[qualifier/]element/*.json` | [`ConfigRole::ElementResource`] |
//! | `<resource root>/[qualifier/]profile/main_pages.json` | [`ConfigRole::ProfileMainPages`] |
//! | `<resource root>/[qualifier/]profile/backup_config.json` | [`ConfigRole::ProfileBackupConfig`] |
//! | `<resource root>/[qualifier/]profile/form_config.json` | [`ConfigRole::FormConfig`] |
//! | `<resource root>/[qualifier/]profile/*.json` | [`ConfigRole::ProfilePayload`] |
//!
//! The resource roots are every module's `<module>/src/main/resources`, the
//! `<source set>/resources` of every **visible** source set, and
//! `<root>/AppScope/resources`. One optional qualifier directory sits between
//! the resource root and `element`/`profile`: HarmonyOS puts the whole qualifier
//! in a single directory name (`en_US-vertical`), so a second level is not part
//! of the layout and is reported as [`ConfigRole::Unknown`] rather than guessed
//! at.
//!
//! # Source sets come from build facts, never from a directory listing
//!
//! A source set is `<module>/src/<name>` for a target the project's
//! `build-profile.json5` declares **and** that the served product activates
//! (see [`ProductPlan`](crate::project::ProductPlan)). The caller proves them
//! and passes the roots to
//! [`with_source_set_roots`](ConfigLayout::with_source_set_roots); this module
//! only maps paths, so a directory no target names is `Unknown` — never a
//! source set — and a target bound to another product claims no role at all.
//! The root paths themselves are spelled only in
//! [`crate::project::layout`].
//!
//! # Profile purposes are chosen by the exact file name
//!
//! `profile/` holds documents of unrelated purposes, and three of them have a
//! verified schema. The purpose is decided by the document's **exact** file name
//! (`main_pages.json`, `backup_config.json`, `form_config.json`) and nothing
//! else, for two reasons:
//!
//! * the decision must stay a pure function of the path — this module reads no
//!   document, so it cannot and must not look at the file's keys;
//! * a name is only accepted when a source names that name for that purpose. A
//!   `.json5` spelling, another qualifier, or any other file name in `profile/`
//!   is [`ConfigRole::ProfilePayload`]: syntax and resource references only.
//!
//! DevEco's own gate is broader than this (it applies `modulecheck/pages.json` to
//! any `base/profile` document whose top level carries `src`); narrowing to the
//! documented file name is the conservative end of that range and cannot claim a
//! schema for a document nobody verified.
//!
//! # Normalization
//!
//! Paths are compared component-wise with no filesystem access. The caller is
//! expected to pass paths from the same normalized form the analysis snapshot
//! uses (`base_db::normalize_lexically`), which is what makes a comparison
//! against these roots meaningful.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use crate::project::layout;

use super::model::ConfigRole;

/// The project shape configuration roles are derived from.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigLayout {
    project_root: PathBuf,
    /// Module roots, longest first so a nested module wins over its parent.
    module_roots: Vec<PathBuf>,
    /// The visible non-`main` source-set roots (`<module>/src/<name>`), sorted
    /// and deduplicated.
    ///
    /// A source set reaches this value only when the project's build facts
    /// proved it (see [`ProductPlan`](crate::project::ProductPlan)); a target
    /// bound to another product is not here, so neither its manifest nor its
    /// resource documents claim a role.
    source_set_roots: Vec<PathBuf>,
    /// The startup profile documents the project's module manifests declare
    /// (`module.appStartup` → `<module>/src/main/resources/base/profile/<name>.json`).
    /// A profile payload outside this set is not a startup profile.
    app_startup_profiles: BTreeSet<PathBuf>,
    /// Each module root's declared `module.type` (`entry`, `feature`, `har`,
    /// `shared`, …), when a load published the manifest.
    module_types: BTreeMap<PathBuf, String>,
    /// Each module's effective target resource directories, in declaration
    /// order: `targets[].resource.directories[]` for a target that declares
    /// them, otherwise the default `<module>/src/main/resources`. `None` (no
    /// map entry) means the build profile was not published.
    module_resource_dirs: BTreeMap<PathBuf, Vec<PathBuf>>,
}

impl ConfigLayout {
    pub fn new(project_root: impl Into<PathBuf>, module_roots: Vec<PathBuf>) -> ConfigLayout {
        let mut module_roots = module_roots;
        module_roots.sort_by_key(|root| std::cmp::Reverse(root.as_os_str().len()));
        module_roots.dedup();
        ConfigLayout {
            project_root: project_root.into(),
            module_roots,
            source_set_roots: Vec::new(),
            app_startup_profiles: BTreeSet::new(),
            module_types: BTreeMap::new(),
            module_resource_dirs: BTreeMap::new(),
        }
    }

    /// The same layout with the given visible source-set roots.
    ///
    /// Each root is a `<module>/src/<name>` directory the caller proved (see
    /// [`ProductPlan::source_sets_of`](crate::project::ProductPlan::source_sets_of));
    /// the layout itself performs no proof and reads no directory. `main` need
    /// not be listed — it is the base source set of every module root.
    pub fn with_source_set_roots(mut self, source_set_roots: Vec<PathBuf>) -> ConfigLayout {
        let mut roots = source_set_roots;
        roots.sort();
        roots.dedup();
        self.source_set_roots = roots;
        self
    }

    pub fn project_root(&self) -> &Path {
        &self.project_root
    }

    pub fn module_roots(&self) -> &[PathBuf] {
        &self.module_roots
    }

    /// The same layout with the module facts a load proved from the published
    /// manifests: the startup profile documents and each module's declared type.
    ///
    /// Both are optional evidence: an empty set never turns a startup-profile
    /// rule into a violation, it leaves the document unclaimed.
    pub fn with_module_facts(
        mut self,
        app_startup_profiles: impl IntoIterator<Item = PathBuf>,
        module_types: impl IntoIterator<Item = (PathBuf, String)>,
        module_resource_dirs: impl IntoIterator<Item = (PathBuf, Vec<PathBuf>)>,
    ) -> ConfigLayout {
        self.app_startup_profiles = app_startup_profiles.into_iter().collect();
        self.module_types = module_types.into_iter().collect();
        self.module_resource_dirs = module_resource_dirs.into_iter().collect();
        self
    }

    /// The effective target resource directories of the module rooted at
    /// `root`, when its build profile was published.
    pub fn resource_dirs_of(&self, root: &Path) -> Option<&[PathBuf]> {
        self.module_resource_dirs.get(root).map(Vec::as_slice)
    }

    /// The source-set root whose manifest is `path`, when `path` is a visible
    /// source-set manifest (`<module>/src/<target>/module.json5`).
    pub fn source_set_root_of_manifest(&self, path: &Path) -> Option<&Path> {
        self.source_set_roots
            .iter()
            .find(|root| path == root.join("module.json5"))
            .map(PathBuf::as_path)
    }

    /// Whether `path` is the startup profile a module manifest declares.
    pub fn is_app_startup_profile(&self, path: &Path) -> bool {
        self.app_startup_profiles.contains(path)
    }

    /// The module whose root is `path` or its longest ancestor root.
    pub fn module_root_of(&self, path: &Path) -> Option<&Path> {
        self.module_roots
            .iter()
            .filter(|root| path.starts_with(root))
            .max_by_key(|root| root.components().count())
            .map(PathBuf::as_path)
    }

    /// The declared `module.type` of the module rooted at `root`.
    pub fn module_type(&self, root: &Path) -> Option<&str> {
        self.module_types.get(root).map(String::as_str)
    }

    /// The visible non-`main` source-set roots, sorted.
    pub fn source_set_roots(&self) -> &[PathBuf] {
        &self.source_set_roots
    }

    /// The resource root of every module's base source set and of every visible
    /// source set, then of `AppScope`, in the order the roles should be tested.
    fn resource_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = self
            .module_roots
            .iter()
            .map(|module| layout::module_resource_root(module))
            .collect();
        roots.extend(
            self.source_set_roots
                .iter()
                .map(|root| layout::source_set_resource_root(root)),
        );
        roots.push(layout::app_scope_resource_root(&self.project_root));
        roots
    }

    /// The role of `path`, or [`ConfigRole::Unknown`].
    pub fn role_of(&self, path: &Path) -> ConfigRole {
        // A declared startup profile may live under a target resource directory
        // the project customizes, which is not one of `resource_roots()`. The
        // layout already proved the document is that profile, so it is a
        // profile payload even outside the default roots; otherwise the four
        // startup rules would never claim it.
        if self.app_startup_profiles.contains(path) {
            return ConfigRole::ProfilePayload;
        }
        for module in &self.module_roots {
            if !path.starts_with(module) {
                continue;
            }
            if path == module.join("build-profile.json5") {
                return ConfigRole::ModuleBuildProfile;
            }
            if path == module.join("oh-package.json5") {
                return ConfigRole::ModulePackage;
            }
            if path == layout::module_manifest_path(module) {
                return ConfigRole::ModuleManifest;
            }
            // The FA legacy module configuration sits beside the Stage manifest.
            // It has no verified schema (the installation's rich/lite variants
            // are selected by a device type hapx does not choose), but the FA
            // overlay rule reads `module.deviceType` from it.
            if path == module.join("src/main/config.json") {
                return ConfigRole::FaModuleConfig;
            }
        }
        // A visible source set may carry its own manifest; a source set bound to
        // another product is not in this list, so its documents stay `Unknown`.
        for root in &self.source_set_roots {
            if path == layout::source_set_manifest_path(root) {
                return ConfigRole::ModuleManifest;
            }
        }
        if path.starts_with(&self.project_root) {
            if path == self.project_root.join("build-profile.json5") {
                return ConfigRole::ProjectBuildProfile;
            }
            if path == self.project_root.join("oh-package.json5") {
                return ConfigRole::ProjectPackage;
            }
            if path == layout::app_scope_manifest_path(&self.project_root) {
                return ConfigRole::AppManifest;
            }
            if path == self.project_root.join("hvigor/hvigor-config.json5") {
                return ConfigRole::ProjectHvigorConfig;
            }
            if path == self.project_root.join("code-linter.json5") {
                return ConfigRole::ProjectCodeLinter;
            }
        }
        for root in self.resource_roots() {
            if let Some(role) = resource_role(&root, path) {
                return role;
            }
        }
        ConfigRole::Unknown
    }
}

/// The role a file inside `root` plays, when it is a resource document.
fn resource_role(root: &Path, path: &Path) -> Option<ConfigRole> {
    let relative = path.strip_prefix(root).ok()?;
    let mut components: Vec<&str> = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => components.push(name.to_str()?),
            // `..` or a root inside the resource root is not a resource file.
            _ => return None,
        }
    }
    let file = components.pop()?;
    if !(file.ends_with(".json") || file.ends_with(".json5")) {
        return None;
    }
    // `element`/`profile` name the kind; an optional qualifier directory is
    // allowed before it, and nothing else is.
    let mut directory = components.pop()?;
    if directory != "element" && directory != "profile" {
        if components.is_empty() {
            return None;
        }
        directory = components.pop()?;
        if !components.is_empty() {
            return None;
        }
    }
    match directory {
        "element" => Some(ConfigRole::ElementResource),
        "profile" => Some(profile_role(file)),
        _ => None,
    }
}

/// The role a `profile/` payload plays, from its exact file name.
///
/// Only names a verified source names for that purpose are recognised; every
/// other payload keeps [`ConfigRole::ProfilePayload`], which has no schema. See
/// the module docs for why this is a name lookup rather than a content test.
fn profile_role(file: &str) -> ConfigRole {
    match file {
        "main_pages.json" => ConfigRole::ProfileMainPages,
        "backup_config.json" => ConfigRole::ProfileBackupConfig,
        "form_config.json" => ConfigRole::FormConfig,
        _ => ConfigRole::ProfilePayload,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> ConfigLayout {
        ConfigLayout::new(
            "/p",
            vec![PathBuf::from("/p/entry"), PathBuf::from("/p/feature")],
        )
    }

    #[test]
    fn project_level_files_get_the_project_roles() {
        let layout = layout();
        for (path, role) in [
            ("/p/build-profile.json5", ConfigRole::ProjectBuildProfile),
            ("/p/oh-package.json5", ConfigRole::ProjectPackage),
            ("/p/AppScope/app.json5", ConfigRole::AppManifest),
            (
                "/p/hvigor/hvigor-config.json5",
                ConfigRole::ProjectHvigorConfig,
            ),
            ("/p/code-linter.json5", ConfigRole::ProjectCodeLinter),
        ] {
            assert_eq!(layout.role_of(Path::new(path)), role, "{path}");
        }
    }

    #[test]
    fn module_level_files_get_the_module_roles() {
        let layout = layout();
        for (path, role) in [
            (
                "/p/entry/build-profile.json5",
                ConfigRole::ModuleBuildProfile,
            ),
            ("/p/entry/oh-package.json5", ConfigRole::ModulePackage),
            ("/p/entry/src/main/module.json5", ConfigRole::ModuleManifest),
        ] {
            assert_eq!(layout.role_of(Path::new(path)), role, "{path}");
        }
    }

    #[test]
    fn a_declared_startup_profile_outside_the_default_roots_is_a_profile_payload() {
        let custom = "/p/entry/custom_res/base/profile/startup.json";
        let layout = layout().with_module_facts([PathBuf::from(custom)], [], []);
        assert_eq!(
            layout.role_of(Path::new(custom)),
            ConfigRole::ProfilePayload
        );
        // The default roots still answer for a normal profile.
        assert_eq!(
            layout.role_of(Path::new(
                "/p/entry/src/main/resources/base/profile/other.json"
            )),
            ConfigRole::ProfilePayload
        );
    }

    #[test]
    fn the_fa_legacy_module_configuration_is_its_own_role() {
        let layout = layout();
        assert_eq!(
            layout.role_of(Path::new("/p/entry/src/main/config.json")),
            ConfigRole::FaModuleConfig
        );
        // The Stage manifest beside it keeps the Stage role: the two document
        // models are not interchangeable.
        assert_eq!(
            layout.role_of(Path::new("/p/entry/src/main/module.json5")),
            ConfigRole::ModuleManifest
        );
        assert_eq!(
            layout.role_of(Path::new("/p/entry/src/main/resources/base/config.json")),
            ConfigRole::Unknown
        );
    }

    #[test]
    fn a_nested_module_wins_over_the_project_root() {
        let layout = ConfigLayout::new("/p", vec![PathBuf::from("/p/modules/entry")]);
        assert_eq!(
            layout.role_of(Path::new("/p/modules/entry/oh-package.json5")),
            ConfigRole::ModulePackage
        );
        // The project root still answers for its own files.
        assert_eq!(
            layout.role_of(Path::new("/p/oh-package.json5")),
            ConfigRole::ProjectPackage
        );
    }

    #[test]
    fn resource_documents_get_their_roles_with_and_without_a_qualifier() {
        let layout = layout();
        for (path, role) in [
            (
                "/p/entry/src/main/resources/base/element/string.json",
                ConfigRole::ElementResource,
            ),
            (
                "/p/entry/src/main/resources/element/string.json",
                ConfigRole::ElementResource,
            ),
            (
                "/p/entry/src/main/resources/en_US/element/string.json",
                ConfigRole::ElementResource,
            ),
            (
                "/p/entry/src/main/resources/zh_CN-vertical/profile/main_pages.json",
                ConfigRole::ProfileMainPages,
            ),
            (
                "/p/entry/src/main/resources/base/profile/backup_config.json",
                ConfigRole::ProfileBackupConfig,
            ),
            (
                "/p/entry/src/main/resources/base/profile/form_config.json",
                ConfigRole::FormConfig,
            ),
            (
                "/p/AppScope/resources/base/element/color.json",
                ConfigRole::ElementResource,
            ),
            (
                "/p/AppScope/resources/base/profile/main_pages.json",
                ConfigRole::ProfileMainPages,
            ),
        ] {
            assert_eq!(layout.role_of(Path::new(path)), role, "{path}");
        }
    }

    #[test]
    fn a_profile_name_no_verified_source_names_stays_schema_less() {
        // The `profile/` directory is shared by unrelated payloads, and a name
        // is not evidence: only the purposes a source names get a role with a
        // schema. Everything else — including a `.json5` spelling of a
        // verified name and a name that merely looks similar — keeps the
        // schema-less catch-all role.
        let layout = layout();
        for path in [
            "/p/entry/src/main/resources/base/profile/router_map.json",
            "/p/entry/src/main/resources/base/profile/shortcuts_config.json",
            "/p/entry/src/main/resources/base/profile/pages.json",
            "/p/entry/src/main/resources/base/profile/main_pages.json5",
            "/p/entry/src/main/resources/base/profile/backup_config.json5",
            "/p/entry/src/main/resources/base/profile/form_config.json5",
            "/p/entry/src/main/resources/base/profile/main_pages_copy.json",
        ] {
            assert_eq!(
                layout.role_of(Path::new(path)),
                ConfigRole::ProfilePayload,
                "{path}"
            );
        }
    }

    #[test]
    fn a_resource_directory_that_is_not_element_or_profile_is_unknown() {
        let layout = layout();
        for path in [
            "/p/entry/src/main/resources/base/media/icon.png",
            "/p/entry/src/main/resources/base/element/nested/string.json",
            "/p/entry/src/main/resources/base/other/string.json",
            "/p/entry/src/main/resources/base/element/string.txt",
        ] {
            assert_eq!(
                layout.role_of(Path::new(path)),
                ConfigRole::Unknown,
                "{path}"
            );
        }
    }

    #[test]
    fn a_source_set_no_target_proved_is_unknown() {
        // The caller passes only the source sets the project's build facts
        // proved. Anything else under `src/` — a target bound to another
        // product, a directory no target names — claims no role, so guessing a
        // directory name is exactly what cannot happen here.
        let layout = layout();
        for path in [
            "/p/entry/src/default/module.json5",
            "/p/entry/src/default/resources/base/element/string.json",
            "/p/entry/src/staging/module.json5",
        ] {
            assert_eq!(
                layout.role_of(Path::new(path)),
                ConfigRole::Unknown,
                "{path}"
            );
        }
    }

    #[test]
    fn a_visible_source_set_gets_the_module_manifest_and_resource_roles() {
        let layout = layout().with_source_set_roots(vec![PathBuf::from("/p/entry/src/default")]);
        for (path, role) in [
            (
                "/p/entry/src/default/module.json5",
                ConfigRole::ModuleManifest,
            ),
            (
                "/p/entry/src/default/resources/base/element/string.json",
                ConfigRole::ElementResource,
            ),
            (
                "/p/entry/src/default/resources/base/profile/main_pages.json",
                ConfigRole::ProfileMainPages,
            ),
        ] {
            assert_eq!(layout.role_of(Path::new(path)), role, "{path}");
        }
        // The base source set keeps its roles, and a source set of another
        // module is not recognised: the list is the caller's proof, not a
        // naming convention.
        assert_eq!(
            layout.role_of(Path::new("/p/entry/src/main/module.json5")),
            ConfigRole::ModuleManifest
        );
        assert_eq!(
            layout.role_of(Path::new("/p/feature/src/default/module.json5")),
            ConfigRole::Unknown
        );
    }

    #[test]
    fn source_set_roots_are_sorted_and_deduplicated() {
        let layout = layout().with_source_set_roots(vec![
            PathBuf::from("/p/entry/src/tablet"),
            PathBuf::from("/p/entry/src/default"),
            PathBuf::from("/p/entry/src/tablet"),
        ]);
        assert_eq!(
            layout.source_set_roots(),
            [
                PathBuf::from("/p/entry/src/default"),
                PathBuf::from("/p/entry/src/tablet")
            ]
        );
    }

    #[test]
    fn unrelated_paths_are_unknown() {
        let layout = layout();
        for path in [
            "/other/build-profile.json5",
            "/p/entry/src/main/ets/Index.ets",
            "/p/entry/src/main/resources/base/element",
            "/p/build-profile.json",
            // A module-level hvigor-config.json5 is not recognised: the build
            // system configuration lives at the project root only.
            "/p/entry/hvigor/hvigor-config.json5",
            // A code-linter.json5 outside the project root is not recognised.
            "/other/code-linter.json5",
        ] {
            assert_eq!(
                layout.role_of(Path::new(path)),
                ConfigRole::Unknown,
                "{path}"
            );
        }
    }

    #[test]
    fn an_empty_layout_claims_nothing() {
        let layout = ConfigLayout::default();
        assert_eq!(
            layout.role_of(Path::new("/p/build-profile.json5")),
            ConfigRole::Unknown
        );
        assert_eq!(
            layout.role_of(Path::new("/p/entry/src/main/module.json5")),
            ConfigRole::Unknown
        );
    }
}
