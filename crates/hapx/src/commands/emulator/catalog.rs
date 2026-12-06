//! The emulator image catalog shared by image download/remove, emulator create
//! and shell completion.
//!
//! `Emulator -imageList` reports every image twice: with the numeric
//! `softwareVersion` users pick (for example `6.1.0.126`) and with the full
//! `osVersion` label the tool accepts for `-osVersion` (for example
//! `HarmonyOS 6.1.1(24)`). Version selection is therefore a lookup in this
//! catalog: a caller hands over the user's exact identifier and receives the
//! matching record, so no command ever forwards a raw identifier or a guessed
//! version to the tool.

use std::{collections::BTreeSet, path::Path};

use anyhow::{Context as _, Result, bail};
use serde::Serialize;

use crate::{context::Context, process};

use super::parse_bool;

/// Field spellings the tool has used across releases, newest first.
const OS_VERSION_KEYS: &[&str] = &["osVersion", "OsVersion", "OSVersion"];
const SOFTWARE_VERSION_KEYS: &[&str] = &["softwareVersion", "SoftwareVersion", "SoftWareVersion"];
const DEVICE_TYPE_KEYS: &[&str] = &["deviceType", "DeviceType"];
const RELEASE_TYPE_KEYS: &[&str] = &["releaseType", "ReleaseType"];
const UPGRADABLE_KEYS: &[&str] = &["upgradable", "Upgradable", "isUpgradable"];
const DOWNLOADED_KEYS: &[&str] = &["downloaded", "Downloaded", "isDownloaded"];

/// One `Emulator -imageList` entry. Both the version selection and the
/// `image list` rendering read this single model.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ImageRecord {
    pub(super) os_version: String,
    pub(super) device_type: String,
    pub(super) software_version: String,
    pub(super) release_type: String,
    pub(super) upgradable: bool,
    pub(super) downloaded: bool,
}

impl ImageRecord {
    fn from_object(image: &serde_json::Map<String, serde_json::Value>) -> Self {
        Self {
            os_version: image_field(image, OS_VERSION_KEYS),
            device_type: image_field(image, DEVICE_TYPE_KEYS),
            software_version: image_field(image, SOFTWARE_VERSION_KEYS),
            release_type: image_field(image, RELEASE_TYPE_KEYS),
            upgradable: image_bool_field(image, UPGRADABLE_KEYS),
            downloaded: image_bool_field(image, DOWNLOADED_KEYS),
        }
    }

    /// Whether the entry reports none of the fields the list can render.
    /// Placeholders such as `null` or `{}` are dropped from display output.
    fn is_empty(&self) -> bool {
        self.os_version.is_empty()
            && self.device_type.is_empty()
            && self.software_version.is_empty()
            && self.release_type.is_empty()
            && !self.upgradable
            && !self.downloaded
    }
}

/// Strictly parse the tool's catalog output.
///
/// A corrupt or non-array report is an error, never an empty catalog: silently
/// treating corruption as "no images" would let a caller fall through to an
/// install. A non-object entry is rejected for the same reason, because it can
/// hide an image the request would otherwise have matched.
pub(super) fn parse_image_catalog(value: &str) -> Result<Vec<ImageRecord>> {
    let parsed: serde_json::Value = serde_json::from_str(value)
        .map_err(|error| anyhow::anyhow!("emulator image list is not valid JSON: {error}"))?;
    let entries = parsed
        .as_array()
        .context("emulator image list is not a JSON array")?;
    entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            entry
                .as_object()
                .map(ImageRecord::from_object)
                .with_context(|| {
                    format!(
                        "emulator image list entry {} is not a JSON object",
                        index + 1
                    )
                })
        })
        .collect()
}

/// Best-effort catalog view for `image list`: malformed entries are skipped so
/// the command still renders what the tool reported instead of failing.
pub(super) fn display_image_records(value: &serde_json::Value) -> Vec<ImageRecord> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_object)
        .map(ImageRecord::from_object)
        .filter(|image| !image.is_empty())
        .collect()
}

