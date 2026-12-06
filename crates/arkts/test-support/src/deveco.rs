//! The one definition of the opt-in `HAPX_DEVECO_ROOT` contract.
//!
//! `HAPX_DEVECO_ROOT` names the **DevEco Contents directory**: the directory
//! that carries `sdk/default/sdk-pkg.json` (what the SDK track reads) and
//! `Resources/product-info.json` (what the configuration track reads). Two
//! paths spell that directory in practice:
//!
//! * a directly installed bundle, `<...>/DevEco-Studio-<version>.app/Contents`;
//! * the hapx-managed toolchain root,
//!   `<...>/toolchains/api-<api>-ide-<ide>/ide`, which is a symlink to a
//!   bundle's `Contents`.
//!
//! Both are accepted. [`DevEcoRoot::resolve`] records which one it was handed
//! ([`RootShape`]) so a run can report what it actually read, and always
//! exposes the same `contents` directory. The version comes from the
//! installation's own `Resources/product-info.json`, with an explicit
//! `HAPX_DEVECO_VERSION` override and the production
//! [`arkts_lsp::config_lang::detect_version`] path parse as fallbacks — never
//! from the caller's choice of root spelling alone. That is what lets the SDK
//! track (which only needs `sdk/default`) and the configuration track (which
//! needs a version-stamped JAR name) accept the same variable.
//!
//! Two entry points encode the honesty rule:
//!
//! * [`opt_in_root_or_skip`] is for the *permissive* suites — unset/empty
//!   prints the machine-greppable skip line and returns `None`; a set-but-
//!   invalid root fails;
//! * [`required_root`] is for `#[ignore]`d tests — a missing variable or an
//!   invalid root fails loudly, never a silent `ok`.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use arkts_lsp::config_lang::detect_version;

use crate::optin;

/// The variable that names the DevEco Contents directory.
pub const ENV_VAR: &str = "HAPX_DEVECO_ROOT";
/// The explicit version override for an installation whose version is not
/// derivable.
pub const VERSION_ENV_VAR: &str = "HAPX_DEVECO_VERSION";

/// Which spelling of the same Contents directory `HAPX_DEVECO_ROOT` used.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootShape {
    /// A directly installed `.../DevEco-Studio-<version>.app/Contents`.
    DirectContents,
    /// The hapx-managed `.../toolchains/api-<api>-ide-<ide>/ide` symlink.
    HapxToolchain,
}

impl RootShape {
    /// The name a run prints so the log records which shape it was given.
    pub fn name(self) -> &'static str {
        match self {
            RootShape::DirectContents => "direct-contents",
            RootShape::HapxToolchain => "hapx-toolchain",
        }
    }
}

/// Where a [`Version`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionSource {
    /// `Resources/product-info.json`'s own `version` field.
    ProductInfo,
    /// The explicit `HAPX_DEVECO_VERSION` override.
    Environment,
    /// The path's `-ide-<version>` or `<name>-<version>.app` segment.
    Path,
}

/// A resolved DevEco version and the evidence for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    pub value: String,
    pub source: VersionSource,
}

/// A normalized DevEco Contents directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevEcoRoot {
    contents: PathBuf,
    shape: RootShape,
}

impl DevEcoRoot {
    /// Normalize a raw `HAPX_DEVECO_ROOT` value.
    ///
    /// A set-but-invalid root is an error, never a fallback to a guessed
    /// install: the path must be a directory that looks like a DevEco Contents
    /// directory (it carries `Resources/product-info.json` or
    /// `sdk/default/sdk-pkg.json`).
    pub fn resolve(raw: &Path) -> Result<DevEcoRoot, String> {
        if raw.as_os_str().is_empty() {
            return Err(format!("{ENV_VAR} is empty"));
        }
        if !raw.is_dir() {
            return Err(format!("{ENV_VAR}={} is not a directory", raw.display()));
        }
        if !is_contents(raw) {
            return Err(format!(
                "{ENV_VAR}={} is not a DevEco Studio Contents directory: it holds neither \
                 Resources/product-info.json nor sdk/default/sdk-pkg.json",
                raw.display()
            ));
        }
        Ok(DevEcoRoot {
            contents: raw.to_path_buf(),
            shape: shape_of(raw),
        })
    }

    /// The DevEco Contents directory.
    pub fn contents(&self) -> &Path {
        &self.contents
    }

    /// Which spelling the environment used.
    pub fn shape(&self) -> RootShape {
        self.shape
    }

