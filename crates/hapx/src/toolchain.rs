use std::{
    cmp::Ordering,
    env,
    ffi::{OsStr, OsString},
    fs,
    io::{self, ErrorKind},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail};
#[cfg(target_os = "macos")]
use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use crate::output::UsageError;

/// The user-global default selection link inside the toolchain registry.
///
/// `default` is a selectable alias name, never a registration: [`ToolchainStore::list`]
/// skips it so it cannot be reported as a registered toolchain, and
/// [`ToolchainStore::selectable_names`] adds it back only while the link is legal.
pub const DEFAULT_LINK_NAME: &str = "default";

/// Registration status recorded by [`ToolchainStore::list`] when the hapx
/// component link exists but its external installation does not.
const STATUS_MISSING: &str = "missing";

#[derive(Debug, Clone, Serialize)]
pub struct Toolchain {
    pub kind: String,
    pub main: String,
    pub name: String,
    pub root: PathBuf,
    pub sdk: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarmonyApiLevel {
    pub level: u32,
    pub version: String,
}

impl Toolchain {
    pub fn harmony_api_levels(&self) -> Result<Vec<HarmonyApiLevel>> {
        let sdk = read_json(&self.root.join("sdk/default/sdk-pkg.json"))?;
        let default_level = sdk
            .pointer("/data/apiVersion")
            .and_then(Value::as_str)
            .context("cannot detect the bundled SDK API version")?
            .parse::<u32>()
            .context("the bundled SDK API version is not an integer")?;
        let config = read_json(&self.hos_config_path()?)?;
        let mapper = config
            .get("osVersionMapper")
            .and_then(Value::as_object)
            .context("hvigor hos-config.json has no osVersionMapper")?;
        let mut levels = Vec::new();
        for (platform, apis) in mapper {
            let Some(apis) = apis.as_str() else {
                continue;
            };
            for api in apis.split(',').map(str::trim) {
                let level = api
                    .split('.')
                    .next()
                    .and_then(|value| value.parse::<u32>().ok());
                let Some(level) = level.filter(|level| *level <= default_level) else {
                    continue;
                };
                let version = if level >= 26 {
                    api.to_owned()
                } else {
                    format!("{platform}({api})")
                };
                levels.push(HarmonyApiLevel { level, version });
            }
        }
        levels.sort_by_key(|api| api.level);
        levels.dedup_by_key(|api| api.level);
        Ok(levels)
    }

    pub fn default_harmony_api_level(&self) -> Result<u32> {
        let sdk = read_json(&self.root.join("sdk/default/sdk-pkg.json"))?;
        sdk.pointer("/data/apiVersion")
            .and_then(Value::as_str)
            .context("cannot detect the bundled SDK API version")?
            .parse::<u32>()
            .context("the bundled SDK API version is not an integer")
    }

    pub fn model_version(&self) -> Result<String> {
        let sdk = read_json(&self.root.join("sdk/default/sdk-pkg.json"))?;
        sdk.pointer("/data/platformVersion")
            .and_then(Value::as_str)
            .context("cannot detect the bundled SDK platform version")
            .map(str::to_owned)
    }

    fn hos_config_path(&self) -> Result<PathBuf> {
        let hvigor = if self.kind == "clt" {
            self.root.join("hvigor")
        } else {
            self.root.join("tools/hvigor")
        };
        let relative = Path::new(
            "hvigor-ohos-plugin/node_modules/@ohos/hos-sdkmanager-common/build/res/hos-config.json",
        );
        let candidates = [
            hvigor.join(relative),
            hvigor
                .join("hvigor/node_modules/@ohos/hvigor-ohos-plugin")
                .join(relative.strip_prefix("hvigor-ohos-plugin").unwrap()),
        ];
        candidates
            .into_iter()
            .find(|path| path.is_file())
            .with_context(|| {
                format!(
                    "cannot find hvigor's HarmonyOS API version map under {}",
                    hvigor.display()
                )
            })
    }

    pub fn registration_root(&self) -> &Path {
        let Some(parent) = self.root.parent() else {
            return &self.root;
        };
        let is_managed_component = self.root.file_name().and_then(|value| value.to_str())
            == Some(self.kind.as_str())
            && parent.file_name().and_then(|value| value.to_str()) == Some(self.name.as_str());
        if is_managed_component {
            parent
        } else {
            &self.root
        }
    }

    pub fn node(&self) -> PathBuf {
        self.root.join(if self.kind == "clt" {
            "tool/node/bin/node"
        } else {
            "tools/node/bin/node"
        })
    }
    pub fn ohpm(&self) -> PathBuf {
        self.root.join(if self.kind == "clt" {
            "ohpm/bin/ohpm"
        } else {
            "tools/ohpm/bin/ohpm"
        })
    }
    pub fn hvigorw(&self) -> PathBuf {
        self.root.join(if self.kind == "clt" {
            "hvigor/bin/hvigorw.js"
        } else {
            "tools/hvigor/bin/hvigorw.js"
        })
    }
    pub fn hdc(&self) -> PathBuf {
        self.root.join("sdk/default/openharmony/toolchains/hdc")
    }
    pub fn hap_sign_tool(&self) -> PathBuf {
        self.root
            .join("sdk/default/openharmony/toolchains/lib/hap-sign-tool.jar")
    }

    /// The SDK **platform directory** of this toolchain: `<root>/sdk/default`.
    ///
    /// This is the layout both installed shapes share: the platform directory
    /// holds `openharmony/`, `hms/` and `sdk-pkg.json` directly. The path is a
    /// pure projection of [`root`](Self::root) — whether the directory exists,
    /// and whether it declares a package, is not decided here. Callers that
    /// need a usable SDK ask [`sdk_root`](Self::sdk_root); callers that treat an
    /// absent environment as a valid state (the checker, which announces it)
    /// take this path as given.
    pub fn sdk_platform_dir(&self) -> PathBuf {
        self.root.join("sdk").join("default")
    }

    /// The SDK platform directory, validated as an installed SDK.
    ///
    /// The identity file `sdk-pkg.json` is what tells an installed SDK from an
    /// empty directory. Both the toolchain name and the checked path appear in
    /// the error, so the message is actionable.
    pub fn sdk_root(&self) -> Result<PathBuf> {
        let sdk_root = self.sdk_platform_dir();
        if !sdk_root.is_dir() {
            bail!(
                "toolchain '{}' has no SDK at {}; relink the toolchain or reinstall DevEco Studio, then run `hapx toolchain refresh`",
                self.name,
                sdk_root.display()
            );
        }
        let identity = sdk_root.join("sdk-pkg.json");
        if !identity.is_file() {
            bail!(
                "toolchain '{}' has no SDK identity file at {}; the SDK is incomplete — relink the toolchain or reinstall DevEco Studio",
                self.name,
                identity.display()
            );
        }
        Ok(sdk_root)
    }

    pub fn emulator(&self) -> PathBuf {
        self.root.join("tools/emulator/Emulator")
    }
    pub fn java(&self) -> PathBuf {
        let linked = self.store_dir().join("jre");
        let root = fs::canonicalize(linked).unwrap_or_else(|_| self.root.join("jbr"));
        let mac = root.join("Contents/Home/bin/java");
        if mac.is_file() {
            mac
        } else {
            root.join("bin/java")
        }
    }

    /// The environment the toolchain's external tools run with.
    ///
    /// This is the one definition of `DEVECO_SDK_HOME`, `JAVA_HOME` and the
    /// `PATH` prefix an hvigor/ohpm invocation observes: `DEVECO_SDK_HOME` is
    /// the toolchain's SDK root, `JAVA_HOME` the bundled JRE (or the
    /// hapx-managed `jre` link), and `PATH` starts with that JRE's `bin`
    /// directory before the caller's inherited `PATH`. A preparation plan
    /// captures the returned pairs instead of re-deriving them, so `build`,
    /// `sync` and `clean` cannot disagree about the environment they ran in.
    pub fn tool_environment(
        &self,
        inherited_path: Option<&OsStr>,
    ) -> Result<Vec<(OsString, OsString)>> {
        let mut environment = vec![(
            OsString::from("DEVECO_SDK_HOME"),
            self.root.join("sdk").into_os_string(),
        )];
        let java = self.java();
        if let Some(bin) = java.parent() {
            environment.push((
                OsString::from("JAVA_HOME"),
                bin.parent().unwrap_or(bin).as_os_str().to_owned(),
            ));
            environment.push((
                OsString::from("PATH"),
                std::env::join_paths(
                    std::iter::once(bin.to_path_buf())
                        .chain(inherited_path.into_iter().flat_map(std::env::split_paths)),
                )?,
            ));
        }
        Ok(environment)
    }
    pub fn store_dir(&self) -> PathBuf {
        crate::paths::discover()
            .expect("directory overrides are validated at startup")
            .data
            .join("toolchains")
            .join(&self.name)
    }
}

#[derive(Debug)]
pub struct ToolchainStore {
    pub root: PathBuf,
}

/// Process-wide overrides can be validated before a client selects its project.
pub(crate) fn global_selection(requested: Option<&str>) -> Option<String> {
    requested
        .map(str::to_owned)
        .or_else(|| env::var("HAPX_TOOLCHAIN").ok())
}

impl ToolchainStore {
    pub fn open() -> Result<Self> {
        let root = crate::paths::discover()?.data.join("toolchains");
        fs::create_dir_all(&root)
            .with_context(|| format!("failed to create {}", root.display()))?;
        Ok(Self { root })
    }

    pub fn list(&self) -> Result<Vec<Toolchain>> {
        let mut result = Vec::new();
        for entry in fs::read_dir(&self.root)? {
            let entry = entry?;
            if entry.file_name() == DEFAULT_LINK_NAME {
                continue;
            }
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let ide = entry.path().join("ide");
            let clt = entry.path().join("clt");
            let (kind, link) = if path_entry_exists(&ide)? {
                ("ide", ide)
            } else if path_entry_exists(&clt)? {
                ("clt", clt)
            } else {
                continue;
            };
            let status = if link.exists() { "ok" } else { STATUS_MISSING };
            // Keep the hapx-managed path visible. The link target is an implementation
            // detail and may live in an external DevEco installation.
            let root = link;
            let (sdk, main) = if let Some(versions) = snapshot_versions(&name, kind) {
                versions
            } else if status == "missing" {
                ("unknown".to_owned(), "unknown".to_owned())
            } else {
                detect_versions(&root, kind)?
            };
            result.push(Toolchain {
                kind: kind.to_owned(),
                main,
                name,
                root,
                sdk,
                status: status.to_owned(),
            });
        }
        result.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(result)
    }