/// Query the current toolchain's image catalog through the given executor.
///
/// `downloaded_only` keeps the tool's own `-downloaded true` filter; a caller
/// that must know the download state of every image queries the full catalog.
pub(super) fn discover_image_catalog(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    device: Option<&str>,
    downloaded_only: bool,
    executor: &impl process::CommandExecutor,
) -> Result<Vec<ImageRecord>> {
    let mut args = vec!["-imageList".to_owned()];
    if let Some(device) = device {
        args.extend(["-deviceType".to_owned(), device.to_owned()]);
    }
    if downloaded_only {
        args.extend(["-downloaded".to_owned(), "true".to_owned()]);
    }
    // `Emulator -imageList` accepts one explicit proxy endpoint. When the
    // caller configured no proxy the argument is omitted entirely, preserving
    // the old command line and the tool's own environment behavior. The URL can
    // carry Basic credentials, so the value is redacted from verbose output.
    let mut sensitive_proxy = None;
    if let Some(proxy) = context.proxy.emulator_proxy()? {
        args.push("-http_proxy".to_owned());
        sensitive_proxy = Some(args.len());
        args.push(proxy);
    }
    let mut spec = process::CommandSpec::new(binary)
        .args(args)
        .env("DEVECO_SDK_HOME", sdk);
    // The explicit argument is the interface the emulator consumes, but the
    // child still gets the unified environment delta: `--no-proxy` must remove
    // inherited variables, and an enabled plan must not leave a stale endpoint
    // next to the argument.
    context.proxy.apply_to(&mut spec);
    if let Some(index) = sensitive_proxy {
        spec = spec.redact_argument(index);
    }
    let output = executor.capture(context, &spec)?;
    parse_image_catalog(&output)
}

/// Resolve the user's exact version identifier to one catalog record for
/// `device`.
///
/// A record matches when its `softwareVersion` or `osVersion` equals the request
/// exactly; there is no prefix, nearest or fallback matching, because the tool
/// rejects a version that is not in its own list. A record for another device
/// type never matches, even when the tool ignored `-deviceType`. Matches that
/// are ambiguous or lack the upstream `osVersion` are errors rather than a
/// silent pick.
pub(super) fn select_image<'a>(
    catalog: &'a [ImageRecord],
    device: &str,
    requested: &str,
) -> Result<&'a ImageRecord> {
    let requested = requested.trim();
    let mut matches = catalog.iter().filter(|image| {
        image.device_type.eq_ignore_ascii_case(device)
            && (image.software_version == requested || image.os_version == requested)
    });
    let Some(image) = matches.next() else {
        bail!(
            "{device} emulator image list has no image '{requested}'; run \
             `hapx emulator image list --all --device-type {device}` to list available versions"
        );
    };
    if matches.next().is_some() {
        bail!(
            "{device} emulator image '{requested}' matches more than one image list entry; run \
             `hapx emulator image list --all --device-type {device}` and pass an exact version"
        );
    }
    if image.os_version.trim().is_empty() {
        bail!(
            "{device} emulator image '{requested}' has no osVersion in the image list; run \
             `hapx emulator image list --all --device-type {device}` to inspect it"
        );
    }
    Ok(image)
}

/// Numeric `softwareVersion` values offered for shell completion, in catalog
/// order and deduplicated. Completion keeps suggesting the short numeric form
/// while every command resolves it to the upstream OS name.
pub(super) fn software_versions(catalog: &[ImageRecord]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    catalog
        .iter()
        .map(|image| image.software_version.clone())
        .filter(|version| !version.is_empty() && seen.insert(version.clone()))
        .collect()
}