    /// `<contents>/sdk/default`, checked only for existence, not for metadata.
    pub fn platform(&self) -> PathBuf {
        self.contents.join("sdk/default")
    }

    /// `<contents>/sdk/default`, which must hold `sdk-pkg.json`.
    pub fn platform_dir(&self) -> Result<PathBuf, String> {
        let platform = self.platform();
        let pkg = platform.join("sdk-pkg.json");
        if !pkg.is_file() {
            return Err(format!(
                "{ENV_VAR} must name a DevEco Studio Contents directory holding \
                 sdk/default/sdk-pkg.json; {} is missing (see docs/verification.md)",
                pkg.display()
            ));
        }
        Ok(platform)
    }

    /// The installation's version, using the process environment's override.
    pub fn version(&self) -> Result<Version, String> {
        self.version_with(std::env::var_os(VERSION_ENV_VAR))
    }

    /// [`version`](Self::version) with the override supplied explicitly, so the
    /// product-info and path fallbacks are testable hermetically.
    pub fn version_with(&self, override_value: Option<OsString>) -> Result<Version, String> {
        if let Some(value) = override_value.filter(|value| !value.is_empty()) {
            return Ok(Version {
                value: value.to_string_lossy().into_owned(),
                source: VersionSource::Environment,
            });
        }
        if let Some(value) = product_info_version(&self.contents) {
            return Ok(Version {
                value,
                source: VersionSource::ProductInfo,
            });
        }
        detect_version(&self.contents)
            .map(|value| Version {
                value,
                source: VersionSource::Path,
            })
            .map_err(|reason| format!("{reason} (set {VERSION_ENV_VAR} to name it explicitly)"))
    }
}

/// Whether `path` looks like a DevEco Contents directory at all.
fn is_contents(path: &Path) -> bool {
    path.join("Resources/product-info.json").is_file()
        || path.join("sdk/default/sdk-pkg.json").is_file()
}

/// The `version` field of the installation's own `Resources/product-info.json`.
pub fn product_info_version(contents: &Path) -> Option<String> {
    let text = std::fs::read_to_string(contents.join("Resources/product-info.json")).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    value
        .get("version")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Which spelling of the Contents directory `path` is.
fn shape_of(path: &Path) -> RootShape {
    let managed = path
        .file_name()
        .is_some_and(|name| name == std::ffi::OsStr::new("ide"))
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name.to_string_lossy().contains("-ide-"));
    if managed {
        RootShape::HapxToolchain
    } else {
        RootShape::DirectContents
    }
}

/// The permissive opt-in entry point: `None` means the environment did not opt
/// in, so the test skips (after printing the greppable line). A set-but-invalid
/// root fails loudly.
pub fn opt_in_root_or_skip(context: &str) -> Option<DevEcoRoot> {
    match optin::requested(ENV_VAR) {
        Some(raw) => Some(
            DevEcoRoot::resolve(&raw)
                .unwrap_or_else(|reason| optin::fail_missing(&format!("{context}: {reason}"))),
        ),
        None => {
            optin::skip(&format!(
                "{ENV_VAR} is not set: {context} is disabled (it reads a real DevEco installation)"
            ));
            None
        }
    }
}