    pub fn names(&self) -> Result<Vec<String>> {
        Ok(self
            .list()?
            .into_iter()
            .map(|toolchain| toolchain.name)
            .collect())
    }

    /// The exact names an explicit selection may use: every registered full name
    /// plus [`DEFAULT_LINK_NAME`] while the user-global link is legal.
    ///
    /// Shell completion and the resolver read this same set, so the candidates a
    /// shell offers never drift from the names execution accepts. A completion may
    /// narrow the list by the typed prefix; that filtering is not selection, and
    /// resolution still requires a complete name.
    pub fn selectable_names(&self) -> Result<Vec<String>> {
        let mut names = self.names()?;
        if self.is_legal_default() {
            names.push(DEFAULT_LINK_NAME.to_owned());
        }
        Ok(names)
    }

    /// Whether `default` currently names a legal selection.
    ///
    /// Only a well-formed relative link that points at a registered toolchain
    /// counts. A missing, dangling, malformed link or one whose target is no
    /// longer registered is not selectable, so it is neither offered by completion
    /// nor silently resolved to some other installation.
    fn is_legal_default(&self) -> bool {
        matches!(self.default_name(), Ok(Some(_)))
    }

    /// Resolve an explicit selection value by exact, case-sensitive name.
    ///
    /// `default` is followed through the user-global link; every other value has
    /// to equal a registered name. Missing installations remain inspectable.
    fn select_registration(&self, registered: &[Toolchain], requested: &str) -> Result<Toolchain> {
        let name = if requested == DEFAULT_LINK_NAME {
            self.default_name()?.ok_or_else(|| {
                UsageError(format!(
                    "no user default toolchain is set; '{DEFAULT_LINK_NAME}' selects through the default link created by `hapx toolchain default <NAME>`"
                ))
            })?
        } else {
            requested.to_owned()
        };
        select_registered(registered, &name)
    }

    /// Select an exact registration (or default alias) for inspection and link
    /// maintenance, including registrations whose external installation is gone.
    pub fn find_selected_registration(&self, requested: &str) -> Result<Toolchain> {
        self.select_registration(&self.list()?, requested)
    }

    fn select_explicit(&self, registered: &[Toolchain], requested: &str) -> Result<Toolchain> {
        let toolchain = self.select_registration(registered, requested)?;
        if toolchain.status == STATUS_MISSING {
            bail!(
                "toolchain '{}' is registered but its installation is missing at {}; run `hapx toolchain refresh {}` or relink it with `hapx toolchain link <ROOT> --replace`",
                toolchain.name,
                toolchain.root.display(),
                toolchain.name
            );
        }
        Ok(toolchain)
    }

    pub fn resolve(&self, requested: Option<&str>, project: &Path) -> Result<Toolchain> {
        self.resolve_available(requested, project)?.ok_or_else(|| {
            UsageError("no DevEco Studio or Command Line Tools installation found; run `hapx toolchain link <path>`".to_owned()).into()
        })
    }

    /// Resolve an optional installation for consumers whose baseline needs no SDK.
    /// Explicit selections, unreadable registrations, and unreadable or invalid
    /// configuration still report their errors instead of falling back.
    pub fn resolve_available(
        &self,
        requested: Option<&str>,
        project: &Path,
    ) -> Result<Option<Toolchain>> {
        let registered = self.list()?;
        let selection = match global_selection(requested) {
            Some(selection) => Some(selection),
            None => match project_selection(project)? {
                Some(project) => Some(project),
                None => home_selection(project)?,
            },
        };
        if let Some(selection) = selection {
            return self.select_explicit(&registered, &selection).map(Some);
        }
        if let Some(name) = self.default_name()? {
            // The default link names a registration exactly, so it selects that
            // registration even when the name is also a prefix of another one.
            return select_registered(&registered, &name).map(Some);
        }
        match registered.len() {
            0 => Ok(automatic_toolchain()),
            1 => Ok(Some(registered[0].clone())),
            _ => Err(UsageError(
                "multiple toolchains are registered; select one with --toolchain or `hapx toolchain use <prefix>`".to_owned(),
            )
            .into()),
        }
    }

    /// Resolve the management subcommands' `NAME-OR-PREFIX` argument.
    ///
    /// This is the independent prefix interface of `hapx toolchain view`, `use`,
    /// `unlink`, `default` and `refresh`. deliberately left
    /// its contract alone: unlike the global `--toolchain` selection, a unique
    /// segment prefix still resolves here and an ambiguous one still reports
    /// ambiguity. See [`unique_match`].
    pub fn find(&self, prefix: &str) -> Result<Toolchain> {
        unique_match(&self.list()?, prefix)
    }

    pub fn unlink(&self, prefix: &str, dry_run: bool) -> Result<Toolchain> {
        let toolchain = self.find(prefix)?;
        let was_default = self.default_link_name()?.as_deref() == Some(toolchain.name.as_str());
        if !dry_run {
            fs::remove_dir_all(self.root.join(&toolchain.name))?;
            if was_default {
                self.unset_default()?;
            }
        }
        Ok(toolchain)
    }

    pub fn is_default(&self, name: &str) -> Result<bool> {
        Ok(self.default_link_name()?.as_deref() == Some(name))
    }

    pub fn prune_stale_default(&self, dry_run: bool) -> Result<Option<String>> {
        let Some(name) = self.default_link_name()? else {
            return Ok(None);
        };
        if self.list()?.iter().any(|toolchain| toolchain.name == name) {
            return Ok(None);
        }
        if !dry_run {
            self.unset_default()?;
        }
        Ok(Some(name))
    }

    pub fn default_name(&self) -> Result<Option<String>> {
        let Some(name) = self.default_link_name()? else {
            return Ok(None);
        };
        if !self.list()?.iter().any(|toolchain| toolchain.name == name) {
            // The default link is well-formed but names a toolchain that is no
            // longer registered: an unresolvable selection, so it carries the
            // usage exit code. A malformed default link (not a symlink, a bad
            // target) stays a plain store fault from `default_link_name`.
            return Err(UsageError(format!("default toolchain '{name}' is not registered")).into());
        }
        Ok(Some(name))
    }

    fn default_link_name(&self) -> Result<Option<String>> {
        let link = self.root.join(DEFAULT_LINK_NAME);
        let metadata = match fs::symlink_metadata(&link) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("failed to inspect {}", link.display()));
            }
        };
        if !metadata.file_type().is_symlink() {
            bail!("{} is not a symbolic link", link.display());
        }
        let target =
            fs::read_link(&link).with_context(|| format!("failed to read {}", link.display()))?;
        let mut components = target.components();
        let Some(Component::Normal(name)) = components.next() else {
            bail!(
                "{} must point to a registered toolchain by name",
                link.display()
            );
        };
        if components.next().is_some() {
            bail!(
                "{} must point to a registered toolchain by name",
                link.display()
            );
        }
        let name = name
            .to_str()
            .context("default toolchain name is not valid UTF-8")?
            .to_owned();
        Ok(Some(name))
    }

    pub fn set_default(&self, name: &str) -> Result<()> {
        if !self.list()?.iter().any(|toolchain| toolchain.name == name) {
            bail!("toolchain '{name}' is not registered");
        }
        let link = self.root.join(DEFAULT_LINK_NAME);
        match fs::symlink_metadata(&link) {
            Ok(metadata) if !metadata.file_type().is_symlink() => {
                bail!("{} exists and is not a symbolic link", link.display());
            }
            Ok(_) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("failed to inspect {}", link.display()));
            }
        }
        let temporary = self
            .root
            .join(format!(".default-{}.tmp", std::process::id()));
        match fs::remove_file(&temporary) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("failed to remove stale default link"),
        }
        create_dir_link(Path::new(name), &temporary)
            .with_context(|| format!("failed to create {}", temporary.display()))?;
        if let Err(error) = replace_link(&temporary, &link) {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
        Ok(())
    }

    pub fn unset_default(&self) -> Result<bool> {
        let link = self.root.join(DEFAULT_LINK_NAME);
        let metadata = match fs::symlink_metadata(&link) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(error).with_context(|| format!("failed to inspect {}", link.display()));
            }
        };
        if !metadata.file_type().is_symlink() {
            bail!("{} is not a symbolic link", link.display());
        }
        remove_dir_link(&link).with_context(|| format!("failed to remove {}", link.display()))?;
        Ok(true)
    }

    pub fn link(&self, root: &Path, replace: bool, dry_run: bool) -> Result<Toolchain> {
        let mut toolchain = probe(root)?;
        let destination = self.root.join(&toolchain.name);
        if destination.exists() && !replace {
            bail!(
                "toolchain '{}' already exists; use --replace",
                toolchain.name
            );
        }
        if dry_run {
            return Ok(toolchain);
        }
        if destination.exists() {
            fs::remove_dir_all(&destination)?;
        }
        fs::create_dir_all(&destination)?;
        create_dir_link(&toolchain.root, &destination.join(&toolchain.kind))?;
        let jre = toolchain.root.join("jbr");
        if jre.exists() {
            create_dir_link(&jre, &destination.join("jre"))?;
        }
        toolchain.root = destination.join(&toolchain.kind);
        Ok(toolchain)
    }
}

fn path_entry_exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("failed to inspect {}", path.display())),
    }
}

