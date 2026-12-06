//! The module layout a HarmonyOS project's on-disk shape is spelled with.
//!
//! Every path this crate's project shape defines lives here and nowhere else:
//! the `src` directory a module's source sets sit under, the `resources`
//! directory a source set's resource files sit under, the `AppScope` directory
//! of the application scope, and the `module.json5` / `app.json5` names of a
//! Stage-model manifest. A consumer in this crate that spelled
//! `<module>/src/main/resources` itself would be a second owner of that shape,
//! and the two could drift — which is exactly what the source-set extension to
//! products made observable, because a source set is
//! `<module>/src/<name>` and `main` is only one of its names. The `hapx` CLI's
//! artifact lookup still spells its own build-output paths (a different
//! concern); this module owns the project-input layout both consumers read
//!
//! The module is **pure path arithmetic**: it reads no file, consults no
//! manifest and depends on no protocol type, so `config_lang`, `resources` and
//! the project model can all agree on the layout without any of them owning a
//! copy of it.

use std::path::{Path, PathBuf};

/// The source set every module has: the farthest layer every name-specific
/// source set overlays.
pub const MAIN_SOURCE_SET: &str = "main";

/// The directory a module's source sets sit under.
const SOURCE_ROOT_DIR: &str = "src";

/// The directory a source set's resource files sit under.
const RESOURCES_DIR: &str = "resources";

/// The directory the application-scope resources sit under.
const APP_SCOPE_DIR: &str = "AppScope";

/// The manifest file a Stage-model module (and source set) may declare.
const MODULE_MANIFEST_FILE: &str = "module.json5";

/// The manifest file the application scope may declare.
const APP_MANIFEST_FILE: &str = "app.json5";

/// `<module>/src/<source_set>`: the root of one source set of `module_root`.
pub fn source_set_root(module_root: &Path, source_set: &str) -> PathBuf {
    module_root.join(SOURCE_ROOT_DIR).join(source_set)
}

/// `<module>/src/main`: the module's base source set.
pub fn main_source_set_root(module_root: &Path) -> PathBuf {
    source_set_root(module_root, MAIN_SOURCE_SET)
}

/// `<source set>/resources`: the resource root of one source set.
pub fn source_set_resource_root(source_set_root: &Path) -> PathBuf {
    source_set_root.join(RESOURCES_DIR)
}

/// `<module>/src/main/resources`: the module's base resource root.
pub fn module_resource_root(module_root: &Path) -> PathBuf {
    source_set_resource_root(&main_source_set_root(module_root))
}

/// `<source set>/module.json5`: the manifest a source set may declare.
pub fn source_set_manifest_path(source_set_root: &Path) -> PathBuf {
    source_set_root.join(MODULE_MANIFEST_FILE)
}

/// `<module>/src/main/module.json5`: the module's base manifest.
pub fn module_manifest_path(module_root: &Path) -> PathBuf {
    source_set_manifest_path(&main_source_set_root(module_root))
}

/// `<project>/AppScope/resources`: the application scope's resource root.
pub fn app_scope_resource_root(project_root: &Path) -> PathBuf {
    project_root.join(APP_SCOPE_DIR).join(RESOURCES_DIR)
}

/// `<project>/AppScope/app.json5`: the application scope's manifest.
pub fn app_scope_manifest_path(project_root: &Path) -> PathBuf {
    project_root.join(APP_SCOPE_DIR).join(APP_MANIFEST_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_source_set_root_is_the_module_src_directory_plus_its_name() {
        assert_eq!(
            source_set_root(Path::new("/p/entry"), "default"),
            PathBuf::from("/p/entry/src/default")
        );
        assert_eq!(
            main_source_set_root(Path::new("/p/entry")),
            PathBuf::from("/p/entry/src/main")
        );
    }

    #[test]
    fn the_resource_and_manifest_paths_hang_off_the_source_set_root() {
        let root = source_set_root(Path::new("/p/entry"), "tablet");
        assert_eq!(
            source_set_resource_root(&root),
            PathBuf::from("/p/entry/src/tablet/resources")
        );
        assert_eq!(
            source_set_manifest_path(&root),
            PathBuf::from("/p/entry/src/tablet/module.json5")
        );
    }

    #[test]
    fn the_base_layout_is_the_main_source_set() {
        assert_eq!(
            module_resource_root(Path::new("/p/entry")),
            PathBuf::from("/p/entry/src/main/resources")
        );
        assert_eq!(
            module_manifest_path(Path::new("/p/entry")),
            PathBuf::from("/p/entry/src/main/module.json5")
        );
        assert_eq!(
            app_scope_resource_root(Path::new("/p")),
            PathBuf::from("/p/AppScope/resources")
        );
        assert_eq!(
            app_scope_manifest_path(Path::new("/p")),
            PathBuf::from("/p/AppScope/app.json5")
        );
    }
}