/// The `#[ignore]`d opt-in entry point: a missing variable or an invalid root
/// fails loudly with the greppable marker.
pub fn required_root(context: &str) -> DevEcoRoot {
    match optin::requested(ENV_VAR) {
        Some(raw) => DevEcoRoot::resolve(&raw)
            .unwrap_or_else(|reason| optin::fail_missing(&format!("{context}: {reason}"))),
        None => optin::fail_missing(&format!(
            "{ENV_VAR} is not set: {context} requires a DevEco Studio Contents directory"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_contents(dir: &Path, version: Option<&str>) {
        std::fs::create_dir_all(dir.join("sdk/default")).expect("sdk/default");
        std::fs::write(dir.join("sdk/default/sdk-pkg.json"), "{}").expect("sdk metadata");
        if let Some(version) = version {
            std::fs::create_dir_all(dir.join("Resources")).expect("Resources");
            std::fs::write(
                dir.join("Resources/product-info.json"),
                format!("{{\"version\":\"{version}\"}}"),
            )
            .expect("product info");
        }
    }

    /// The two root shapes the opt-in tracks disagree about must resolve to the
    /// same Contents directory, with the shape recorded and the version read
    /// from the installation rather than guessed from the spelling.
    #[test]
    fn both_root_shapes_resolve_to_the_same_version() {
        let temp = tempfile::tempdir().expect("tempdir");
        let direct = temp.path().join("DevEco-Studio-26.0.0.821.app/Contents");
        let managed = temp
            .path()
            .join("toolchains/api-26.0.0.105-ide-26.0.0.821/ide");
        write_contents(&direct, Some("26.0.0.821"));
        write_contents(&managed, Some("26.0.0.821"));

        let direct = DevEcoRoot::resolve(&direct).expect("a direct Contents root");
        let managed = DevEcoRoot::resolve(&managed).expect("a managed toolchain root");

        assert_eq!(direct.shape(), RootShape::DirectContents);
        assert_eq!(managed.shape(), RootShape::HapxToolchain);
        assert_eq!(
            direct.version_with(None).expect("direct version").value,
            "26.0.0.821"
        );
        assert_eq!(
            managed.version_with(None).expect("managed version").value,
            "26.0.0.821"
        );
        assert_eq!(
            managed.version_with(None).expect("managed version").source,
            VersionSource::ProductInfo
        );
        assert_eq!(
            direct.platform_dir().expect("direct platform"),
            direct.contents().join("sdk/default")
        );
        assert_eq!(
            managed.platform_dir().expect("managed platform"),
            managed.contents().join("sdk/default")
        );
    }

    /// The regression for the version defect: a hapx-managed root whose path
    /// segment spells `api-<api>-ide-<ide>` must yield the IDE version from the
    /// installation, not the whole directory name the old parent-name parse
    /// returned.
    #[test]
    fn a_managed_root_reports_the_installed_ide_version_not_its_directory_name() {
        let temp = tempfile::tempdir().expect("tempdir");
        let managed = temp
            .path()
            .join("hapx-deveco-api-26.0.0.105-ide-26.0.0.821/ide");
        write_contents(&managed, Some("26.0.0.821"));
        let root = DevEcoRoot::resolve(&managed).expect("a managed root");
        let version = root.version_with(None).expect("a version");
        assert_eq!(version.value, "26.0.0.821");
        assert_ne!(version.value, "api-26.0.0.105-ide-26.0.0.821");
    }

    /// The explicit override wins, and with no product info the path parse is
    /// the fallback so a sparse fixture still names a version.
    #[test]
    fn the_version_prefers_the_override_then_the_product_info_then_the_path() {
        let temp = tempfile::tempdir().expect("tempdir");
        let managed = temp
            .path()
            .join("toolchains/api-26.0.0.105-ide-26.0.0.821/ide");
        write_contents(&managed, None);
        let root = DevEcoRoot::resolve(&managed).expect("a managed root");

        let from_path = root.version_with(None).expect("a path version");
        assert_eq!(from_path.value, "26.0.0.821");
        assert_eq!(from_path.source, VersionSource::Path);

        let overridden = root
            .version_with(Some(OsString::from("1.2.3")))
            .expect("an override");
        assert_eq!(overridden.value, "1.2.3");
        assert_eq!(overridden.source, VersionSource::Environment);

        write_contents(&managed, Some("9.9.9"));
        let from_product = root.version_with(None).expect("a product-info version");
        assert_eq!(from_product.value, "9.9.9");
        assert_eq!(from_product.source, VersionSource::ProductInfo);

        let still_overridden = root
            .version_with(Some(OsString::from("1.2.3")))
            .expect("an override");
        assert_eq!(still_overridden.value, "1.2.3");
    }

    /// A set-but-invalid root is an error, never a silent fallback.
    #[test]
    fn an_invalid_root_is_an_error() {
        let temp = tempfile::tempdir().expect("tempdir");
        assert!(DevEcoRoot::resolve(temp.path()).is_err(), "an empty dir");
        assert!(
            DevEcoRoot::resolve(&temp.path().join("absent")).is_err(),
            "a path that is not a directory"
        );
        let missing_pkg = temp.path().join("Contents");
        std::fs::create_dir_all(missing_pkg.join("Resources")).expect("Resources");
        std::fs::write(
            missing_pkg.join("Resources/product-info.json"),
            "{\"version\":\"1.0.0\"}",
        )
        .expect("product info");
        let root = DevEcoRoot::resolve(&missing_pkg).expect("product-info makes it a Contents");
        assert!(
            root.platform_dir().is_err(),
            "sdk/default/sdk-pkg.json is still required by the SDK track"
        );
    }
}