pub fn probe(input: &Path) -> Result<Toolchain> {
    let canonical = input
        .canonicalize()
        .with_context(|| format!("{} does not exist", input.display()))?;
    let is_app_bundle = canonical
        .extension()
        .is_some_and(|value| value.eq_ignore_ascii_case("app"));
    let bundle_root = if is_app_bundle {
        Some(canonical.as_path())
    } else if canonical
        .file_name()
        .is_some_and(|value| value == "Contents")
    {
        canonical.parent()
    } else {
        None
    };
    if let Some(bundle_root) = bundle_root
        && !is_deveco_studio_bundle(bundle_root)
    {
        bail!(
            "{} is not a DevEco Studio bundle (CFBundleName must be `DevEco Studio`)",
            bundle_root.display()
        );
    }
    let root = if is_app_bundle {
        canonical.join("Contents")
    } else {
        canonical
    };
    let kind = if root.join("Resources/product-info.json").is_file() || root.join("tools").is_dir()
    {
        "ide"
    } else {
        "clt"
    };
    let (sdk, main) = detect_versions(&root, kind)?;
    let name = format!("api-{sdk}-{kind}-{main}");
    Ok(Toolchain {
        kind: kind.to_owned(),
        main,
        name,
        root,
        sdk,
        status: "ok".to_owned(),
    })
}

fn detect_versions(root: &Path, kind: &str) -> Result<(String, String)> {
    let sdk_value = read_json(&root.join("sdk/default/sdk-pkg.json"))?;
    let sdk = sdk_value
        .pointer("/data/version")
        .and_then(Value::as_str)
        .or_else(|| {
            sdk_value
                .pointer("/data/platformVersion")
                .and_then(Value::as_str)
        })
        .context("cannot detect the bundled SDK version")?
        .to_owned();
    let main = if kind == "ide" {
        read_json(&root.join("Resources/product-info.json"))?
            .get("version")
            .and_then(Value::as_str)
            .context("cannot detect the DevEco Studio version")?
            .to_owned()
    } else {
        let path = root.join("version.txt");
        let contents = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        clt_version(&contents)
            .context("cannot detect the Command Line Tools version in version.txt")?
            .to_owned()
    };
    Ok((sdk, main))
}

fn clt_version(contents: &str) -> Option<&str> {
    contents.lines().find_map(|line| {
        let line = line.trim().strip_prefix('#')?.trim();
        let (key, value) = line.split_once(':')?;
        (key.trim() == "Version")
            .then(|| value.trim())
            .filter(|value| !value.is_empty())
    })
}

fn snapshot_versions(name: &str, kind: &str) -> Option<(String, String)> {
    let rest = name.strip_prefix("api-")?;
    let (sdk, main) = rest.split_once(&format!("-{kind}-"))?;
    Some((sdk.to_owned(), main.to_owned()))
}

fn read_json(path: &Path) -> Result<Value> {
    serde_json::from_str(
        &fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?,
    )
    .with_context(|| format!("invalid JSON in {}", path.display()))
}

/// Select a registration by its exact, case-sensitive full name.
///
/// Pure: it reads only the supplied registered names, so the same rules hold for
/// candidates a test builds in memory and for registrations found on disk, and no
/// name is constrained to the `api-<sdk>-<kind>-<main>` shape. A name that is also
/// a prefix of another registered name matches itself and cannot report ambiguity,
/// because nothing but byte-for-byte equality is compared.
pub(crate) fn select_registered(registered: &[Toolchain], requested: &str) -> Result<Toolchain> {
    if let Some(toolchain) = registered
        .iter()
        .find(|candidate| candidate.name == requested)
    {
        return Ok(toolchain.clone());
    }
    Err(diagnose_selection(registered, requested).error(requested))
}

/// Why an exact selection failed, classified from the registered names only.
///
/// The distinction is what makes a legacy short prefix actionable: the removed
/// prefix rules would still have narrowed it to one or more registrations, so the
/// error can name them instead of only reporting that nothing was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SelectionMiss {
    /// A registered name differs only by case.
    WrongCase(Vec<String>),
    /// The value would have matched under the prefix rules removed.
    LegacyPrefix(Vec<String>),
    /// No registered name relates to the value.
    Unknown,
}

impl SelectionMiss {
    /// Render the miss as a usage error: every shape states that an exact,
    /// case-sensitive full name is required and points at `hapx toolchain list`.
    fn error(self, requested: &str) -> anyhow::Error {
        let message = match self {
            Self::WrongCase(names) => format!(
                "toolchain '{requested}' was not found; registered toolchain names are matched exactly and are case-sensitive, so use one of: {} (run `hapx toolchain list`)",
                names.join(", ")
            ),
            Self::LegacyPrefix(names) => format!(
                "toolchain '{requested}' was not found; selecting a toolchain by name prefix is no longer supported, so migrate this selection to one of its full registered names: {} (run `hapx toolchain list`)",
                names.join(", ")
            ),
            Self::Unknown => format!(
                "toolchain '{requested}' was not found; --toolchain, HAPX_TOOLCHAIN and toolchain configuration all select by an exact, case-sensitive registered toolchain name (run `hapx toolchain list` to see them)"
            ),
        };
        UsageError(message).into()
    }
}

/// Classify a value that did not match any registered name exactly.
///
/// Diagnostics only: this never selects a toolchain, so widening the search here
/// cannot reintroduce prefix resolution.
pub(crate) fn diagnose_selection(registered: &[Toolchain], requested: &str) -> SelectionMiss {
    let folded = registered
        .iter()
        .filter(|candidate| candidate.name.eq_ignore_ascii_case(requested))
        .map(|candidate| candidate.name.clone())
        .collect::<Vec<_>>();
    if !folded.is_empty() {
        return SelectionMiss::WrongCase(folded);
    }
    let prefixed = registered
        .iter()
        .filter(|candidate| segment_prefix(&candidate.name, requested))
        .map(|candidate| candidate.name.clone())
        .collect::<Vec<_>>();
    if !prefixed.is_empty() {
        return SelectionMiss::LegacyPrefix(prefixed);
    }
    SelectionMiss::Unknown
}

/// Resolve the management subcommands' prefix interface (`NAME-OR-PREFIX`).
///
/// Kept separate from [`select_registered`] on purpose: `hapx toolchain view`,
/// `use`, `unlink`, `default` and `refresh` still accept a unique
/// segment prefix and still report ambiguity, and changed none of that.
/// The global `--toolchain` selection and the configuration and environment values
/// that share its resolver go through [`select_registered`] instead.
fn unique_match(candidates: &[Toolchain], prefix: &str) -> Result<Toolchain> {
    let matches = candidates
        .iter()
        .filter(|tc| tc.name == prefix || segment_prefix(&tc.name, prefix))
        .cloned()
        .collect::<Vec<_>>();
    match matches.len() {
        // A prefix that names zero or several toolchains is an unresolvable
        // selection the caller must fix by changing the name it asked for; it is
        // a discovery failure, so it carries the usage exit code. The store
        // itself was read successfully to reach this point.
        0 => Err(UsageError(format!("toolchain '{prefix}' was not found")).into()),
        1 => Ok(matches[0].clone()),
        _ => Err(UsageError(format!(
            "toolchain prefix '{prefix}' is ambiguous: {}",
            matches
                .iter()
                .map(|tc| tc.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ))
        .into()),
    }
}

/// Segment-boundary prefix test used by the management prefix interface and by
/// [`diagnose_selection`]; it never resolves a global toolchain selection.
fn segment_prefix(name: &str, prefix: &str) -> bool {
    name == prefix
        || name.starts_with(&format!("{prefix}."))
        || name.starts_with(&format!("{prefix}-"))
}

fn default_candidates() -> Vec<PathBuf> {
    // A hermetic test session sets this to keep automatic discovery from
    // scanning the host's applications directories. Explicit registrations
    // remain selectable; only the fallback scan is disabled.
    if env::var_os("HAPX_TEST_DISABLE_TOOLCHAIN_DISCOVERY").is_some() {
        return Vec::new();
    }
    let mut directories = Vec::new();
    if let Some(home) = crate::paths::home_dir() {
        directories.push(home.join("Applications"));
    }
    #[cfg(target_os = "macos")]
    directories.push(PathBuf::from("/Applications"));
    #[cfg(target_os = "windows")]
    for variable in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"] {
        if let Some(path) = env::var_os(variable) {
            directories.push(PathBuf::from(path));
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    directories.extend([PathBuf::from("/opt"), PathBuf::from("/usr/local")]);

    let mut result = Vec::new();
    for directory in directories {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|value| value.eq_ignore_ascii_case("app"))
                || path.join("sdk").is_dir()
            {
                result.push(path);
            }
        }
    }
    result.sort();
    result.dedup();
    result
}

pub(crate) fn scan_installations(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut roots = Vec::new();
    for entry in fs::read_dir(dir).with_context(|| format!("failed to scan {}", dir.display()))? {
        let path = entry?.path();
        let looks_like_install = path
            .extension()
            .is_some_and(|value| value.eq_ignore_ascii_case("app"))
            || path.join("sdk").is_dir();
        if looks_like_install && probe(&path).is_ok() {
            roots.push(path);
        }
    }
    if roots.is_empty() {
        bail!(
            "--scan found no IDE or CLT installation under {}",
            dir.display()
        );
    }
    roots.sort();
    roots.dedup();
    Ok(roots)
}

fn select_default_toolchain(candidates: Vec<Toolchain>) -> Option<Toolchain> {
    let mut ide = candidates
        .iter()
        .filter(|toolchain| toolchain.kind == "ide")
        .cloned()
        .collect::<Vec<_>>();
    if ide.is_empty() {
        ide = candidates;
    }
    ide.into_iter().max_by(|left, right| {
        compare_versions(&left.main, &right.main)
            .then_with(|| compare_versions(&left.sdk, &right.sdk))
            .then_with(|| left.name.cmp(&right.name))
    })
}

pub(crate) fn automatic_toolchain() -> Option<Toolchain> {
    let candidates = default_candidates()
        .into_iter()
        .filter_map(|candidate| probe(&candidate).ok())
        .collect::<Vec<_>>();
    select_default_toolchain(candidates)
}

fn compare_versions(left: &str, right: &str) -> Ordering {
    let left = left
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect::<Vec<_>>();
    let right = right
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect::<Vec<_>>();
    left.cmp(&right)
}

