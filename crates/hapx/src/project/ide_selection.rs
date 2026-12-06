// Copyright (c) 2026 Ockham Liu
// SPDX-License-Identifier: Apache-2.0

//! Read the build selection DevEco Studio saves for one project.
//!
//! DevEco Studio 26.0 keeps the current build selection under
//! `<project>/.idea/.deveco/`:
//!
//! * `project.cache.json` → `CommonInfo.current.select.product` and
//!   `CommonInfo.current.select.buildMode`,
//! * `module/<module>.cache.json` → `CommonInfo.current.select.target`.
//!
//! The constants and the layout are the IDE's own
//! (`com.huawei.deveco.projectmodel.ohos.cache.util.CacheConstants`), checked
//! against the installed DevEco Studio 26.0.0.851 and a project cache it wrote.
//! This environment does not automate the IDE GUI, so a switch-and-compare
//! acceptance remains manual; the automated tests use hermetic copies of the
//! verified shape. This module reads only those paths and keys; it never
//! searches for same-named keys elsewhere, and it never writes the IDE's
//! files. `BuildOptions` in the same project cache is derived build-output
//! metadata, not a second selection source, so it is deliberately ignored
//! rather than merged or treated as an ambiguity.
//!
//! The cache is ordinary JSON written by fastjson, not a HarmonyOS
//! `*.json5` manifest, so it is parsed with `serde_json`.
//!
//! # Version and stale files
//!
//! `project.ide.version` records the IDE that wrote the cache. Only a known
//! major version is read (the verified 26.0 line); other, missing or malformed
//! markers are refused rather than interpreted with an unverified schema.
//! Values that no longer exist in the project are left to the shared selection
//! validator, which reports the unknown product, build mode or target before
//! any external command runs.
//!
//! # Reading is per dimension
//!
//! Discovery takes an [`IdeNeeds`] set so a dimension already supplied on the
//! command line never causes a file read. A corrupt project cache therefore
//! cannot break a command that only needs module targets, and a missing module
//! cache cannot break a command that only needs the product and build mode.

use std::{
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use clap::Args;
use serde_json::{Map, Value};

/// The IDE-relative path of the project selection cache.
pub(crate) const PROJECT_CACHE_PATH: &str = ".idea/.deveco/project.cache.json";
/// The IDE-relative directory of the per-module target caches.
pub(crate) const MODULE_CACHE_DIR: &str = ".idea/.deveco/module";

/// The DevEco Studio major version whose cache schema was verified.
const SUPPORTED_IDE_MAJOR: u64 = 26;

/// The explicit flags offered whenever the IDE selection cannot be used.
const EXPLICIT_ALTERNATIVE: &str = "pass --product, --build-mode or --modules explicitly";

/// `--use-ide`, flattened only by the commands that compile or deploy.
///
/// It is deliberately separate from [`crate::project::selection::SelectionArgs`]:
/// `sync` and `check` share that selection struct but do not compile, so they
/// must neither expose this switch nor read an IDE file.
#[derive(Args, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct IdeArgs {
    /// Read the current build selection saved by DevEco Studio
    ///
    /// DevEco Studio saves the selected product, build mode and per-module
    /// target under `.idea/.deveco`. Each dimension not supplied explicitly on
    /// the command line is taken from that saved selection. Explicit
    /// `--product`, `--modules` and `--build-mode` values win per dimension;
    /// a module flag replaces the IDE module set rather than merging with it.
    /// The selection is validated against the project before any external
    /// command runs. Not supported by `sync` or `check`.
    #[arg(long, help_heading = "Engineering selection")]
    pub use_ide: bool,
}

/// Which dimensions still need the IDE's saved selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct IdeNeeds {
    pub product: bool,
    pub build_mode: bool,
    pub modules: bool,
}

impl IdeNeeds {
    pub(crate) fn any(self) -> bool {
        self.product || self.build_mode || self.modules
    }
}