/// Read the first present spelling of a string-valued catalog field.
fn image_field(image: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> String {
    for key in keys {
        if let Some(value) = image.get(*key) {
            match value {
                serde_json::Value::String(value) => return value.trim().to_owned(),
                serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {
                    return value.to_string();
                }
                _ => {}
            }
        }
    }
    String::new()
}

fn image_bool_field(image: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> bool {
    keys.iter()
        .find_map(|key| image.get(*key))
        .and_then(|value| match value {
            serde_json::Value::Bool(value) => Some(*value),
            serde_json::Value::String(value) => parse_bool(value),
            _ => None,
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The measured shape of `api-26.0.0.105-ide-26.0.0.851`'s phone catalog.
    const PHONE_CATALOG: &str = r#"[
        {
            "osVersion": "HarmonyOS 6.1.1(24)",
            "deviceType": "phone",
            "softwareVersion": "6.1.0.126",
            "releaseType": "Release",
            "upgradable": false,
            "downloaded": true
        },
        {
            "osVersion": "HarmonyOS 6.0.2(22)",
            "deviceType": "phone",
            "softwareVersion": "6.0.0.130",
            "releaseType": "Release",
            "upgradable": false,
            "downloaded": false
        },
        {
            "OsVersion": "HarmonyOS 6.0.0(20)",
            "DeviceType": "tablet",
            "SoftWareVersion": "6.0.0.48",
            "ReleaseType": "Release",
            "Downloaded": "true"
        }
    ]"#;

    fn catalog() -> Vec<ImageRecord> {
        parse_image_catalog(PHONE_CATALOG).unwrap()
    }

    #[test]
    fn parses_the_measured_catalog_shape_across_key_variants() {
        let catalog = catalog();
        assert_eq!(catalog.len(), 3);
        assert_eq!(
            catalog[0],
            ImageRecord {
                os_version: "HarmonyOS 6.1.1(24)".to_owned(),
                device_type: "phone".to_owned(),
                software_version: "6.1.0.126".to_owned(),
                release_type: "Release".to_owned(),
                upgradable: false,
                downloaded: true,
            }
        );
        // `OsVersion`/`SoftWareVersion`/`Downloaded` spellings resolve too.
        assert_eq!(catalog[2].os_version, "HarmonyOS 6.0.0(20)");
        assert_eq!(catalog[2].software_version, "6.0.0.48");
        assert_eq!(catalog[2].device_type, "tablet");
        assert!(catalog[2].downloaded);
    }

    #[test]
    fn rejects_corrupt_and_non_array_reports_instead_of_returning_empty_lists() {
        assert!(
            parse_image_catalog("not json")
                .unwrap_err()
                .to_string()
                .contains("not valid JSON")
        );
        assert!(
            parse_image_catalog(r#"{"softwareVersion": "6.1.0.126"}"#)
                .unwrap_err()
                .to_string()
                .contains("not a JSON array")
        );
        assert!(
            parse_image_catalog(r#"[{"softwareVersion": "6.1.0.126"}, null]"#)
                .unwrap_err()
                .to_string()
                .contains("entry 2")
        );
        assert!(parse_image_catalog("[]").unwrap().is_empty());
    }

    #[test]
    fn display_records_keep_reported_images_and_drop_placeholders() {
        let value: serde_json::Value =
            serde_json::from_str(r#"[null,{},[],{"osVersion":"6.0.2"}]"#)
                .expect("the fixture is valid JSON");
        let records = display_image_records(&value);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].os_version, "6.0.2");
        assert!(display_image_records(&serde_json::json!({"not": "an array"})).is_empty());
    }

    #[test]
    fn a_numeric_software_version_and_its_os_name_resolve_to_the_same_record() {
        let catalog = catalog();
        let numeric = select_image(&catalog, "phone", "6.1.0.126").unwrap();
        let named = select_image(&catalog, "phone", "HarmonyOS 6.1.1(24)").unwrap();
        assert_eq!(numeric.os_version, "HarmonyOS 6.1.1(24)");
        assert_eq!(numeric.software_version, "6.1.0.126");
        assert_eq!(numeric, named);
        // Surrounding whitespace from shell quoting is tolerated.
        assert_eq!(
            select_image(&catalog, "phone", " 6.1.0.126 ").unwrap(),
            numeric
        );
    }

    #[test]
    fn unknown_versions_and_other_device_types_never_match() {
        let catalog = catalog();
        let missing = select_image(&catalog, "phone", "6.1.0.130")
            .unwrap_err()
            .to_string();
        assert!(missing.contains("phone"), "{missing}");
        assert!(missing.contains("6.1.0.130"), "{missing}");
        assert!(missing.contains("image list"), "{missing}");
        assert!(
            missing.contains("hapx emulator image list --all --device-type phone"),
            "{missing}"
        );
        // Never suggest a substitute version.
        assert!(!missing.contains("6.1.0.126"), "{missing}");

        assert!(select_image(&catalog, "wearable", "6.1.0.126").is_err());
        // The tablet record is only reachable through the tablet device.
        assert!(select_image(&catalog, "phone", "6.0.0.48").is_err());
        assert_eq!(
            select_image(&catalog, "tablet", "6.0.0.48")
                .unwrap()
                .os_version,
            "HarmonyOS 6.0.0(20)"
        );
    }

    #[test]
    fn ambiguous_and_os_version_less_matches_are_rejected() {
        let ambiguous = [
            ImageRecord {
                os_version: "HarmonyOS 6.1.1(24)".to_owned(),
                device_type: "phone".to_owned(),
                software_version: "6.1.0.126".to_owned(),
                release_type: String::new(),
                upgradable: false,
                downloaded: false,
            },
            ImageRecord {
                os_version: "HarmonyOS 6.1.2(25)".to_owned(),
                device_type: "phone".to_owned(),
                software_version: "6.1.0.126".to_owned(),
                release_type: String::new(),
                upgradable: false,
                downloaded: false,
            },
        ];
        let error = select_image(&ambiguous, "phone", "6.1.0.126")
            .unwrap_err()
            .to_string();
        assert!(error.contains("more than one"), "{error}");

        let without_os_version = [ImageRecord {
            os_version: String::new(),
            device_type: "phone".to_owned(),
            software_version: "6.1.0.126".to_owned(),
            release_type: String::new(),
            upgradable: false,
            downloaded: false,
        }];
        let error = select_image(&without_os_version, "phone", "6.1.0.126")
            .unwrap_err()
            .to_string();
        assert!(error.contains("no osVersion"), "{error}");
    }

    #[test]
    fn completion_versions_are_the_numeric_software_versions_without_duplicates() {
        let catalog = parse_image_catalog(
            r#"[
                {"softwareVersion": "6.1.0.126", "osVersion": "HarmonyOS 6.1.1(24)"},
                {"SoftWareVersion": "6.0.0.130"},
                {"softwareVersion": ""},
                {"softwareVersion": "6.1.0.126"}
            ]"#,
        )
        .unwrap();
        assert_eq!(software_versions(&catalog), ["6.1.0.126", "6.0.0.130"]);
    }

    fn proxy_config() -> crate::proxy::ProxyPlan {
        crate::proxy::ProxyConfig::resolve(
            &crate::cli::ProxyArgs {
                proxy: Some("http://proxy.example:8080".to_owned()),
                proxy_user: Some("proxy-user".to_owned()),
                proxy_password: Some("sample-secret".to_owned()),
                ..Default::default()
            },
            &|_| None,
        )
        .unwrap()
        .activate()
        .unwrap()
    }

    fn ntlm_proxy_config() -> crate::proxy::ProxyPlan {
        crate::proxy::ProxyConfig::resolve(
            &crate::cli::ProxyArgs {
                proxy: Some("http://proxy.example:8080".to_owned()),
                proxy_auth: Some(crate::cli::ProxyAuthChoice::Ntlm),
                proxy_user: Some("proxy-user".to_owned()),
                proxy_password: Some("sample-secret".to_owned()),
                proxy_domain: Some("CORP".to_owned()),
                ..Default::default()
            },
            &|_| None,
        )
        .unwrap()
        .activate()
        .unwrap()
    }

    fn env_value(spec: &process::CommandSpec, key: &str) -> Option<String> {
        spec.env
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.to_string_lossy().into_owned())
    }

    #[test]
    fn discovery_passes_the_one_emulator_proxy_argument() {
        use super::super::testing::{CaptureExecutor, context};

        let executor = CaptureExecutor::with_results([Ok("[]".to_owned())]);
        let mut context = context();
        context.proxy = proxy_config();
        discover_image_catalog(
            &context,
            std::path::Path::new("/tools/Emulator"),
            std::path::Path::new("/toolchain/sdk"),
            Some("phone"),
            false,
            &executor,
        )
        .unwrap();

        let commands = executor.commands.borrow();
        assert_eq!(
            commands[0].args,
            [
                "-imageList",
                "-deviceType",
                "phone",
                "-http_proxy",
                "http://proxy-user:sample-secret@proxy.example:8080"
            ]
        );
        // The argument is what this emulator version consumes, but the child
        // also carries the unified environment so it cannot inherit a stale
        // endpoint of the other spelling.
        assert_eq!(
            env_value(&commands[0], "HTTP_PROXY").as_deref(),
            Some("http://proxy-user:sample-secret@proxy.example:8080")
        );
        assert_eq!(
            env_value(&commands[0], "http_proxy").as_deref(),
            Some("http://proxy-user:sample-secret@proxy.example:8080")
        );
        assert_eq!(
            env_value(&commands[0], "NODE_USE_ENV_PROXY").as_deref(),
            Some("1")
        );
        let debug = format!("{:?}", commands[0]);
        assert!(!debug.contains("sample-secret"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }

    #[test]
    fn discovery_gives_the_emulator_an_authenticated_loopback_endpoint_for_ntlm() {
        use super::super::testing::{CaptureExecutor, context};

        let executor = CaptureExecutor::with_results([Ok("[]".to_owned())]);
        let mut context = context();
        context.proxy = ntlm_proxy_config();
        discover_image_catalog(
            &context,
            std::path::Path::new("/tools/Emulator"),
            std::path::Path::new("/toolchain/sdk"),
            Some("phone"),
            false,
            &executor,
        )
        .unwrap();

        let commands = executor.commands.borrow();
        let url = commands[0]
            .args
            .iter()
            .position(|argument| argument == "-http_proxy")
            .map(|index| commands[0].args[index + 1].to_string_lossy().into_owned())
            .expect("-http_proxy");
        assert!(url.starts_with("http://hapx:"), "{url}");
        assert!(url.contains("@127.0.0.1:"), "{url}");
        assert!(!url.contains("proxy-user"), "{url}");
        assert!(!url.contains("sample-secret"), "{url}");
        assert_eq!(
            env_value(&commands[0], "HTTP_PROXY").as_deref(),
            Some(url.as_str())
        );
        let debug = format!("{:?}", commands[0]);
        assert!(!debug.contains("sample-secret"), "{debug}");
        // The temporary password reaches the tool in argv, so hapx redacts
        // that single argument in every diagnostic.
        assert!(!debug.contains("hapx:"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }

    #[test]
    fn discovery_removes_every_inherited_proxy_variable_when_proxying_is_disabled() {
        use super::super::testing::{CaptureExecutor, context};

        let executor = CaptureExecutor::with_results([Ok("[]".to_owned())]);
        let mut context = context();
        context.proxy = crate::proxy::ProxyConfig::resolve(
            &crate::cli::ProxyArgs {
                no_proxy: true,
                ..Default::default()
            },
            &|name| Some(format!("http://inherited.example/{name}")),
        )
        .unwrap()
        .activate()
        .unwrap();
        discover_image_catalog(
            &context,
            std::path::Path::new("/tools/Emulator"),
            std::path::Path::new("/toolchain/sdk"),
            Some("phone"),
            false,
            &executor,
        )
        .unwrap();

        let commands = executor.commands.borrow();
        assert!(
            !commands[0]
                .args
                .iter()
                .any(|argument| argument.to_string_lossy() == "-http_proxy"),
            "a disabled plan passes no endpoint argument"
        );
        for name in crate::proxy::MANAGED_ENVIRONMENT {
            assert!(
                commands[0]
                    .env_remove
                    .iter()
                    .any(|key| key.to_string_lossy().as_ref() == *name),
                "{name} must be removed"
            );
            assert!(
                !commands[0]
                    .env
                    .iter()
                    .any(|(key, _)| key.to_string_lossy().as_ref() == *name),
                "{name} must not be assigned"
            );
        }
    }

    #[test]
    fn discovery_resolves_the_sdk_and_the_downloaded_filter_for_every_query() {
        use super::super::testing::{CaptureExecutor, context};

        // `image list`, completion and the download short-circuit all read this
        // one query, so the `DEVECO_SDK_HOME` threading main added for the
        // already-downloaded probe ( N1) is asserted here on the shared path.
        let executor =
            CaptureExecutor::with_results([Ok(r#"[{"softwareVersion": "7.0.0.107"}]"#.to_owned())]);
        let records = discover_image_catalog(
            &context(),
            std::path::Path::new("/tools/Emulator"),
            std::path::Path::new("/toolchain/sdk"),
            Some("phone"),
            true,
            &executor,
        )
        .unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].software_version, "7.0.0.107");

        let commands = executor.commands.borrow();
        assert_eq!(
            commands[0].args,
            ["-imageList", "-deviceType", "phone", "-downloaded", "true"]
        );
        assert_eq!(
            commands[0].env,
            [("DEVECO_SDK_HOME".into(), "/toolchain/sdk".into())]
        );
    }
}