#[cfg(target_os = "macos")]
fn is_deveco_studio_bundle(root: &Path) -> bool {
    let Ok(contents) = fs::read_to_string(root.join("Contents/Info.plist")) else {
        return false;
    };
    let Ok(pattern) = Regex::new(r"(?s)<key>CFBundleName</key>\s*<string>\s*([^<]*?)\s*</string>")
    else {
        return false;
    };
    pattern
        .captures(&contents)
        .and_then(|captures| captures.get(1))
        .is_some_and(|value| value.as_str().trim() == "DevEco Studio")
}

#[cfg(not(target_os = "macos"))]
fn is_deveco_studio_bundle(_root: &Path) -> bool {
    true
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ProjectSelectionSource {
    Local,
    Shared,
}

pub(crate) fn project_selection(project: &Path) -> Result<Option<String>> {
    Ok(project_selection_with_source(project)?.map(|(_, name)| name))
}

pub(crate) fn project_selection_with_source(
    project: &Path,
) -> Result<Option<(ProjectSelectionSource, String)>> {
    let project = project_config_root(project);
    for (file, source) in [
        (".hapx/config.local.toml", ProjectSelectionSource::Local),
        (".hapx/config.toml", ProjectSelectionSource::Shared),
    ] {
        let path = project.join(file);
        let Some(value) = read_config(&path)? else {
            continue;
        };
        if let Some(selection) = toolchain_selection(&path, &value)? {
            return Ok(Some((source, selection)));
        }
    }
    Ok(None)
}

pub(crate) fn project_key(project: &Path) -> Option<String> {
    project_config_root(project)
        .canonicalize()
        .ok()
        .map(|path| path.to_string_lossy().into_owned())
}

pub(crate) fn home_selection(project: &Path) -> Result<Option<String>> {
    let Some(key) = project_key(project) else {
        return Ok(None);
    };
    let path = crate::paths::discover()?.config_file();
    home_selection_at(&path, &key)
}

/// The documents whose content can change which toolchain `resolve_available`
/// selects: the project `.hapx` configuration files, the user configuration,
/// the user-global default link, and the registrations in the toolchain store.
///
/// Exposed for the check watch, so it subscribes exactly the inputs the plan
/// resolution reads instead of guessing. `files` are exact documents;
/// `dirs` are the small directories whose direct children are registration or
/// link names. Missing paths are returned too: the caller watches their nearest
/// existing parent so creation is observed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SelectionWatchInputs {
    pub files: Vec<PathBuf>,
    pub dirs: Vec<PathBuf>,
}

pub(crate) fn selection_watch_inputs(project: &Path) -> Result<SelectionWatchInputs> {
    let mut inputs = SelectionWatchInputs::default();
    let root = project_config_root(project);
    for name in [".hapx/config.local.toml", ".hapx/config.toml"] {
        let file = root.join(name);
        if let Some(parent) = file.parent() {
            inputs.dirs.push(parent.to_path_buf());
        }
        inputs.files.push(file);
    }
    let paths = crate::paths::discover()?;
    let home = paths.config_file();
    if let Some(parent) = home.parent() {
        inputs.dirs.push(parent.to_path_buf());
    }
    inputs.files.push(home);
    let store = paths.data.join("toolchains");
    inputs.dirs.push(store.clone());
    inputs.files.push(store.join(DEFAULT_LINK_NAME));
    if let Ok(entries) = fs::read_dir(&store) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                inputs.dirs.push(entry.path());
            }
        }
    }
    inputs.files.sort();
    inputs.files.dedup();
    inputs.dirs.sort();
    inputs.dirs.dedup();
    Ok(inputs)
}

pub(crate) fn home_selection_at(path: &Path, project_key: &str) -> Result<Option<String>> {
    let Some(value) = read_config(path)? else {
        return Ok(None);
    };
    validate_home_config_schema(path, &value)?;
    home_selection_from(&value, project_key, path)
}

/// The user configuration schema version this binary reads and writes.
pub(crate) const HOME_CONFIG_SCHEMA_VERSION: i64 = 1;

/// Reject a user configuration whose declared schema is not this binary's.
///
/// An absent `schema_version` is the pre-migration document: it reads with the
/// current rules and the next save adds the field. A present but different
/// value is not guessed at, because a newer schema may mean something else by
/// the same keys — reading it would let an older binary apply a selection it
/// does not understand. The error names the file and the expected version, and
/// the caller leaves the document unchanged.
pub(crate) fn validate_home_config_schema(path: &Path, value: &toml::Value) -> Result<()> {
    let Some(declared) = value.get("schema_version") else {
        return Ok(());
    };
    match declared.as_integer() {
        Some(HOME_CONFIG_SCHEMA_VERSION) => Ok(()),
        _ => bail!(
            "unsupported hapx user configuration schema version in {} (expected {})",
            path.display(),
            HOME_CONFIG_SCHEMA_VERSION
        ),
    }
}

fn home_selection_from(
    value: &toml::Value,
    project_key: &str,
    path: &Path,
) -> Result<Option<String>> {
    let Some(overrides) = value.get("overrides") else {
        return Ok(None);
    };
    let overrides = overrides.as_table().with_context(|| {
        format!(
            "field 'overrides' in {} must be a table, found {}",
            path.display(),
            overrides.type_str()
        )
    })?;
    let Some(record) = overrides.get(project_key) else {
        return Ok(None);
    };
    let record = record.as_table().with_context(|| {
        format!(
            "override for '{project_key}' in {} must be a table, found {}",
            path.display(),
            record.type_str()
        )
    })?;
    match record.get("toolchain") {
        None => Ok(None),
        Some(toml::Value::String(name)) => Ok(Some(name.to_owned())),
        Some(other) => bail!(
            "field 'toolchain' in override for '{project_key}' in {} must be a string, found {}",
            path.display(),
            other.type_str()
        ),
    }
}

/// Read one toolchain configuration document.
///
/// `Ok(None)` means the file does not exist, and that is the only case allowed to
/// mean "no configuration". An unreadable file, invalid UTF-8, or invalid TOML is an
/// error that names the path and the reason: silently treating it as an empty table
/// would let a later save overwrite the user's file and erase every other field.
pub(crate) fn read_config(path: &Path) -> Result<Option<toml::Value>> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| {
                format!("cannot read toolchain configuration {}", path.display())
            });
        }
    };
    let value = text.parse::<toml::Value>().with_context(|| {
        format!(
            "cannot parse toolchain configuration {}; the file is left unchanged",
            path.display()
        )
    })?;
    Ok(Some(value))
}

/// Read the optional `toolchain` selection from an already parsed document.
///
/// A document without the field is valid and selects nothing, so resolution keeps
/// falling through the existing priority order. A field that is present but is not a
/// string is a configuration error rather than an invitation to ignore this layer.
pub(crate) fn toolchain_selection(path: &Path, value: &toml::Value) -> Result<Option<String>> {
    match value.get("toolchain") {
        None => Ok(None),
        Some(toml::Value::String(name)) => Ok(Some(name.to_owned())),
        Some(other) => bail!(
            "field 'toolchain' in {} must be a string, found {}",
            path.display(),
            other.type_str()
        ),
    }
}

fn project_config_root(from: &Path) -> PathBuf {
    if let Ok(root) = crate::project::discover_root(from) {
        return root;
    }
    let mut cursor = from.canonicalize().unwrap_or_else(|_| from.to_path_buf());
    loop {
        if cursor.join("hvigor/hvigor-config.json5").is_file()
            || cursor.join(".hapx/config.local.toml").is_file()
            || cursor.join(".hapx/config.toml").is_file()
        {
            return cursor;
        }
        if !cursor.pop() {
            break;
        }
    }
    from.to_path_buf()
}

#[cfg(unix)]
fn create_dir_link(target: &Path, link: &Path) -> Result<()> {
    std::os::unix::fs::symlink(target, link).map_err(Into::into)
}
#[cfg(windows)]
fn create_dir_link(target: &Path, link: &Path) -> Result<()> {
    std::os::windows::fs::symlink_dir(target, link).map_err(Into::into)
}

#[cfg(unix)]
fn replace_link(source: &Path, destination: &Path) -> Result<()> {
    fs::rename(source, destination).map_err(Into::into)
}

#[cfg(windows)]
fn replace_link(source: &Path, destination: &Path) -> Result<()> {
    match remove_dir_link(destination) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    fs::rename(source, destination).map_err(Into::into)
}