/// The saved selection read for exactly the requested dimensions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IdeSelection {
    /// Present when the product or build mode was requested.
    pub project: Option<IdeProjectCache>,
    /// Present when module targets were requested.
    pub modules: Option<IdeModuleCaches>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IdeProjectCache {
    pub path: PathBuf,
    pub version: String,
    pub product: Option<String>,
    pub build_mode: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IdeModuleCaches {
    pub directory: PathBuf,
    pub modules: Vec<IdeModuleTarget>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IdeModuleTarget {
    pub name: String,
    pub target: String,
    pub path: PathBuf,
}

impl IdeSelection {
    /// The `--verbose` provenance lines; the values themselves are in
    /// [`crate::project::selection::ProjectSelection`].
    pub(crate) fn describe(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(project) = &self.project {
            lines.push(format!(
                "ide project cache {} (DevEco Studio {})",
                project.path.display(),
                project.version
            ));
        }
        if let Some(modules) = &self.modules {
            lines.push(format!(
                "ide module target caches {} ({} modules)",
                modules.directory.display(),
                modules.modules.len()
            ));
        }
        lines
    }
}

/// Read the requested dimensions of the selection `root`'s IDE saved.
///
/// `project_modules` supplies the module order and names the IDE writes. It is
/// used only when [`IdeNeeds::modules`] is set.
pub(crate) fn discover(
    root: &Path,
    project_modules: &[String],
    needs: IdeNeeds,
) -> Result<IdeSelection> {
    let project = (needs.product || needs.build_mode)
        .then(|| read_project_cache(root, needs))
        .transpose()?;
    let modules = needs
        .modules
        .then(|| read_module_caches(root, project_modules))
        .transpose()?;
    Ok(IdeSelection { project, modules })
}

fn read_project_cache(root: &Path, needs: IdeNeeds) -> Result<IdeProjectCache> {
    let path = root.join(PROJECT_CACHE_PATH);
    let bytes = fs::read(&path).with_context(|| {
        format!(
            "cannot read the DevEco Studio selection file {}; save a selection in DevEco Studio or {}",
            path.display(),
            EXPLICIT_ALTERNATIVE
        )
    })?;
    let cache = parse_project_cache(&bytes, &path)?;
    if needs.product && cache.product.is_none() {
        bail!(
            "DevEco Studio selection file {} does not contain a non-empty '{PRODUCT_KEY}'; select a product in DevEco Studio or pass --product explicitly",
            path.display()
        );
    }
    if needs.build_mode && cache.build_mode.is_none() {
        bail!(
            "DevEco Studio selection file {} does not contain a non-empty '{BUILD_MODE_KEY}'; select a build mode in DevEco Studio or pass --build-mode explicitly",
            path.display()
        );
    }
    Ok(cache)
}

fn read_module_caches(root: &Path, project_modules: &[String]) -> Result<IdeModuleCaches> {
    let directory = root.join(MODULE_CACHE_DIR);
    let mut modules = Vec::with_capacity(project_modules.len());
    for name in project_modules {
        let path = module_cache_path(&directory, name)?;
        let bytes = fs::read(&path).with_context(|| {
            format!(
                "cannot read the DevEco Studio target selection for module '{name}' at {}; sync the project in DevEco Studio or {}",
                path.display(),
                EXPLICIT_ALTERNATIVE
            )
        })?;
        let target = parse_module_cache(&bytes, &path)?
            .with_context(|| {
                format!(
                    "DevEco Studio target selection {} does not contain a non-empty '{TARGET_KEY}'; select a target in DevEco Studio or pass --modules explicitly",
                    path.display()
                )
            })?;
        modules.push(IdeModuleTarget {
            name: name.clone(),
            target,
            path,
        });
    }
    Ok(IdeModuleCaches { directory, modules })
}

/// Build the cache path without letting a manifest module name escape the
/// IDE's module directory.
fn module_cache_path(directory: &Path, module: &str) -> Result<PathBuf> {
    if module.is_empty()
        || matches!(module, "." | "..")
        || module.contains(['/', '\\'])
        || module.contains('\0')
    {
        bail!(
            "module name '{module}' cannot name a DevEco Studio module cache file; pass --modules explicitly"
        );
    }
    Ok(directory.join(format!("{module}.cache.json")))
}

const PRODUCT_KEY: &str = "current.select.product";
const BUILD_MODE_KEY: &str = "current.select.buildMode";
const TARGET_KEY: &str = "current.select.target";
const VERSION_KEY: &str = "project.ide.version";
const COMMON_INFO_KEY: &str = "CommonInfo";

fn parse_project_cache(bytes: &[u8], path: &Path) -> Result<IdeProjectCache> {
    let common = common_info(bytes, path)?;
    let version = string_field(&common, VERSION_KEY, path)?.with_context(|| {
        format!(
            "DevEco Studio selection file {} does not contain a non-empty '{VERSION_KEY}'; this cache schema is unverified, so {}",
            path.display(),
            EXPLICIT_ALTERNATIVE
        )
    })?;
    validate_version(&version, path)?;
    Ok(IdeProjectCache {
        path: path.to_path_buf(),
        version,
        product: string_field(&common, PRODUCT_KEY, path)?,
        build_mode: string_field(&common, BUILD_MODE_KEY, path)?,
    })
}

fn parse_module_cache(bytes: &[u8], path: &Path) -> Result<Option<String>> {
    let common = common_info(bytes, path)?;
    string_field(&common, TARGET_KEY, path)
}

fn common_info(bytes: &[u8], path: &Path) -> Result<Map<String, Value>> {
    let value: Value = serde_json::from_slice(bytes).with_context(|| {
        format!(
            "DevEco Studio selection file {} is not valid JSON; save the selection again in DevEco Studio or {}",
            path.display(),
            EXPLICIT_ALTERNATIVE
        )
    })?;
    let Value::Object(mut root) = value else {
        bail!(
            "DevEco Studio selection file {} is not a JSON object; this is not the verified 26.0 cache schema, so {}",
            path.display(),
            EXPLICIT_ALTERNATIVE
        );
    };
    match root.remove(COMMON_INFO_KEY) {
        Some(Value::Object(common)) => Ok(common),
        _ => bail!(
            "DevEco Studio selection file {} has no '{COMMON_INFO_KEY}' object; this is not the verified 26.0 cache schema, so {}",
            path.display(),
            EXPLICIT_ALTERNATIVE
        ),
    }
}

/// A missing key is `None`; a present key must be a string. An empty or
/// whitespace-only string is treated as absent so callers can distinguish
/// "the IDE saved no value" from "the caller did not request this dimension".
fn string_field(common: &Map<String, Value>, key: &str, path: &Path) -> Result<Option<String>> {
    match common.get(key) {
        Some(Value::String(value)) => {
            let value = value.trim();
            Ok((!value.is_empty()).then(|| value.to_owned()))
        }
        Some(_) => bail!(
            "field '{key}' in DevEco Studio selection file {} is not a string; {}",
            path.display(),
            EXPLICIT_ALTERNATIVE
        ),
        None => Ok(None),
    }
}

fn validate_version(version: &str, path: &Path) -> Result<()> {
    let major = version
        .split('.')
        .next()
        .and_then(|value| value.parse::<u64>().ok());
    if major == Some(SUPPORTED_IDE_MAJOR) {
        return Ok(());
    }
    bail!(
        "DevEco Studio version '{version}' in {} is not supported by --use-ide (supported: {SUPPORTED_IDE_MAJOR}.x, verified with 26.0.0.851); {}",
        path.display(),
        EXPLICIT_ALTERNATIVE
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn fixture(root: &Path, product: &str, build_mode: &str, target: &str) {
        write_project_cache(
            root,
            &format!(
                r#"{{
                    "CommonInfo": {{
                        "project.ide.version": "26.0.0.851",
                        "{PRODUCT_KEY}": "{product}",
                        "{BUILD_MODE_KEY}": "{build_mode}"
                    }}
                }}"#
            ),
            "entry",
            target,
        );
    }

    fn write_project_cache(root: &Path, body: &str, module: &str, target: &str) {
        let path = root.join(PROJECT_CACHE_PATH);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        let module_path = root
            .join(MODULE_CACHE_DIR)
            .join(format!("{module}.cache.json"));
        fs::create_dir_all(module_path.parent().unwrap()).unwrap();
        fs::write(
            module_path,
            format!(r#"{{ "CommonInfo": {{ "{TARGET_KEY}": "{target}" }} }}"#),
        )
        .unwrap();
    }

    fn needs(product: bool, build_mode: bool, modules: bool) -> IdeNeeds {
        IdeNeeds {
            product,
            build_mode,
            modules,
        }
    }

    #[test]
    fn a_verified_project_and_module_cache_are_read() {
        let directory = tempfile::tempdir().unwrap();
        fixture(directory.path(), "tablet", "release", "tablet");

        let selection = discover(
            directory.path(),
            &["entry".to_owned()],
            needs(true, true, true),
        )
        .unwrap();

        let project = selection.project.unwrap();
        assert_eq!(project.version, "26.0.0.851");
        assert_eq!(project.product.as_deref(), Some("tablet"));
        assert_eq!(project.build_mode.as_deref(), Some("release"));
        assert_eq!(project.path, directory.path().join(PROJECT_CACHE_PATH));
        let modules = selection.modules.unwrap();
        assert_eq!(modules.modules.len(), 1);
        assert_eq!(modules.modules[0].name, "entry");
        assert_eq!(modules.modules[0].target, "tablet");
        assert_eq!(
            modules.modules[0].path,
            directory
                .path()
                .join(MODULE_CACHE_DIR)
                .join("entry.cache.json")
        );
    }

    #[test]
    fn missing_files_fail_with_the_path_and_the_explicit_alternative() {
        let directory = tempfile::tempdir().unwrap();

        let project_error = discover(
            directory.path(),
            &["entry".to_owned()],
            needs(true, false, false),
        )
        .unwrap_err()
        .to_string();
        assert!(
            project_error.contains("project.cache.json"),
            "{project_error}"
        );
        assert!(project_error.contains("--product"), "{project_error}");

        let module_error = discover(
            directory.path(),
            &["entry".to_owned()],
            needs(false, false, true),
        )
        .unwrap_err()
        .to_string();
        assert!(module_error.contains("entry.cache.json"), "{module_error}");
        assert!(module_error.contains("--modules"), "{module_error}");
    }

    #[test]
    fn corrupt_json_and_missing_common_info_fail_before_any_use() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(PROJECT_CACHE_PATH);
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        fs::write(&path, "{ not json").unwrap();
        let error = discover(
            directory.path(),
            &["entry".to_owned()],
            needs(true, false, false),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("is not valid JSON"), "{error}");
        assert!(error.contains("project.cache.json"), "{error}");

        fs::write(&path, r#"{"Other":{}}"#).unwrap();
        let error = discover(
            directory.path(),
            &["entry".to_owned()],
            needs(true, false, false),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("no 'CommonInfo' object"), "{error}");
    }

    #[test]
    fn an_unsupported_ide_version_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        write_project_cache(
            directory.path(),
            r#"{"CommonInfo":{"project.ide.version":"25.0.0.1","current.select.product":"default","current.select.buildMode":"debug"}}"#,
            "entry",
            "default",
        );

        let error = discover(
            directory.path(),
            &["entry".to_owned()],
            needs(true, false, false),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("version '25.0.0.1'"), "{error}");
        assert!(error.contains("not supported"), "{error}");
    }

    #[test]
    fn a_missing_or_empty_required_field_names_the_field_and_path() {
        let directory = tempfile::tempdir().unwrap();
        write_project_cache(
            directory.path(),
            r#"{"CommonInfo":{"project.ide.version":"26.0.0.851","current.select.product":"default"}}"#,
            "entry",
            "default",
        );

        let error = discover(
            directory.path(),
            &["entry".to_owned()],
            needs(false, true, false),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(BUILD_MODE_KEY), "{error}");
        assert!(error.contains("--build-mode"), "{error}");
    }

    #[test]
    fn a_module_target_must_be_saved_when_modules_are_needed() {
        let directory = tempfile::tempdir().unwrap();
        write_project_cache(
            directory.path(),
            r#"{"CommonInfo":{"project.ide.version":"26.0.0.851","current.select.product":"default","current.select.buildMode":"debug"}}"#,
            "entry",
            "",
        );

        let error = discover(
            directory.path(),
            &["entry".to_owned()],
            needs(false, false, true),
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(TARGET_KEY), "{error}");
        assert!(error.contains("--modules"), "{error}");
    }

    /// Reading one dimension must not depend on files for another. This is the
    /// no-read guarantee that lets a fully explicit command avoid the IDE
    /// entirely.
    #[test]
    fn discovery_reads_only_the_requested_dimensions() {
        let directory = tempfile::tempdir().unwrap();
        // Product only: the module cache is corrupt and must not be read.
        write_project_cache(
            directory.path(),
            r#"{"CommonInfo":{"project.ide.version":"26.0.0.851","current.select.product":"default","current.select.buildMode":""}}"#,
            "entry",
            "default",
        );
        fs::write(
            directory
                .path()
                .join(MODULE_CACHE_DIR)
                .join("entry.cache.json"),
            "broken",
        )
        .unwrap();
        let selection = discover(
            directory.path(),
            &["entry".to_owned()],
            needs(true, false, false),
        )
        .unwrap();
        assert_eq!(
            selection.project.unwrap().product.as_deref(),
            Some("default")
        );
        assert!(selection.modules.is_none());

        // Modules only: the project cache is corrupt and must not be read.
        fs::write(directory.path().join(PROJECT_CACHE_PATH), "broken").unwrap();
        fs::write(
            directory
                .path()
                .join(MODULE_CACHE_DIR)
                .join("entry.cache.json"),
            format!(r#"{{ "CommonInfo": {{ "{TARGET_KEY}": "default" }} }}"#),
        )
        .unwrap();
        let selection = discover(
            directory.path(),
            &["entry".to_owned()],
            needs(false, false, true),
        )
        .unwrap();
        assert!(selection.project.is_none());
        assert_eq!(selection.modules.unwrap().modules[0].target, "default");
    }

    #[test]
    fn source_files_are_not_modified_and_discovery_writes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        fixture(directory.path(), "tablet", "release", "tablet");
        let project_path = directory.path().join(PROJECT_CACHE_PATH);
        let module_path = directory
            .path()
            .join(MODULE_CACHE_DIR)
            .join("entry.cache.json");
        let project_before = fs::read(&project_path).unwrap();
        let module_before = fs::read(&module_path).unwrap();
        let entries_before = directory_entries(directory.path());

        discover(
            directory.path(),
            &["entry".to_owned()],
            needs(true, true, true),
        )
        .unwrap();

        assert_eq!(fs::read(project_path).unwrap(), project_before);
        assert_eq!(fs::read(module_path).unwrap(), module_before);
        assert_eq!(directory_entries(directory.path()), entries_before);
    }

    fn directory_entries(root: &Path) -> Vec<PathBuf> {
        let mut entries = Vec::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path.clone());
                }
                entries.push(path);
            }
        }
        entries.sort();
        entries
    }
}