/// Remove a directory symbolic link without touching its target. Windows
/// deletes a directory link with `RemoveDirectory`; `DeleteFile` (what
/// `remove_file` calls) reports `ERROR_ACCESS_DENIED` for it.
#[cfg(unix)]
fn remove_dir_link(link: &Path) -> io::Result<()> {
    fs::remove_file(link)
}
#[cfg(windows)]
fn remove_dir_link(link: &Path) -> io::Result<()> {
    fs::remove_dir(link)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn clt_fixture(root: &Path, sdk: &str, main: Option<&str>) {
        write(
            &root.join("sdk/default/sdk-pkg.json"),
            &format!(r#"{{"data":{{"platformVersion":"{sdk}"}}}}"#),
        );
        if let Some(main) = main {
            write(
                &root.join("version.txt"),
                &format!("# Command Line Tools\n# Version: {main}\n"),
            );
        }
    }

    fn ide_fixture(root: &Path, sdk: &str, main: &str) {
        write(
            &root.join("sdk/default/sdk-pkg.json"),
            &format!(r#"{{"data":{{"version":"{sdk}"}}}}"#),
        );
        write(
            &root.join("Resources/product-info.json"),
            &format!(r#"{{"version":"{main}"}}"#),
        );
    }

    #[test]
    fn registered_toolchain_keeps_its_managed_root() {
        let directory = tempfile::tempdir().unwrap();
        let store = ToolchainStore {
            root: directory.path().join("toolchains"),
        };
        let name = "api-26.0.0.32-ide-26.0.0.621";
        let managed_root = store.root.join(name).join("ide");
        let external_root = directory.path().join("DevEco Studio.app/Contents");
        fs::create_dir_all(managed_root.parent().unwrap()).unwrap();
        fs::create_dir_all(&external_root).unwrap();
        create_dir_link(&external_root, &managed_root).unwrap();

        let toolchains = store.list().unwrap();

        assert_eq!(toolchains.len(), 1);
        assert_eq!(toolchains[0].root, managed_root);
        assert_eq!(
            toolchains[0].registration_root(),
            managed_root.parent().unwrap()
        );
        assert_ne!(toolchains[0].root, external_root);
    }

    #[test]
    fn ide_and_clt_use_their_native_tool_layouts() {
        let ide = toolchain("ide", "6.0.0.47", "6.1.1.290");
        assert_eq!(ide.node(), ide.root.join("tools/node/bin/node"));
        assert_eq!(ide.ohpm(), ide.root.join("tools/ohpm/bin/ohpm"));
        assert_eq!(ide.hvigorw(), ide.root.join("tools/hvigor/bin/hvigorw.js"));

        let clt = toolchain("clt", "6.0.2.130", "6.0.2.130");
        assert_eq!(clt.node(), clt.root.join("tool/node/bin/node"));
        assert_eq!(clt.ohpm(), clt.root.join("ohpm/bin/ohpm"));
        assert_eq!(clt.hvigorw(), clt.root.join("hvigor/bin/hvigorw.js"));
    }

    fn toolchain(kind: &str, sdk: &str, main: &str) -> Toolchain {
        Toolchain {
            kind: kind.to_owned(),
            main: main.to_owned(),
            name: format!("api-{sdk}-{kind}-{main}"),
            root: PathBuf::from("/tmp/hapx-test-toolchain"),
            sdk: sdk.to_owned(),
            status: "ok".to_owned(),
        }
    }

    #[test]
    fn reads_harmony_api_levels_and_formats_legacy_versions_from_hvigor() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        write(
            &root.join("sdk/default/sdk-pkg.json"),
            r#"{"data":{"apiVersion":"26","platformVersion":"26.0.0"}}"#,
        );
        write(
            &root.join(
                "tools/hvigor/hvigor-ohos-plugin/node_modules/@ohos/hos-sdkmanager-common/build/res/hos-config.json",
            ),
            r#"{"osVersionMapper":{"4.0.0":"10","6.0.0":"20","6.1.1":"24","6.2.0":"25","26.0.0":"26.0.0","27.0.0":"27.0.0"}}"#,
        );
        let toolchain = Toolchain {
            kind: "ide".to_owned(),
            main: "26.0.0".to_owned(),
            name: "test".to_owned(),
            root: root.to_path_buf(),
            sdk: "26.0.0.23".to_owned(),
            status: "ok".to_owned(),
        };

        assert_eq!(toolchain.default_harmony_api_level().unwrap(), 26);
        assert_eq!(toolchain.model_version().unwrap(), "26.0.0");
        assert_eq!(
            toolchain.harmony_api_levels().unwrap(),
            [
                HarmonyApiLevel {
                    level: 10,
                    version: "4.0.0(10)".to_owned(),
                },
                HarmonyApiLevel {
                    level: 20,
                    version: "6.0.0(20)".to_owned(),
                },
                HarmonyApiLevel {
                    level: 24,
                    version: "6.1.1(24)".to_owned(),
                },
                HarmonyApiLevel {
                    level: 25,
                    version: "6.2.0(25)".to_owned(),
                },
                HarmonyApiLevel {
                    level: 26,
                    version: "26.0.0".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn automatic_selection_prefers_the_highest_ide_version() {
        let selected = select_default_toolchain(vec![
            toolchain("clt", "9.0.0.1", "9.0.0.1"),
            toolchain("ide", "6.0.0.47", "6.0.0.100"),
            toolchain("ide", "6.0.0.47", "6.1.1.290"),
        ])
        .unwrap();
        assert_eq!(selected.name, "api-6.0.0.47-ide-6.1.1.290");
    }

    #[test]
    fn automatic_selection_falls_back_to_the_highest_clt() {
        let selected = select_default_toolchain(vec![
            toolchain("clt", "6.0.0.47", "6.0.0.100"),
            toolchain("clt", "6.0.0.47", "6.1.1.290"),
        ])
        .unwrap();
        assert_eq!(selected.name, "api-6.0.0.47-clt-6.1.1.290");
    }

    #[test]
    fn version_comparison_is_numeric() {
        assert_eq!(compare_versions("6.10.0", "6.9.0"), Ordering::Greater);
        assert_eq!(compare_versions("6.1", "6.1.0"), Ordering::Less);
    }

    fn empty_store(root: &Path) -> ToolchainStore {
        let store = ToolchainStore {
            root: root.to_path_buf(),
        };
        fs::create_dir_all(&store.root).unwrap();
        store
    }

    #[test]
    fn a_registered_toolchain_still_resolves_without_a_usage_error() {
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));
        let name = "api-6.0.0.47-ide-6.1.1.290";
        fs::create_dir_all(store.root.join(name).join("ide")).unwrap();

        let resolved = store.resolve(Some(name), directory.path()).unwrap();

        assert_eq!(resolved.name, name);
    }

    #[test]
    fn exact_matching_is_case_sensitive_even_for_candidates_differing_only_by_case() {
        // A pure candidate set: a case-insensitive host filesystem could not hold
        // these two registrations side by side, but the matcher still has to tell
        // them apart byte-for-byte.
        let lower = toolchain("ide", "6.0.0.47", "6.1.1.290");
        let mut upper = lower.clone();
        upper.name = upper.name.to_uppercase();
        let registered = [lower.clone(), upper.clone()];

        assert_eq!(
            select_registered(&registered, &lower.name).unwrap().name,
            lower.name
        );
        assert_eq!(
            select_registered(&registered, &upper.name).unwrap().name,
            upper.name
        );
        assert_eq!(
            diagnose_selection(&registered, "Api-6.0.0.47-Ide-6.1.1.290"),
            SelectionMiss::WrongCase(vec![lower.name.clone(), upper.name.clone()]),
            "only a differently cased name matches, so the miss is a case miss"
        );
        let error = select_registered(&registered, "Api-6.0.0.47-Ide-6.1.1.290").unwrap_err();
        assert!(error.downcast_ref::<UsageError>().is_some(), "{error}");
        assert!(
            error.to_string().contains("case-sensitive"),
            "a wrong-case selection has to be explained: {error}"
        );
        assert!(error.to_string().contains(&lower.name), "{error}");
        assert!(error.to_string().contains(&upper.name), "{error}");
    }

    #[test]
    fn a_registered_name_that_is_also_a_prefix_of_another_selects_itself() {
        // `api-6.0` is a legal legacy-style registration name and a segment prefix of
        // the snapshot name. Prefix resolution reported this as ambiguity; exact
        // resolution has to select the registration the user actually named.
        let short = Toolchain {
            kind: "clt".to_owned(),
            main: "6.0".to_owned(),
            name: "api-6.0".to_owned(),
            root: PathBuf::from("/tmp/hapx-test-short"),
            sdk: "6.0".to_owned(),
            status: "ok".to_owned(),
        };
        let long = toolchain("ide", "6.0.0.47", "6.1.1.290");
        assert!(
            segment_prefix(&long.name, &short.name),
            "the fixture really does overlap by prefix"
        );
        let registered = [short.clone(), long.clone()];

        assert_eq!(
            select_registered(&registered, "api-6.0").unwrap().name,
            "api-6.0"
        );
        assert_eq!(
            select_registered(&registered, &long.name).unwrap().name,
            long.name,
            "the longer name keeps its own exact selection too"
        );
        assert_eq!(
            diagnose_selection(&registered, "api-6.0.0.47-ide"),
            SelectionMiss::LegacyPrefix(vec![long.name.clone()]),
            "a value that only the removed prefix rules would have resolved is a legacy prefix"
        );
    }

    #[test]
    fn a_unique_short_prefix_is_a_migration_error_naming_the_full_name() {
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));
        let name = "api-6.0.0.47-ide-6.1.1.290";
        fs::create_dir_all(store.root.join(name).join("ide")).unwrap();

        let error = store
            .resolve(Some("api-6.0.0.47-ide"), directory.path())
            .unwrap_err();

        assert!(error.downcast_ref::<UsageError>().is_some(), "{error}");
        let message = error.to_string();
        assert!(
            message.contains("selecting a toolchain by name prefix is no longer supported"),
            "the legacy prefix has to be reported as a migration, not as a silent match: {message}"
        );
        assert!(message.contains(name), "name the replacement: {message}");
        assert!(message.contains("hapx toolchain list"), "{message}");
    }

    #[test]
    fn selecting_a_registered_name_needs_the_whole_name_not_a_case_fold() {
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));
        let name = "api-6.0.0.47-ide-6.1.1.290";
        fs::create_dir_all(store.root.join(name).join("ide")).unwrap();

        // The exact name resolves; a case-folded spelling of the same name does not.
        assert_eq!(
            store.resolve(Some(name), directory.path()).unwrap().name,
            name
        );
        let error = store
            .resolve(Some(&name.to_uppercase()), directory.path())
            .unwrap_err();
        assert!(error.downcast_ref::<UsageError>().is_some(), "{error}");
        assert!(
            error.to_string().contains("case-sensitive"),
            "case folding must not select a registration: {error}"
        );
        assert!(error.to_string().contains(name), "{error}");
    }

    #[test]
    fn every_legal_registered_shape_is_selectable_not_only_a_version_pattern() {
        // Selection is a name comparison, so a registration whose name matches no
        // `api-<sdk>-<kind>-<main>` pattern is just as selectable as a snapshot name.
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));
        let snapshot = "api-6.0.0.47-ide-6.1.1.290";
        let clt = "api-6.0.2.130-clt-6.0.2.642";
        fs::create_dir_all(store.root.join(snapshot).join("ide")).unwrap();
        clt_fixture(
            &store.root.join(clt).join("clt"),
            "6.0.2.130",
            Some("6.0.2.642"),
        );
        clt_fixture(
            &store.root.join("studio-canary").join("clt"),
            "5.0.0.12",
            Some("5.0.1.20"),
        );

        assert_eq!(
            store.names().unwrap(),
            [snapshot, clt, "studio-canary"],
            "an IDE registration, a CLT registration and a name no version pattern fits"
        );
        for name in [snapshot, clt, "studio-canary"] {
            assert_eq!(
                store.resolve(Some(name), directory.path()).unwrap().name,
                name
            );
        }
    }

    #[test]
    fn the_default_alias_selects_through_a_legal_link() {
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));
        let name = "api-6.0.0.47-ide-6.1.1.290";
        fs::create_dir_all(store.root.join(name).join("ide")).unwrap();
        store.set_default(name).unwrap();

        let resolved = store.resolve(Some("default"), directory.path()).unwrap();

        assert_eq!(resolved.name, name);
    }

    #[test]
    fn the_default_alias_follows_a_link_whose_name_is_also_a_prefix() {
        // The bug this pins: resolving the default by prefix made a default whose name
        // is a prefix of another registration ambiguous, so `--toolchain default`
        // refused to select the very registration the link named.
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));
        clt_fixture(&store.root.join("api-6.0").join("clt"), "6.0", Some("6.0"));
        let overlap = "api-6.0.0.47-ide-6.1.1.290";
        fs::create_dir_all(store.root.join(overlap).join("ide")).unwrap();
        store.set_default("api-6.0").unwrap();

        assert_eq!(
            store
                .resolve(Some("default"), directory.path())
                .unwrap()
                .name,
            "api-6.0"
        );
        assert_eq!(
            store.resolve(None, directory.path()).unwrap().name,
            "api-6.0",
            "an unspecified selection reaches the same registration without ambiguity"
        );
    }

    #[test]
    fn an_explicit_default_without_a_link_does_not_fall_back() {
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));
        let only = "api-6.0.0.47-ide-6.1.1.290";
        fs::create_dir_all(store.root.join(only).join("ide")).unwrap();

        // One registration and no default link: the implicit path would pick it, so
        // this is exactly where an explicit `default` must refuse instead.
        assert_eq!(store.resolve(None, directory.path()).unwrap().name, only);
        let error = store
            .resolve(Some("default"), directory.path())
            .unwrap_err();
        assert!(error.downcast_ref::<UsageError>().is_some(), "{error}");
        assert!(
            error
                .to_string()
                .contains("no user default toolchain is set"),
            "{error}"
        );
    }

    #[test]
    fn an_explicit_default_rejects_dangling_foreign_and_malformed_links() {
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));
        let name = "api-6.0.0.47-ide-6.1.1.290";
        fs::create_dir_all(store.root.join(name).join("ide")).unwrap();
        let link = store.root.join("default");

        // Dangling: the target directory does not exist at all.
        create_dir_link(Path::new("ghost"), &link).unwrap();
        let error = store
            .resolve(Some("default"), directory.path())
            .unwrap_err();
        assert!(error.downcast_ref::<UsageError>().is_some(), "{error}");
        assert!(
            error
                .to_string()
                .contains("default toolchain 'ghost' is not registered"),
            "{error}"
        );
        remove_dir_link(&link).unwrap();

        // Unregistered entry present on disk but not a registration (no ide/clt).
        fs::create_dir_all(store.root.join("stray")).unwrap();
        create_dir_link(Path::new("stray"), &link).unwrap();
        let error = store
            .resolve(Some("default"), directory.path())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("default toolchain 'stray' is not registered"),
            "{error}"
        );
        remove_dir_link(&link).unwrap();

        // Malformed target: an escaping path rather than a bare registered name.
        create_dir_link(Path::new("../outside"), &link).unwrap();
        let error = store
            .resolve(Some("default"), directory.path())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("must point to a registered toolchain by name"),
            "{error}"
        );
        remove_dir_link(&link).unwrap();

        // Malformed link: a regular file is a store fault, and must stay one.
        fs::write(&link, "not a link").unwrap();
        let error = store
            .resolve(Some("default"), directory.path())
            .unwrap_err();
        assert!(
            error.downcast_ref::<UsageError>().is_none(),
            "a corrupted store is not a bad selection: {error}"
        );
        assert!(error.to_string().contains("not a symbolic link"), "{error}");
    }

    #[test]
    fn a_missing_external_installation_is_diagnosable_and_errors_when_used() {
        let directory = tempfile::tempdir().unwrap();
        let external = directory.path().join("external-clt");
        clt_fixture(&external, "6.0.2.130", Some("6.0.2.642"));
        let store = ToolchainStore {
            root: directory.path().join("store"),
        };
        let linked = store.link(&external, false, false).unwrap();
        fs::remove_dir_all(&external).unwrap();

        // The registration keeps its diagnosable status.
        let listed = store.list().unwrap();
        assert_eq!(listed[0].status, "missing");

        let error = store
            .resolve(Some(&linked.name), directory.path())
            .unwrap_err();
        assert!(
            error.downcast_ref::<UsageError>().is_none(),
            "a registration whose install vanished is an environment fault, not a bad name: {error}"
        );
        let message = error.to_string();
        assert!(message.contains("installation is missing"), "{message}");
        assert!(message.contains(&linked.name), "{message}");
    }

    #[test]
    fn selectable_names_offers_registrations_and_only_a_legal_default() {
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));
        let name = "api-6.0.0.47-ide-6.1.1.290";
        fs::create_dir_all(store.root.join(name).join("ide")).unwrap();

        assert_eq!(store.selectable_names().unwrap(), [name]);
        store.set_default(name).unwrap();
        assert_eq!(
            store.selectable_names().unwrap(),
            [name, "default"],
            "`default` is selectable exactly while the link is legal"
        );

        // A malformed link removes the alias but must not swallow the registrations
        // that completion still has to offer.
        remove_dir_link(&store.root.join("default")).unwrap();
        fs::write(store.root.join("default"), "not a link").unwrap();
        assert_eq!(store.selectable_names().unwrap(), [name]);
    }

    #[test]
    fn completion_candidates_are_the_selectable_set_filtered_by_the_typed_text() {
        // Completion may narrow by prefix; resolution may not. Same source of truth,
        // different role, so the two can never disagree about what is selectable.
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));
        for name in ["api-9.9-ide-1.0", "api-9.9.1-ide-2.0"] {
            fs::create_dir_all(store.root.join(name).join("ide")).unwrap();
        }
        store.set_default("api-9.9-ide-1.0").unwrap();

        fn candidates(store: &ToolchainStore, current: &str) -> Vec<String> {
            crate::completion::complete(
                std::ffi::OsStr::new(current),
                store.selectable_names().unwrap(),
            )
            .into_iter()
            .map(|candidate| candidate.get_value().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
        }

        assert_eq!(
            candidates(&store, ""),
            ["api-9.9-ide-1.0", "api-9.9.1-ide-2.0", "default"],
            "completion offers every selectable full name plus the legal default alias"
        );
        assert_eq!(
            candidates(&store, "api-9.9"),
            ["api-9.9-ide-1.0", "api-9.9.1-ide-2.0"],
            "the typed prefix filters the offer, and `default` drops out of it"
        );
        assert_eq!(
            candidates(&store, "api-9.9.1"),
            ["api-9.9.1-ide-2.0"],
            "narrowing to one candidate is a display convenience, never a resolution"
        );
        assert!(
            store
                .resolve(Some("api-9.9"), directory.path())
                .unwrap_err()
                .to_string()
                .contains("no longer supported"),
            "the same prefix that narrowed the offer must not resolve"
        );
    }

    #[test]
    fn an_unresolvable_explicit_toolchain_is_a_usage_error() {
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));

        let error = store
            .resolve(Some("does-not-exist"), directory.path())
            .unwrap_err();

        assert!(
            error.downcast_ref::<UsageError>().is_some(),
            "an explicit name matching nothing is a discovery failure: {error}"
        );
        assert!(
            error
                .to_string()
                .starts_with("toolchain 'does-not-exist' was not found; "),
            "{error}"
        );
        // The message has to teach the new rule rather than just report a miss.
        assert!(
            error
                .to_string()
                .contains("exact, case-sensitive registered toolchain name"),
            "{error}"
        );
        assert!(error.to_string().contains("hapx toolchain list"), "{error}");
    }

    #[test]
    fn the_management_prefix_interface_still_reports_ambiguity() {
        // `find` is the management subcommands' own NAME-OR-PREFIX contract and is
        // deliberately unchanged by; the global selection path does not
        // go through it any more.
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));
        for name in ["api-6.0.0.47-ide-6.1.1.290", "api-6.0.0.47-ide-6.1.2.100"] {
            fs::create_dir_all(store.root.join(name).join("ide")).unwrap();
        }

        let error = store.find("api-6.0.0.47-ide-6.1").unwrap_err();

        assert!(error.downcast_ref::<UsageError>().is_some(), "{error}");
        assert!(
            error
                .to_string()
                .starts_with("toolchain prefix 'api-6.0.0.47-ide-6.1' is ambiguous: "),
            "{error}"
        );
    }

    #[test]
    fn a_stale_default_is_a_usage_error_but_a_malformed_default_link_is_not() {
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));

        // A well-formed default naming a toolchain that is no longer registered is
        // an unresolvable selection: a usage/discovery error.
        create_dir_link(Path::new("ghost"), &store.root.join("default")).unwrap();
        let stale = store.default_name().unwrap_err();
        assert!(stale.downcast_ref::<UsageError>().is_some(), "{stale}");
        assert_eq!(
            stale.to_string(),
            "default toolchain 'ghost' is not registered"
        );
        remove_dir_link(&store.root.join("default")).unwrap();

        // A default that is not a symbolic link is a store fault the operator has
        // to repair, not a bad selection, so it must NOT be classified as usage.
        fs::write(store.root.join("default"), "not a link").unwrap();
        let malformed = store.default_name().unwrap_err();
        assert!(
            malformed.downcast_ref::<UsageError>().is_none(),
            "a malformed default link must stay an error, not a usage error: {malformed}"
        );
        assert!(malformed.to_string().contains("not a symbolic link"));
    }

    #[test]
    fn a_store_read_failure_while_resolving_is_not_a_usage_error() {
        // `list()` reaches genuine filesystem faults through `?`; those must keep
        // their plain classification so a corrupted store is never reported as a
        // bad `--toolchain` value. A toolchain entry that exists but whose metadata
        // cannot be parsed is detected during `list()` and surfaces as a store fault.
        let directory = tempfile::tempdir().unwrap();
        let store = empty_store(&directory.path().join("toolchains"));
        // A legacy-named directory (not a name-snapshot) forces `detect_versions`,
        // which reads its SDK package; leaving that package unreadable yields an
        // I/O/parse fault rather than a selection failure.
        let legacy = store.root.join("broken-clt").join("clt");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(legacy.join("sdk/default")).unwrap();
        fs::write(legacy.join("sdk/default/sdk-pkg.json"), "not json").unwrap();

        let error = store.resolve(Some("broken"), directory.path()).unwrap_err();

        assert!(
            error.downcast_ref::<UsageError>().is_none(),
            "an invalid SDK package is a store fault, not a usage error: {error}"
        );
        assert!(error.to_string().contains("invalid JSON"));
    }

    #[test]
    fn probes_clt_version_from_version_txt() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("command-line-tools");
        clt_fixture(&root, "6.0.2.130", Some("6.0.2.642"));
        write(
            &root.join("sdk-pkg.json"),
            r#"{"data":{"version":"incorrect-sdk-package-version"}}"#,
        );
        write(
            &root.join("version.txt"),
            "\n# ======================\n\n# Command Line Tools(mac-arm64)\n\n# Version: 6.0.2.642\n\n# ======================\n",
        );

        let detected = probe(&root).unwrap();
        assert_eq!(detected.kind, "clt");
        assert_eq!(detected.sdk, "6.0.2.130");
        assert_eq!(detected.main, "6.0.2.642");
        assert_eq!(detected.name, "api-6.0.2.130-clt-6.0.2.642");
    }

    #[test]
    fn rejects_clt_without_a_version_txt_version() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing-version-file");
        let malformed = directory.path().join("missing-version-field");
        clt_fixture(&missing, "6.0.2.130", None);
        write(
            &missing.join("sdk-pkg.json"),
            r#"{"data":{"version":"6.0.2.999"}}"#,
        );
        clt_fixture(&malformed, "6.0.2.130", None);
        write(
            &malformed.join("version.txt"),
            "# Command Line Tools(mac-arm64)\n# Version:\n",
        );

        let missing_error = probe(&missing).unwrap_err().to_string();
        assert!(missing_error.contains("failed to read"));
        assert!(missing_error.contains("version.txt"));
        assert!(
            probe(&malformed)
                .unwrap_err()
                .to_string()
                .contains("cannot detect the Command Line Tools version")
        );
    }

    #[test]
    fn probes_an_unbundled_ide_layout() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("deveco");
        ide_fixture(&root, "6.0.0.47", "6.1.1.290");

        let detected = probe(&root).unwrap();

        assert_eq!(detected.kind, "ide");
        assert_eq!(detected.root, root.canonicalize().unwrap());
        assert_eq!(detected.sdk, "6.0.0.47");
        assert_eq!(detected.main, "6.1.1.290");
    }

    #[test]
    fn probe_errors_identify_missing_and_invalid_metadata() {
        let directory = tempfile::tempdir().unwrap();
        let missing = directory.path().join("missing");
        assert!(
            probe(&missing)
                .unwrap_err()
                .to_string()
                .contains("does not exist")
        );

        let invalid = directory.path().join("invalid");
        write(&invalid.join("sdk/default/sdk-pkg.json"), "not json");
        let invalid_error = probe(&invalid).unwrap_err().to_string();
        assert!(invalid_error.contains("invalid JSON"));
        assert!(invalid_error.contains("sdk-pkg.json"));

        let no_version = directory.path().join("no-version");
        write(
            &no_version.join("sdk/default/sdk-pkg.json"),
            r#"{"data":{}}"#,
        );
        assert!(
            probe(&no_version)
                .unwrap_err()
                .to_string()
                .contains("cannot detect the bundled SDK version")
        );
    }

    #[test]
    fn toolchain_prefixes_match_only_at_segment_boundaries() {
        let candidates = [
            toolchain("ide", "6.0.0.47", "6.1.1.290"),
            toolchain("ide", "6.0.0.47", "6.1.2.100"),
            toolchain("clt", "6.0.2.130", "6.0.2.130"),
        ];

        assert_eq!(
            unique_match(&candidates, "api-6.0.2.130-clt").unwrap().kind,
            "clt"
        );
        assert!(
            unique_match(&candidates, "api-6.0.0.47-ide-6.1")
                .unwrap_err()
                .to_string()
                .contains("ambiguous")
        );
        assert!(
            unique_match(&candidates, "api-6.0.0.4")
                .unwrap_err()
                .to_string()
                .contains("was not found")
        );
    }

    #[test]
    fn store_lists_snapshot_and_legacy_names_while_ignoring_unlinked_entries() {
        let directory = tempfile::tempdir().unwrap();
        let store = ToolchainStore {
            root: directory.path().join("toolchains"),
        };
        let snapshot = "api-6.0.0.47-ide-6.1.1.290";
        fs::create_dir_all(store.root.join(snapshot).join("ide")).unwrap();
        let legacy_root = store.root.join("legacy-clt").join("clt");
        clt_fixture(&legacy_root, "5.0.0.12", Some("5.0.1.20"));
        fs::create_dir_all(store.root.join("incomplete")).unwrap();
        write(&store.root.join("README.txt"), "not a toolchain");

        let listed = store.list().unwrap();

        assert_eq!(
            listed
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            [snapshot, "legacy-clt"]
        );
        assert_eq!(listed[0].sdk, "6.0.0.47");
        assert_eq!(listed[0].main, "6.1.1.290");
        assert_eq!(store.names().unwrap(), [snapshot, "legacy-clt"]);
        assert_eq!(store.find("legacy").unwrap().main, "5.0.1.20");
    }

    #[test]
    fn default_link_round_trips_replaces_and_unsets() {
        let directory = tempfile::tempdir().unwrap();
        let store = ToolchainStore {
            root: directory.path().join("toolchains"),
        };
        let first = "api-6.0.0.47-ide-6.1.1.290";
        let second = "api-6.0.2.130-clt-6.0.2.130";
        for (name, kind) in [(first, "ide"), (second, "clt")] {
            fs::create_dir_all(store.root.join(name).join(kind)).unwrap();
        }

        assert_eq!(store.default_name().unwrap(), None);
        store.set_default(first).unwrap();
        assert_eq!(
            fs::read_link(store.root.join("default")).unwrap(),
            Path::new(first)
        );
        assert_eq!(store.default_name().unwrap().as_deref(), Some(first));
        assert_eq!(store.list().unwrap().len(), 2);

        store.set_default(second).unwrap();
        assert_eq!(
            fs::read_link(store.root.join("default")).unwrap(),
            Path::new(second)
        );
        assert_eq!(store.default_name().unwrap().as_deref(), Some(second));
        assert!(store.unset_default().unwrap());
        assert_eq!(store.default_name().unwrap(), None);
        assert!(!store.unset_default().unwrap());
    }

    #[test]
    fn default_link_rejects_invalid_and_dangling_targets() {
        let directory = tempfile::tempdir().unwrap();
        let store = ToolchainStore {
            root: directory.path().join("toolchains"),
        };
        fs::create_dir_all(&store.root).unwrap();
        let link = store.root.join("default");

        assert!(store.set_default("missing").is_err());
        create_dir_link(Path::new("missing"), &link).unwrap();
        assert!(
            store
                .default_name()
                .unwrap_err()
                .to_string()
                .contains("is not registered")
        );
        assert!(store.unset_default().unwrap());

        create_dir_link(Path::new("../outside"), &link).unwrap();
        assert!(
            store
                .default_name()
                .unwrap_err()
                .to_string()
                .contains("must point to a registered toolchain by name")
        );
        assert!(store.unset_default().unwrap());

        fs::write(&link, "not a link").unwrap();
        assert!(
            store
                .default_name()
                .unwrap_err()
                .to_string()
                .contains("not a symbolic link")
        );
        assert!(store.unset_default().is_err());
        assert!(store.set_default("missing").is_err());
    }

    #[test]
    fn scan_installations_keeps_valid_roots_and_reports_an_empty_scan() {
        let directory = tempfile::tempdir().unwrap();
        let valid = directory.path().join("valid-clt");
        let invalid = directory.path().join("invalid-clt");
        clt_fixture(&valid, "6.0.2.130", Some("6.0.2.642"));
        fs::create_dir_all(invalid.join("sdk")).unwrap();
        write(&directory.path().join("notes.txt"), "ignored");

        assert_eq!(scan_installations(directory.path()).unwrap(), [valid]);

        let empty = tempfile::tempdir().unwrap();
        fs::create_dir_all(empty.path().join("broken/sdk")).unwrap();
        assert!(
            scan_installations(empty.path())
                .unwrap_err()
                .to_string()
                .contains("found no IDE or CLT installation")
        );
    }

    #[test]
    fn project_selection_uses_the_nearest_root_and_prefers_local_configuration() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        let nested = project.join("entry/src/main");
        fs::create_dir_all(&nested).unwrap();
        write(&project.join("entry/build-profile.json5"), "{}");
        write(&project.join("build-profile.json5"), "{}");
        write(
            &project.join(".hapx/config.toml"),
            "toolchain = 'shared-toolchain'\n",
        );
        write(
            &project.join(".hapx/config.local.toml"),
            "toolchain = 'local-toolchain'\n",
        );

        assert_eq!(
            project_selection(&nested).unwrap().as_deref(),
            Some("local-toolchain")
        );
        fs::remove_file(project.join(".hapx/config.local.toml")).unwrap();
        assert_eq!(
            project_selection(&nested).unwrap().as_deref(),
            Some("shared-toolchain")
        );
        assert_eq!(project_key(&nested), project_key(&project));
    }

    #[test]
    fn project_selection_falls_through_a_valid_layer_without_the_field() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        fs::create_dir_all(&project).unwrap();
        write(&project.join("build-profile.json5"), "{}");
        write(
            &project.join(".hapx/config.local.toml"),
            "other = 'value'\n",
        );
        write(
            &project.join(".hapx/config.toml"),
            "toolchain = 'shared-toolchain'\n",
        );

        assert_eq!(
            project_selection(&project).unwrap().as_deref(),
            Some("shared-toolchain"),
            "a valid layer without a selection keeps the existing priority"
        );

        write(&project.join(".hapx/config.local.toml"), "");
        assert_eq!(
            project_selection(&project).unwrap().as_deref(),
            Some("shared-toolchain"),
            "an empty layer is a valid configuration without a selection"
        );
    }

    #[test]
    fn project_selection_rejects_a_broken_high_priority_layer() {
        let directory = tempfile::tempdir().unwrap();
        let project = directory.path().join("project");
        fs::create_dir_all(&project).unwrap();
        write(&project.join("build-profile.json5"), "{}");
        write(
            &project.join(".hapx/config.toml"),
            "toolchain = 'shared-toolchain'\n",
        );

        write(
            &project.join(".hapx/config.local.toml"),
            "toolchain = [invalid\n",
        );
        let error = project_selection(&project).unwrap_err().to_string();
        assert!(error.contains("config.local.toml"), "{error}");
        assert!(error.contains("cannot parse"), "{error}");

        write(&project.join(".hapx/config.local.toml"), "toolchain = 6\n");
        let error = project_selection(&project).unwrap_err().to_string();
        assert!(error.contains("config.local.toml"), "{error}");
        assert!(error.contains("must be a string"), "{error}");
    }

    #[test]
    fn linking_supports_dry_run_duplicate_detection_and_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let external = directory.path().join("external-clt");
        clt_fixture(&external, "6.0.2.130", Some("6.0.2.642"));
        let store = ToolchainStore {
            root: directory.path().join("store"),
        };

        let dry_run = store.link(&external, false, true).unwrap();
        assert_eq!(dry_run.root, external.canonicalize().unwrap());
        assert!(!store.root.join(&dry_run.name).exists());

        let linked = store.link(&external, false, false).unwrap();
        assert_eq!(linked.root, store.root.join(&linked.name).join("clt"));
        assert!(linked.root.exists());
        assert!(store.link(&external, false, false).is_err());
        assert!(store.link(&external, true, false).is_ok());
    }

    #[test]
    fn dangling_registration_remains_visible_and_can_be_unlinked() {
        let directory = tempfile::tempdir().unwrap();
        let external = directory.path().join("external-clt");
        clt_fixture(&external, "6.0.2.130", Some("6.0.2.642"));
        let store = ToolchainStore {
            root: directory.path().join("store"),
        };
        let linked = store.link(&external, false, false).unwrap();
        store.set_default(&linked.name).unwrap();
        fs::remove_dir_all(&external).unwrap();

        let listed = store.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, linked.name);
        assert_eq!(listed[0].status, "missing");
        assert!(!listed[0].root.exists());
        assert!(fs::symlink_metadata(&listed[0].root).is_ok());

        let dry_run = store.unlink(&linked.name, true).unwrap();
        assert_eq!(dry_run.name, linked.name);
        assert!(store.root.join(&linked.name).exists());
        assert!(store.is_default(&linked.name).unwrap());

        let removed = store.unlink(&linked.name, false).unwrap();
        assert_eq!(removed.name, linked.name);
        assert!(!store.root.join(&linked.name).exists());
        assert_eq!(store.default_name().unwrap(), None);
    }

    #[test]
    fn stale_default_can_be_pruned_after_its_registration_is_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let store = ToolchainStore {
            root: directory.path().join("store"),
        };
        let name = "api-6.0.0.47-ide-6.1.1.290";
        fs::create_dir_all(store.root.join(name).join("ide")).unwrap();
        store.set_default(name).unwrap();
        fs::remove_dir_all(store.root.join(name)).unwrap();

        assert!(store.default_name().is_err());
        assert_eq!(
            store.prune_stale_default(true).unwrap().as_deref(),
            Some(name)
        );
        assert!(fs::symlink_metadata(store.root.join("default")).is_ok());
        assert_eq!(
            store.prune_stale_default(false).unwrap().as_deref(),
            Some(name)
        );
        assert!(fs::symlink_metadata(store.root.join("default")).is_err());
        assert_eq!(store.prune_stale_default(false).unwrap(), None);
    }

    #[test]
    fn java_prefers_the_macos_home_layout_when_present() {
        let directory = tempfile::tempdir().unwrap();
        let mut toolchain = toolchain("ide", "6.0.0.47", "6.1.1.290");
        toolchain.name = "java-layout-test-unique".to_owned();
        toolchain.root = directory.path().to_path_buf();
        let mac_java = directory.path().join("jbr/Contents/Home/bin/java");
        write(&mac_java, "binary");

        assert_eq!(toolchain.java(), mac_java);
        assert_eq!(
            toolchain.hdc(),
            directory
                .path()
                .join("sdk/default/openharmony/toolchains/hdc")
        );
        assert_eq!(
            toolchain.emulator(),
            directory.path().join("tools/emulator/Emulator")
        );
    }

    #[test]
    fn the_tool_environment_names_the_sdk_java_and_inherited_path() {
        let directory = tempfile::tempdir().unwrap();
        let mut toolchain = toolchain("ide", "6.0.0.47", "6.1.1.290");
        toolchain.name = "tool-environment-test-unique".to_owned();
        toolchain.root = directory.path().to_path_buf();
        let java = toolchain.java();
        let inherited = std::env::join_paths([Path::new("/usr/bin"), Path::new("/bin")]).unwrap();

        let environment = toolchain.tool_environment(Some(&inherited)).unwrap();

        let value = |key: &str| {
            environment
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(
            value("DEVECO_SDK_HOME"),
            Some(directory.path().join("sdk").into_os_string())
        );
        assert_eq!(
            value("JAVA_HOME"),
            java.parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .map(PathBuf::into_os_string)
        );
        let expected_path = std::env::join_paths(
            std::iter::once(java.parent().unwrap().to_path_buf())
                .chain([PathBuf::from("/usr/bin"), PathBuf::from("/bin")]),
        )
        .unwrap();
        assert_eq!(value("PATH"), Some(expected_path));
        // No inherited PATH is a legal environment: the toolchain's own
        // directory is still first and nothing is invented.
        let empty = toolchain.tool_environment(None).unwrap();
        assert_eq!(
            empty
                .iter()
                .find(|(name, _)| name == "PATH")
                .map(|(_, value)| value.clone()),
            Some(std::env::join_paths([java.parent().unwrap()]).unwrap())
        );
    }

    #[test]
    fn home_configuration_distinguishes_missing_valid_and_broken_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let key = "/project";

        assert_eq!(
            home_selection_at(&path, key).unwrap(),
            None,
            "a missing home file has no override"
        );

        write(
            &path,
            "[overrides.'/project']\ntoolchain = 'api-6.0-ide-6.1.1.290'\n",
        );
        assert_eq!(
            home_selection_at(&path, key).unwrap().as_deref(),
            Some("api-6.0-ide-6.1.1.290")
        );
        assert_eq!(home_selection_at(&path, "/other").unwrap(), None);

        write(&path, "[overrides.'/project']\nother = 'keep'\n");
        assert_eq!(
            home_selection_at(&path, key).unwrap(),
            None,
            "a record without a toolchain selects nothing"
        );

        write(&path, "[overrides.'/project']\ntoolchain = 6\n");
        let error = home_selection_at(&path, key).unwrap_err().to_string();
        assert!(error.contains("must be a string"), "{error}");

        write(&path, "overrides = 'invalid'\n");
        let error = home_selection_at(&path, key).unwrap_err().to_string();
        assert!(error.contains("must be a table"), "{error}");

        write(&path, "overrides.'/project' = 'invalid'\n");
        let error = home_selection_at(&path, key).unwrap_err().to_string();
        assert!(error.contains("override for '/project'"), "{error}");

        write(&path, "toolchain = [invalid\n");
        let error = home_selection_at(&path, key).unwrap_err().to_string();
        assert!(error.contains("cannot parse"), "{error}");

        write(
            &path,
            "schema_version = 2\n\n[overrides.'/project']\ntoolchain = 'from-the-future'\n",
        );
        let error = home_selection_at(&path, key).unwrap_err().to_string();
        assert!(
            error.contains("unsupported hapx user configuration schema version"),
            "a future schema is refused on read, not interpreted under this binary's rules: {error}"
        );
        assert!(
            !error.contains("from-the-future"),
            "the refusal names the path and the expected version, not the file's values: {error}"
        );

        write(
            &path,
            "schema_version = 'one'\n\n[overrides.'/project']\ntoolchain = 'x'\n",
        );
        let error = home_selection_at(&path, key).unwrap_err().to_string();
        assert!(error.contains("schema version"), "{error}");

        write(
            &path,
            "schema_version = 1\n\n[overrides.'/project']\ntoolchain = 'v1'\n",
        );
        assert_eq!(
            home_selection_at(&path, key).unwrap().as_deref(),
            Some("v1"),
            "the current schema reads normally"
        );

        fs::write(&path, [0xff, 0xfe]).unwrap();
        let error = home_selection_at(&path, key).unwrap_err().to_string();
        assert!(error.contains("cannot read"), "{error}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_probe_requires_the_deveco_bundle_name() {
        let directory = tempfile::tempdir().unwrap();
        let valid = directory.path().join("DevEco Studio.app");
        let invalid = directory.path().join("Other IDE.app");
        for (root, bundle_name) in [(valid.clone(), "DevEco Studio"), (invalid, "Other IDE")] {
            fs::create_dir_all(root.join("Contents")).unwrap();
            fs::write(
                root.join("Contents/Info.plist"),
                format!(
                    "<plist><dict><key>CFBundleName</key><string>{bundle_name}</string></dict></plist>"
                ),
            )
            .unwrap();
        }
        fs::create_dir_all(valid.join("Contents/Resources")).unwrap();
        fs::create_dir_all(valid.join("Contents/sdk/default")).unwrap();
        fs::write(
            valid.join("Contents/Resources/product-info.json"),
            r#"{"version":"6.1.1.290"}"#,
        )
        .unwrap();
        fs::write(
            valid.join("Contents/sdk/default/sdk-pkg.json"),
            r#"{"data":{"version":"6.0.0.47"}}"#,
        )
        .unwrap();
        assert!(is_deveco_studio_bundle(&valid));
        assert!(probe(&valid).is_ok());
        assert!(probe(&directory.path().join("Other IDE.app")).is_err());
        assert_eq!(scan_installations(directory.path()).unwrap(), vec![valid]);
    }
}
