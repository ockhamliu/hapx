use std::{
    collections::VecDeque,
    ffi::OsStr,
    path::{Path, PathBuf},
};

use anyhow::{Result, bail};
use clap::ValueEnum;
use clap_complete::CompletionCandidate;

use crate::{
    cli::JsonArgs,
    completion::{complete, option as completion_option},
    context::Context,
    output, process,
};

use super::catalog::{
    ImageRecord, discover_image_catalog, display_image_records, select_image, software_versions,
};
use super::forward::{
    EmulatorLineScanner, emit_piece, emulator_output_context, finish_emulator_command,
    forward_emulator_notice,
};
use super::license::{self, LicensePrompt};
use super::{DeviceType, ImageListArgs, ImageRemoveArgs, ImageVersionArgs, device_type};

pub(super) fn download_image(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    args: &ImageVersionArgs,
) -> Result<()> {
    let device = device_type(args.device_type);
    // The full catalog (not `-downloaded true`) carries both the canonical
    // upstream version and the download state, so the record is resolved and
    // validated before any install or license side effect.
    let catalog = discover_image_catalog(
        context,
        binary,
        sdk,
        Some(device),
        false,
        &process::SystemCommandExecutor,
    )?;
    let plan = plan_image_download(&catalog, device, &args.os_version)?;
    let version = plan.os_version.clone();
    let message = format!("emulator image '{version}' ({device})");
    let progress = output::Progress::spinner(context, output::ProgressStatus::Fetching, &message);
    if !args.force && plan.downloaded {
        progress.finish(
            output::Status::Finished,
            format_args!("image '{version}' already downloaded"),
        );
        return Ok(());
    }
    // The explicit acceptance only precedes a download that is about to happen,
    // so the flag can never accept the agreement on its own.
    if args.accept_agreements
        && let Err(error) = license::accept_agreements(context, binary, sdk)
    {
        progress.clear();
        return Err(error);
    }
    let proxy = context.proxy.emulator_proxy()?;
    let values = plan.into_args(args.device_type, proxy.as_deref());
    let redacted_proxy = proxy.as_ref().map(|_| values.len() - 1);
    let mut scanner = EmulatorLineScanner::new();
    let mut prompt = LicensePrompt::new();
    let mut tail = VecDeque::new();
    let mut target = None;
    // The install runs on the SDK the catalog was queried through: the plan
    // carries `DEVECO_SDK_HOME` explicitly, so discovery and execution can
    // never target different SDKs whatever the parent environment holds. The
    // emulator consumes `-http_proxy`, and the installer child also gets the
    // unified environment delta so `--no-proxy` removes inherited variables and
    // no stale endpoint survives next to the argument.
    let install = install_command_spec(binary, values, sdk, &context.proxy, redacted_proxy);
    // Downloads never answer an upstream question: stdin is wired to the null
    // device, so an unaccepted license reaches EOF instead of waiting for input
    // that hapx does not read.
    let streamed =
        process::stream_with_stdin_spec(context, &install, process::StreamedStdin::Null, |chunk| {
            for piece in scanner.feed(chunk) {
                prompt.feed(&piece);
                emit_piece(&piece, &progress, &message, context, &mut tail, &mut target);
            }
        });
    let outcome = match streamed {
        Ok(outcome) => outcome,
        Err(error) => {
            progress.clear();
            return Err(emulator_output_context(error, tail));
        }
    };
    if let Some(piece) = scanner.finish() {
        prompt.feed(&piece);
        emit_piece(&piece, &progress, &message, context, &mut tail, &mut target);
    }
    // Classify the license gate before a generic failure is assembled: this
    // scenario carries the whole ~17 KB agreement on stderr.
    if license::gate_detected(prompt.seen(), &outcome.stderr) {
        progress.clear();
        return Err(license::failure(binary));
    }
    finish_emulator_command(
        outcome.into_result(binary, None),
        progress,
        tail,
        |progress| match target {
            Some(target) => progress.finish(
                output::Status::Finished,
                format_args!("image '{version}' downloaded to {target}"),
            ),
            None => progress.finish(
                output::Status::Finished,
                format_args!("image '{version}' downloaded"),
            ),
        },
    )
}

/// Build the `-install` child plan.
///
/// The explicit SDK and the unified proxy delta are one construction, so a
/// future argument added here cannot accidentally lose either of them.
fn install_command_spec(
    binary: &Path,
    values: Vec<String>,
    sdk: &Path,
    proxy: &crate::proxy::ProxyPlan,
    redacted_proxy: Option<usize>,
) -> process::CommandSpec {
    let mut spec = process::CommandSpec::new(binary)
        .args(values)
        .env("DEVECO_SDK_HOME", sdk);
    proxy.apply_to(&mut spec);
    if let Some(index) = redacted_proxy {
        spec = spec.redact_argument(index);
    }
    spec
}

pub(super) fn remove_image(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    args: &ImageRemoveArgs,
) -> Result<()> {
    let device = device_type(args.device_type);
    // Removal only applies to a downloaded image, and the resolved record
    // supplies the upstream OS name instead of the user's short identifier.
    let catalog = discover_image_catalog(
        context,
        binary,
        sdk,
        Some(device),
        true,
        &process::SystemCommandExecutor,
    )?;
    let image = select_image(&catalog, device, &args.os_version)?;
    let version = image.os_version.clone();
    // The uninstall runs on the SDK the downloaded-image catalog was queried
    // through, so removal can never target a different SDK than discovery.
    let mut spec = process::CommandSpec::new(binary)
        .args(image_remove_args(args.device_type, &version))
        .env("DEVECO_SDK_HOME", sdk);
    // Removal has no proxy argument, but it still must not observe an inherited
    // endpoint when the caller disabled proxying.
    context.proxy.apply_to(&mut spec);
    let message = format!("emulator image '{version}' ({device})");
    let progress = output::Progress::spinner(context, output::ProgressStatus::Waiting, &message);
    let mut scanner = EmulatorLineScanner::new();
    let mut tail = VecDeque::new();
    let result = process::run_streaming_spec(context, &spec, |chunk| {
        for piece in scanner.feed(chunk) {
            forward_emulator_notice(&piece, &mut tail);
        }
    });
    if let Some(piece) = scanner.finish() {
        forward_emulator_notice(&piece, &mut tail);
    }
    finish_emulator_command(result, progress, tail, |progress| {
        progress.finish(
            output::Status::Removed,
            format_args!("image '{version}' removed"),
        )
    })
}

/// The validated plan for one image download.
///
/// The plan carries the catalog's canonical upstream `osVersion` and the
/// selected record's download state, so the installer never receives the
/// user's short identifier and the pre-install checks cannot be bypassed.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ImageDownloadPlan {
    os_version: String,
    downloaded: bool,
}

impl ImageDownloadPlan {
    /// The upstream `-install` argument vector for the resolved image.
    fn into_args(self, device: DeviceType, proxy: Option<&str>) -> Vec<String> {
        let mut values = vec![
            "-install".into(),
            "-deviceType".into(),
            device_type(device).into(),
            "-osVersion".into(),
            self.os_version,
            // Install asks for confirmation when the target directory is not
            // empty; hapx downloads without prompting so scripts never hang on
            // the tool's y/N question.
            "-force".into(),
        ];
        if let Some(proxy) = proxy {
            values.extend(["-http_proxy".into(), proxy.to_owned()]);
        }
        values
    }
}

/// Resolve a download request against the catalog without any side effect.
fn plan_image_download(
    catalog: &[ImageRecord],
    device: &str,
    requested: &str,
) -> Result<ImageDownloadPlan> {
    let image = select_image(catalog, device, requested)?;
    Ok(ImageDownloadPlan {
        os_version: image.os_version.clone(),
        downloaded: image.downloaded,
    })
}

/// The upstream `-uninstall` argument vector for a resolved image version.
fn image_remove_args(device: DeviceType, os_version: &str) -> Vec<String> {
    vec![
        "-uninstall".into(),
        "-deviceType".into(),
        device_type(device).into(),
        "-osVersion".into(),
        os_version.into(),
        // Uninstall asks for confirmation otherwise; hapx removes images
        // without prompting so scripts never hang on a y/N question.
        "-force".into(),
    ]
}

pub(super) fn image_list_args(args: &ImageListArgs) -> Vec<String> {
    let mut values = vec!["-imageList".to_owned()];
    if let Some(kind) = args.device_type {
        values.extend(["-deviceType".into(), device_type(kind).into()]);
    }
    if !args.all {
        values.extend(["-downloaded".into(), "true".into()]);
    }
    values
}

pub(super) fn render_image_list(value: &str, json: JsonArgs) -> Result<()> {
    let structured =
        output::JsonOutput::new(IMAGE_FIELDS, json.json, json.jq, "emulator image list")?;
    output::result(format_image_list(value, structured)?);
    Ok(())
}

const IMAGE_FIELDS: &[output::Field] = &[
    output::field("osVersion", "string", "OS version"),
    output::field("deviceType", "string", "Device type"),
    output::field("softwareVersion", "string", "Software version"),
    output::field("releaseType", "string", "Release type"),
    output::field("upgradable", "boolean", "Whether an upgrade is available"),
    output::field(
        "downloaded",
        "boolean",
        "Whether the image is installed locally",
    ),
];

fn format_image_list(value: &str, structured: Option<output::JsonOutput>) -> Result<String> {
    if value.trim().is_empty() {
        return match structured {
            Some(output) => output.format(&serde_json::Value::Array(Vec::new())),
            None => Ok("No emulator images found.\n".to_owned()),
        };
    }
    let parsed = serde_json::from_str::<serde_json::Value>(value);
    match (parsed, structured) {
        // Never treat a malformed external report as structured output.
        (Err(_), Some(_)) => {
            bail!("emulator image list is not valid JSON; cannot produce structured output")
        }
        (Err(_), None) => Ok(value.to_owned()),
        (Ok(parsed), structured) => {
            let images = display_image_records(&parsed);
            if let Some(output) = structured {
                return output.format(&serde_json::to_value(&images)?);
            }
            let rows = images
                .iter()
                .map(|image| {
                    vec![
                        image.os_version.clone(),
                        image.device_type.clone(),
                        image.software_version.clone(),
                        image.release_type.clone(),
                        image.upgradable.to_string(),
                        image.downloaded.to_string(),
                    ]
                })
                .collect::<Vec<_>>();
            if rows.is_empty() {
                return Ok("No emulator images found.\n".to_owned());
            }
            Ok(format!(
                "{}\n",
                output::table(
                    &[
                        "OS VERSION",
                        "DEVICE TYPE",
                        "SOFTWARE VERSION",
                        "RELEASE TYPE",
                        "UPGRADABLE",
                        "DOWNLOADED",
                    ],
                    &rows,
                )
            ))
        }
    }
}

fn image_versions_for_completion(downloaded_only: bool) -> Result<Vec<String>> {
    let base = std::env::current_dir()?;
    let cwd = completion_option("--directory", Some("-C"))
        .map(PathBuf::from)
        .map(|path| {
            if path.is_absolute() {
                path
            } else {
                base.join(path)
            }
        })
        .unwrap_or(base);
    let requested_toolchain = completion_option("--toolchain", None);
    let toolchain =
        crate::toolchain::ToolchainStore::open()?.resolve(requested_toolchain.as_deref(), &cwd)?;
    let context = Context {
        verbose: false,
        quiet: true,
        requested_toolchain,
        cwd,
        proxy: Default::default(),
        http: Default::default(),
        language_mode: None,
    };
    let device = completion_option("--device-type", None)
        .and_then(|value| DeviceType::from_str(&value, true).ok())
        .map(device_type);
    image_versions_for_completion_with_executor(
        &context,
        &toolchain.emulator(),
        &toolchain.root.join("sdk"),
        device,
        downloaded_only,
        &process::SystemCommandExecutor,
    )
}

fn image_versions_for_completion_with_executor(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    device: Option<&str>,
    downloaded_only: bool,
    executor: &impl process::CommandExecutor,
) -> Result<Vec<String>> {
    let catalog = discover_image_catalog(context, binary, sdk, device, downloaded_only, executor)?;
    Ok(software_versions(&catalog))
}

pub(super) fn complete_available_image_versions(current: &OsStr) -> Vec<CompletionCandidate> {
    let values = image_versions_for_completion(false).unwrap_or_default();
    complete(current, values)
}

pub(super) fn complete_downloaded_image_versions(current: &OsStr) -> Vec<CompletionCandidate> {
    let values = image_versions_for_completion(true).unwrap_or_default();
    complete(current, values)
}

/// One in-place emulator transfer segment, `6.5% (154664191/2368047697 bytes)`
/// as measured from `Emulator -install` (stdout, `\r`-separated) -> (position,
/// length).
///
/// The parse tolerates the decorations a real stream can carry: leading
/// carriage returns and notices, a percentage with or without decimals, and a
/// byte unit that newer builds may drop. It still refuses anything that does
/// not carry both figures, so unrelated text can never move the progress bar.
pub(super) fn parse_image_download_progress(piece: &str) -> Option<(u64, u64)> {
    let piece = piece.trim();
    // The percentage is whatever numeric token precedes the `%`; text before it
    // (a notice, a carriage return, a path) is irrelevant to the figures.
    let (percentage, rest) = piece.rsplit_once('%')?;
    if !ends_with_number(percentage) {
        return None;
    }
    let rest = rest.trim_start().strip_prefix('(')?.strip_suffix(')')?;
    let counts = rest.trim();
    let counts = counts
        .strip_suffix("bytes")
        .map(str::trim_end)
        .unwrap_or(counts);
    let (position, length) = counts.split_once('/')?;
    Some((position.trim().parse().ok()?, length.trim().parse().ok()?))
}

/// Whether `text` ends with a finite numeric figure such as `6`, `6.5` or
/// `100.0`.
///
/// The gate is deliberately loose about the figure's spelling: it only takes
/// the last run of digits and dots before the `%`, so a scientific-notation
/// percentage such as `1e8%` is read as `8`. A real emulator has never printed
/// one, and a wrong-but-present percentage only moves a display bar, so the
/// tolerance keeps the parser simple; the counts themselves stay strict, which
/// is what protects the bar from unrelated text.
fn ends_with_number(text: &str) -> bool {
    let token = text
        .trim_end()
        .rsplit(|character: char| !(character.is_ascii_digit() || character == '.'))
        .next()
        .unwrap_or_default();
    !token.is_empty() && token.parse::<f64>().is_ok_and(f64::is_finite)
}

/// Whether `piece` carries the shape of a transfer segment even though
/// [`parse_image_download_progress`] rejected it.
///
/// A rejected segment is reported instead of silently becoming failure-only
/// output, so an emulator format change is visible to the operator rather than
/// showing up as a progress bar that never moves. The
/// shape is the parenthesised `(position/length …)` counts a transfer always
/// carries, and it deliberately does **not** require the `bytes` unit, so an
/// upstream switch to another unit (`6.5% (1/2 MB)`) is still diagnosed.
///
/// Boundary: a drifted format that drops the parentheses (for example
/// `6.5% of 2368047697 bytes`) is not diagnosed; it only reaches the failure
/// tail. This heuristic is a diagnostic aid, never a gate on the bar.
pub(super) fn looks_like_image_download_progress(piece: &str) -> bool {
    let piece = piece.trim();
    piece.contains('%') && piece.contains('(') && piece.contains('/')
}

/// `the image will be download to <path>/` -> <path>.
pub(super) fn image_download_target(piece: &str) -> Option<String> {
    let path = piece
        .trim()
        .strip_prefix("the image will be download to ")?;
    let path = path.strip_suffix('/').unwrap_or(path);
    if path.is_empty() {
        None
    } else {
        Some(path.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::super::catalog::parse_image_catalog;
    use super::super::testing::{CaptureExecutor, context};
    use super::*;

    #[test]
    fn image_list_formats_empty_invalid_json_and_text_values() {
        let empty = output::JsonOutput::new(IMAGE_FIELDS, true, None, "emulator image list")
            .unwrap()
            .expect("--json requests structured output");
        assert_eq!(format_image_list("  ", Some(empty)).unwrap(), "[]\n");
        assert_eq!(
            format_image_list("", None).unwrap(),
            "No emulator images found.\n"
        );
        assert_eq!(format_image_list("not json", None).unwrap(), "not json");

        let value = r#"[{"OsVersion":"6.0.2","DeviceType":"phone","Downloaded":true}]"#;
        let structured = output::JsonOutput::new(IMAGE_FIELDS, true, None, "emulator image list")
            .unwrap()
            .expect("--json requests structured output");
        let json = format_image_list(value, Some(structured)).unwrap();
        assert!(json.contains("\"osVersion\": \"6.0.2\""));
        assert!(json.contains("\"downloaded\": true"));
        assert!(!json.contains("\"OsVersion\""));
        let table = format_image_list(value, None).unwrap();
        assert!(table.contains("OS VERSION"));
        assert!(table.contains("DEVICE TYPE"));
        assert!(table.contains("DOWNLOADED"));
        assert_eq!(table.lines().count(), 2);
        assert_eq!(
            table
                .lines()
                .nth(1)
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            ["6.0.2", "phone", "false", "true"]
        );
        assert!(table.ends_with('\n'));

        assert_eq!(
            format_image_list(r#"[null,{},[]]"#, None).unwrap(),
            "No emulator images found.\n"
        );
    }

    /// The measured phone catalog of `api-26.0.0.105-ide-26.0.0.851`:
    /// `6.1.0.126` is `HarmonyOS 6.1.1(24)`, and `6.1.0.130` is absent.
    const PHONE_CATALOG: &str = r#"[
        {"osVersion":"HarmonyOS 6.1.1(24)","deviceType":"phone","softwareVersion":"6.1.0.126","releaseType":"Release","upgradable":false,"downloaded":false},
        {"osVersion":"HarmonyOS 6.0.2(22)","deviceType":"phone","softwareVersion":"6.0.0.130","releaseType":"Release","upgradable":false,"downloaded":true}
    ]"#;

    fn phone_catalog() -> Vec<ImageRecord> {
        parse_image_catalog(PHONE_CATALOG).expect("the measured catalog fixture is valid JSON")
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

    fn spec_env(spec: &process::CommandSpec, key: &str) -> Option<String> {
        spec.env
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.to_string_lossy().into_owned())
    }

    #[test]
    fn install_spec_carries_the_resolved_proxy_environment() {
        let proxy = proxy_config();
        let values = vec![
            "-install".to_owned(),
            "-deviceType".to_owned(),
            "phone".to_owned(),
            "-http_proxy".to_owned(),
            "http://proxy-user:sample-secret@proxy.example:8080".to_owned(),
        ];
        let spec = install_command_spec(
            Path::new("/tools/Emulator"),
            values.clone(),
            Path::new("/sdk"),
            &proxy,
            Some(values.len() - 1),
        );

        for key in ["HTTP_PROXY", "http_proxy", "HTTPS_PROXY", "https_proxy"] {
            assert_eq!(
                spec_env(&spec, key).as_deref(),
                Some("http://proxy-user:sample-secret@proxy.example:8080"),
                "{key}"
            );
        }
        assert_eq!(spec_env(&spec, "NODE_USE_ENV_PROXY").as_deref(), Some("1"));
        assert_eq!(spec_env(&spec, "DEVECO_SDK_HOME").as_deref(), Some("/sdk"));
        let debug = format!("{spec:?}");
        assert!(!debug.contains("sample-secret"), "{debug}");
        assert!(debug.contains("<redacted>"), "{debug}");
    }

    #[test]
    fn install_spec_removes_every_managed_variable_when_proxying_is_disabled() {
        let proxy = crate::proxy::ProxyConfig::resolve(
            &crate::cli::ProxyArgs {
                no_proxy: true,
                ..Default::default()
            },
            &|name| Some(format!("http://inherited.example/{name}")),
        )
        .unwrap()
        .activate()
        .unwrap();
        let spec = install_command_spec(
            Path::new("/tools/Emulator"),
            vec!["-install".to_owned()],
            Path::new("/sdk"),
            &proxy,
            None,
        );

        for name in crate::proxy::MANAGED_ENVIRONMENT {
            assert!(
                spec.env_remove
                    .iter()
                    .any(|key| key.to_string_lossy().as_ref() == *name),
                "{name} must be removed"
            );
            assert!(
                !spec
                    .env
                    .iter()
                    .any(|(key, _)| key.to_string_lossy().as_ref() == *name),
                "{name} must not be assigned"
            );
        }
    }

    #[test]
    fn both_identifiers_plan_the_same_canonical_upstream_arguments() {
        let catalog = phone_catalog();
        let numeric = plan_image_download(&catalog, "phone", "6.1.0.126").unwrap();
        let named = plan_image_download(&catalog, "phone", "HarmonyOS 6.1.1(24)").unwrap();

        assert_eq!(numeric, named);
        // The short numeric identifier must never reach the installer as-is.
        assert_eq!(
            numeric.into_args(DeviceType::Phone, None),
            [
                "-install",
                "-deviceType",
                "phone",
                "-osVersion",
                "HarmonyOS 6.1.1(24)",
                "-force"
            ]
        );
    }

    #[test]
    fn plans_carry_the_canonical_version_and_the_record_download_state() {
        let catalog = phone_catalog();
        let planned = plan_image_download(&catalog, "phone", "6.1.0.126").unwrap();
        assert_eq!(planned.os_version, "HarmonyOS 6.1.1(24)");
        assert!(!planned.downloaded);

        let downloaded = plan_image_download(&catalog, "phone", "6.0.0.130").unwrap();
        assert_eq!(downloaded.os_version, "HarmonyOS 6.0.2(22)");
        assert!(downloaded.downloaded);
    }

    #[test]
    fn an_absent_version_is_rejected_during_planning_without_substitution() {
        let error = plan_image_download(&phone_catalog(), "phone", "6.1.0.130")
            .unwrap_err()
            .to_string();

        assert!(error.contains("phone"), "{error}");
        assert!(error.contains("6.1.0.130"), "{error}");
        assert!(
            error.contains("hapx emulator image list --all --device-type phone"),
            "{error}"
        );
        assert!(!error.contains("6.1.0.126"), "{error}");
    }

    #[test]
    fn image_version_completion_queries_the_requested_catalog_and_deduplicates_results() {
        let catalog = r#"[
            {"SoftWareVersion":"6.1.0.126"},
            {"SoftWareVersion":"6.0.0.130"},
            {"SoftWareVersion":"6.1.0.126"}
        ]"#;
        let executor =
            CaptureExecutor::with_results([Ok(catalog.to_owned()), Ok(catalog.to_owned())]);

        assert_eq!(
            image_versions_for_completion_with_executor(
                &context(),
                Path::new("/tools/Emulator"),
                Path::new("/toolchain/sdk"),
                None,
                false,
                &executor,
            )
            .unwrap(),
            ["6.1.0.126", "6.0.0.130"]
        );
        assert_eq!(
            image_versions_for_completion_with_executor(
                &context(),
                Path::new("/tools/Emulator"),
                Path::new("/toolchain/sdk"),
                Some("phone"),
                true,
                &executor,
            )
            .unwrap(),
            ["6.1.0.126", "6.0.0.130"]
        );

        let commands = executor.commands.borrow();
        assert_eq!(commands[0].args, ["-imageList"]);
        assert_eq!(
            commands[1].args,
            ["-imageList", "-deviceType", "phone", "-downloaded", "true"]
        );
        assert!(commands.iter().all(|command| command.env
            == [("DEVECO_SDK_HOME".into(), "/toolchain/sdk".into())]));
    }

    #[test]
    fn image_arguments_cover_install_uninstall_and_list_filters() {
        // Downloads always clear their target directory without prompting, and
        // the installer only ever receives the catalog's canonical OS name.
        let install = ImageDownloadPlan {
            os_version: "HarmonyOS 6.0.2(22)".to_owned(),
            downloaded: false,
        };
        assert_eq!(
            install.into_args(DeviceType::Tablet, None),
            [
                "-install",
                "-deviceType",
                "tablet",
                "-osVersion",
                "HarmonyOS 6.0.2(22)",
                "-force"
            ]
        );
        assert_eq!(
            image_remove_args(DeviceType::Wearable, "HarmonyOS 5.1.0(18)"),
            [
                "-uninstall",
                "-deviceType",
                "wearable",
                "-osVersion",
                "HarmonyOS 5.1.0(18)",
                "-force"
            ]
        );
        assert_eq!(
            image_list_args(&ImageListArgs {
                device_type: Some(DeviceType::TwoInOne),
                all: false,
                json: JsonArgs::default(),
            }),
            ["-imageList", "-deviceType", "2in1", "-downloaded", "true"]
        );
        assert_eq!(
            image_list_args(&ImageListArgs {
                device_type: None,
                all: true,
                json: JsonArgs {
                    json: true,
                    jq: None
                },
            }),
            ["-imageList"]
        );
    }

    #[test]
    fn parses_image_download_progress_percent_and_bytes() {
        assert_eq!(
            parse_image_download_progress("6.5% (154664191/2368047697 bytes)"),
            Some((154664191, 2368047697))
        );
        assert_eq!(
            parse_image_download_progress("100.0% (2368047697/2368047697 bytes)"),
            Some((2368047697, 2368047697))
        );
        assert_eq!(
            parse_image_download_progress("0.0% (0/2368047697 bytes)"),
            Some((0, 2368047697))
        );
        // The exact figures `Emulator -install` printed on this machine
        // (api-26.0.0.105-ide-26.0.0.851), read from its in-place stdout.
        assert_eq!(
            parse_image_download_progress("0.0% (15597/2313181590 bytes)"),
            Some((15597, 2313181590))
        );
        assert_eq!(
            parse_image_download_progress("99.2% (2295315693/2313181590 bytes)"),
            Some((2295315693, 2313181590))
        );
        assert_eq!(parse_image_download_progress("image downloaded"), None);
        assert_eq!(parse_image_download_progress(""), None);
        // The percentage figure itself is checked loosely on purpose (see
        // `ends_with_number`): only the last digit run before `%` is read, so
        // an exotic spelling is accepted rather than rejected. Documented here
        // so the looseness is a stated choice and not an accident.
        assert_eq!(
            parse_image_download_progress("1e8% (1/2 bytes)"),
            Some((1, 2))
        );
    }

    #[test]
    fn progress_parsing_tolerates_real_stream_decorations_and_rejects_broken_figures() {
        // Decorations the live stream can carry around the same figures.
        for piece in [
            "\r6.5% (154664191/2368047697 bytes)",
            "  \t6.5% (154664191/2368047697 bytes)  ",
            "Downloading 6.5% (154664191/2368047697 bytes)",
            "6.5% (154664191/2368047697)",
            "6.5 % ( 154664191 / 2368047697 bytes )",
            "6% (1/2 bytes)",
        ] {
            assert!(
                parse_image_download_progress(piece).is_some(),
                "{piece:?} must parse"
            );
        }

        // A percentage must be numeric and both figures must be present and
        // integral, so unrelated text never moves the bar.
        for piece in [
            "% (154664191/2368047697 bytes)",
            "many% (154664191/2368047697 bytes)",
            "6.5 (154664191/2368047697 bytes)",
            "6.5% 154664191/2368047697 bytes",
            "6.5% (154664191 bytes)",
            "6.5% (154664191/)",
            "6.5% (/2368047697 bytes)",
            "6.5% (154664191.5/2368047697 bytes)",
            "6.5% (1.5e8/2368047697 bytes)",
            "6.5% (154664191/2368047697 bytes",
            "6.5% 154664191/2368047697 bytes)",
            "image downloaded",
            "the image will be download to /tmp/emu/system-image/",
            "",
        ] {
            assert_eq!(
                parse_image_download_progress(piece),
                None,
                "{piece:?} must not parse"
            );
        }
    }

    #[test]
    fn progress_shaped_segments_are_recognised_for_diagnostics() {
        // Figures that parse are progress, so they never need a diagnostic.
        assert!(looks_like_image_download_progress(
            "6.5% (154664191/2368047697 bytes)"
        ));
        // A changed emulator format still carries the shape, which is exactly
        // what must be reported instead of silently stalling the bar. That
        // includes a switch away from the `bytes` unit, which the shape test
        // must not depend on.
        assert!(looks_like_image_download_progress("6.5% (1/2 MB)"));
        assert!(looks_like_image_download_progress("6.5% (1/2)"));
        assert!(!looks_like_image_download_progress("image downloaded"));
        assert!(!looks_like_image_download_progress("Downloading 6.5%"));
        // Documented boundary of the heuristic: no parenthesised counts, so it
        // is not diagnosed (it still only reaches the failure tail).
        assert!(!looks_like_image_download_progress(
            "6.5% of 2368047697 bytes"
        ));
        assert!(!looks_like_image_download_progress(
            "the image will be download to /tmp/emu/system-image/"
        ));
    }

    #[test]
    fn extracts_image_download_target_lines() {
        assert_eq!(
            image_download_target("the image will be download to /tmp/emu/system-image/"),
            Some("/tmp/emu/system-image".to_owned())
        );
        assert_eq!(image_download_target("downloading"), None);
        assert_eq!(
            image_download_target("the image will be download to "),
            None
        );
        assert_eq!(
            image_download_target("the image will be download to /tmp/"),
            Some("/tmp".to_owned())
        );
    }
}

/// Hermetic end-to-end coverage of the SDK license gate. Each case replays the
/// byte sequences measured on `api-26.0.0.105-ide-26.0.0.851` through a fake
/// `Emulator`, so no real toolchain, network or user agreement state is needed.
#[cfg(all(test, unix))]
mod license_gate_tests {
    use std::path::PathBuf;

    use super::super::testing::{
        FakeEmulator, accept_body, agreement_only_body, context, download_body, gate_body,
    };
    use super::*;

    /// A phone image that is available but not installed, so the installer runs.
    const AVAILABLE: &str = r#"[
        {"osVersion":"HarmonyOS 6.1.1(24)","deviceType":"phone","softwareVersion":"6.1.0.126","releaseType":"Release","upgradable":false,"downloaded":false}
    ]"#;

    /// The same image after it was installed locally.
    const INSTALLED: &str = r#"[
        {"osVersion":"HarmonyOS 6.1.1(24)","deviceType":"phone","softwareVersion":"6.1.0.126","releaseType":"Release","upgradable":false,"downloaded":true}
    ]"#;

    /// The first upstream call: the full catalog, which carries the canonical
    /// OS name and the download state.
    const CATALOG_COMMAND: &str = "-imageList -deviceType phone";

    /// The SDK root a resolved toolchain hands to `download_image`.
    ///
    /// The fake `Emulator` ignores it, but the parameter is what keeps the
    /// catalog query and `image list` on the same `DEVECO_SDK_HOME` path, so
    /// these gate cases exercise the real call shape.
    fn sdk() -> PathBuf {
        PathBuf::from("/toolchain/sdk")
    }

    fn download_args(accept_agreements: bool, force: bool) -> ImageVersionArgs {
        download_args_for("6.1.0.126", accept_agreements, force)
    }

    fn download_args_for(
        os_version: &str,
        accept_agreements: bool,
        force: bool,
    ) -> ImageVersionArgs {
        ImageVersionArgs {
            device_type: DeviceType::Phone,
            os_version: os_version.to_owned(),
            force,
            accept_agreements,
        }
    }

    /// The upstream installer invocation for the resolved OS name.
    fn install_command() -> &'static str {
        "-install -deviceType phone -osVersion HarmonyOS 6.1.1(24) -force"
    }

    fn assert_bounded_license_failure(message: &str) {
        assert!(
            message.contains("HarmonyOS SDK License Agreement"),
            "{message}"
        );
        assert!(message.contains("-license accept"), "{message}");
        assert!(message.contains("DevEco Studio"), "{message}");
        assert!(message.contains("--accept-agreements"), "{message}");
        assert!(message.lines().count() <= 20, "{message}");
        assert!(message.len() <= 4 * 1024, "{message}");
        // The agreement text must never reach the error chain.
        assert!(
            !message.contains("Please agree to the agreement first."),
            "{message}"
        );
        assert!(
            !message.contains("---------------------------------------"),
            "{message}"
        );
    }

    #[test]
    fn a_gated_download_fails_bounded_without_reading_stdin() {
        let fake = FakeEmulator::new(AVAILABLE, &gate_body(0), "exit 0");
        let error = download_image(
            &context(),
            &fake.binary(),
            &sdk(),
            &download_args(false, false),
        )
        .expect_err("an unaccepted agreement must fail the download");

        assert_bounded_license_failure(&format!("{error:#}"));
        assert_eq!(fake.commands(), [CATALOG_COMMAND, install_command()]);
        // Upstream reached EOF: hapx answered neither `y` nor an empty line.
        assert_eq!(fake.stdin_reads(), ["stdin:EOF"]);
    }

    #[test]
    fn a_gated_download_that_exits_non_zero_is_classified_the_same_way() {
        let fake = FakeEmulator::new(AVAILABLE, &gate_body(1), "exit 0");
        let error = download_image(
            &context(),
            &fake.binary(),
            &sdk(),
            &download_args(false, true),
        )
        .expect_err("an unaccepted agreement must fail the download");

        assert_bounded_license_failure(&format!("{error:#}"));
        assert_eq!(fake.commands(), [CATALOG_COMMAND, install_command()]);
        assert_eq!(fake.stdin_reads(), ["stdin:EOF"]);
    }

    #[test]
    fn an_agreement_on_stderr_alone_is_still_classified_as_the_gate() {
        let fake = FakeEmulator::new(AVAILABLE, &agreement_only_body(1), "exit 0");
        let error = download_image(
            &context(),
            &fake.binary(),
            &sdk(),
            &download_args(false, true),
        )
        .expect_err("an unaccepted agreement must fail the download");

        assert_bounded_license_failure(&format!("{error:#}"));
        assert_eq!(fake.commands(), [CATALOG_COMMAND, install_command()]);
    }

    #[test]
    fn an_explicitly_requested_download_accepts_the_agreement_first() {
        let fake = FakeEmulator::new(AVAILABLE, &download_body(), &accept_body());
        download_image(
            &context(),
            &fake.binary(),
            &sdk(),
            &download_args(true, false),
        )
        .expect("the fake tool accepts the agreement and downloads");

        assert_eq!(
            fake.commands(),
            [CATALOG_COMMAND, "-license accept", install_command()]
        );
        // The acceptance runs non-interactively too: upstream only ever sees EOF.
        assert_eq!(fake.stdin_reads(), ["stdin:EOF", "stdin:EOF"]);
    }

    #[test]
    fn a_failed_acceptance_stops_before_installing_anything() {
        let accept_failure = "printf '%s\\n' \"Emulator: Unknown option 'accept'.\" >&2\nexit 1";
        let fake = FakeEmulator::new(AVAILABLE, &download_body(), accept_failure);
        let error = download_image(
            &context(),
            &fake.binary(),
            &sdk(),
            &download_args(true, false),
        )
        .expect_err("a failed acceptance must stop the command");

        let message = format!("{error:#}");
        assert!(message.contains("failed to accept HarmonyOS agreements"));
        assert!(message.ends_with("(1)"), "{message}");
        assert!(message.lines().count() <= 20, "{message}");
        assert_eq!(fake.commands(), [CATALOG_COMMAND, "-license accept"]);
    }

    #[test]
    fn a_download_that_is_already_present_never_accepts_the_agreement() {
        // Either identifier of the same downloaded record short-circuits.
        for requested in ["6.1.0.126", "HarmonyOS 6.1.1(24)"] {
            let fake = FakeEmulator::new(INSTALLED, &download_body(), &accept_body());
            download_image(
                &context(),
                &fake.binary(),
                &sdk(),
                &download_args_for(requested, true, false),
            )
            .expect("an already downloaded image is reported without downloading");

            assert_eq!(fake.commands(), [CATALOG_COMMAND], "{requested}");
            assert!(fake.stdin_reads().is_empty(), "{requested}");
        }
    }

    #[test]
    fn install_arguments_carry_the_emulator_proxy_only_when_configured() {
        let plan = ImageDownloadPlan {
            os_version: "HarmonyOS 6.1.1(24)".to_owned(),
            downloaded: false,
        };
        assert_eq!(
            plan.into_args(DeviceType::Phone, None),
            [
                "-install",
                "-deviceType",
                "phone",
                "-osVersion",
                "HarmonyOS 6.1.1(24)",
                "-force",
            ]
        );
        let plan = ImageDownloadPlan {
            os_version: "HarmonyOS 6.1.1(24)".to_owned(),
            downloaded: false,
        };
        let expected = [
            "-install",
            "-deviceType",
            "phone",
            "-osVersion",
            "HarmonyOS 6.1.1(24)",
            "-force",
            "-http_proxy",
            "http://proxy-user:sample-secret@proxy.example:8080",
        ];
        assert_eq!(
            plan.into_args(
                DeviceType::Phone,
                Some("http://proxy-user:sample-secret@proxy.example:8080")
            ),
            expected
        );
    }

    #[test]
    fn a_forced_download_still_validates_the_version_before_reinstalling() {
        let fake = FakeEmulator::new(INSTALLED, &download_body(), "exit 0");
        download_image(
            &context(),
            &fake.binary(),
            &sdk(),
            &download_args(false, true),
        )
        .expect("--force reinstalls an already downloaded image");

        assert_eq!(fake.commands(), [CATALOG_COMMAND, install_command()]);
        assert_eq!(fake.stdin_reads(), ["stdin:EOF"]);
    }

    #[test]
    fn an_absent_version_fails_before_any_install_or_license_side_effect() {
        let fake = FakeEmulator::new(AVAILABLE, &download_body(), &accept_body());
        let error = download_image(
            &context(),
            &fake.binary(),
            &sdk(),
            &download_args_for("6.1.0.130", true, false),
        )
        .expect_err("an unknown version must fail before the installer runs");

        let message = format!("{error:#}");
        assert!(message.contains("phone"), "{message}");
        assert!(message.contains("6.1.0.130"), "{message}");
        assert!(
            message.contains("hapx emulator image list --all --device-type phone"),
            "{message}"
        );
        // Never guess a substitute image.
        assert!(!message.contains("HarmonyOS 6.1.1(24)"), "{message}");
        assert_eq!(fake.commands(), [CATALOG_COMMAND]);
        assert!(fake.stdin_reads().is_empty());
    }

    #[test]
    fn the_resolved_os_name_reaches_the_installer_as_one_argument() {
        let fake = FakeEmulator::new(AVAILABLE, &download_body(), "exit 0");
        download_image(
            &context(),
            &fake.binary(),
            &sdk(),
            &download_args(false, true),
        )
        .expect("the recorded download succeeds");

        assert_eq!(fake.commands(), [CATALOG_COMMAND, install_command()]);
        assert_eq!(fake.stdin_reads(), ["stdin:EOF"]);
        // The full label — spaces and parentheses included — is one argv entry.
        assert_eq!(
            fake.arguments().last().unwrap().as_slice(),
            [
                "-install",
                "-deviceType",
                "phone",
                "-osVersion",
                "HarmonyOS 6.1.1(24)",
                "-force"
            ]
        );
    }

    #[test]
    fn a_corrupt_catalog_is_propagated_instead_of_treated_as_empty() {
        let fake = FakeEmulator::new("not json", &download_body(), &accept_body());
        let error = download_image(
            &context(),
            &fake.binary(),
            &sdk(),
            &download_args(true, false),
        )
        .expect_err("a corrupt catalog must fail the download");

        assert!(format!("{error:#}").contains("not valid JSON"), "{error:#}");
        assert_eq!(fake.commands(), [CATALOG_COMMAND]);
        assert!(fake.stdin_reads().is_empty());
    }

    #[test]
    fn a_failing_catalog_query_is_propagated_before_any_side_effect() {
        let fake =
            FakeEmulator::with_image_list_status(AVAILABLE, 1, &download_body(), &accept_body());
        let error = download_image(
            &context(),
            &fake.binary(),
            &sdk(),
            &download_args(true, true),
        )
        .expect_err("a non-zero catalog query must fail the download");

        assert!(
            format!("{error:#}").contains("image list query failed"),
            "{error:#}"
        );
        assert_eq!(fake.commands(), [CATALOG_COMMAND]);
        assert!(fake.stdin_reads().is_empty());
    }

    #[test]
    fn an_ordinary_upstream_failure_keeps_its_reported_tail() {
        let notice = "The type or version entered is incorrect; download is not possible.";
        let fake = FakeEmulator::new(
            AVAILABLE,
            &format!("printf '%s\\n' \"{notice}\" >&2\nexit 3"),
            "exit 0",
        );
        let error = download_image(
            &context(),
            &fake.binary(),
            &sdk(),
            &download_args(false, true),
        )
        .expect_err("a non-zero upstream exit is still a failure");

        let message = format!("{error:#}");
        assert!(message.contains(notice), "{message}");
        assert!(message.contains("status 3"), "{message}");
    }
}

/// Hermetic coverage of: every emulator protocol command that the
/// image subcommands run must observe the *selected* toolchain's SDK, never an
/// absent or different `DEVECO_SDK_HOME` inherited from the parent process.
#[cfg(all(test, unix))]
mod sdk_env_tests {
    use std::{
        ffi::{OsStr, OsString},
        sync::{Mutex, MutexGuard},
    };

    use super::super::testing::{FakeEmulator, accept_body, context, download_body};
    use super::*;

    /// A phone image that is available but not installed, so the installer runs.
    const AVAILABLE: &str = r#"[
        {"osVersion":"HarmonyOS 6.1.1(24)","deviceType":"phone","softwareVersion":"6.1.0.126","releaseType":"Release","upgradable":false,"downloaded":false}
    ]"#;

    /// The same image after it was installed locally, so removal can proceed.
    const INSTALLED: &str = r#"[
        {"osVersion":"HarmonyOS 6.1.1(24)","deviceType":"phone","softwareVersion":"6.1.0.126","releaseType":"Release","upgradable":false,"downloaded":true}
    ]"#;

    /// A body that reports a completed uninstall and exits successfully.
    const UNINSTALL_OK: &str = "printf '%s\\n' 'The image is uninstalled successfully.'\nexit 0";

    fn sdk() -> PathBuf {
        PathBuf::from("/toolchain/sdk")
    }

    fn download_catalog_command() -> &'static str {
        "-imageList -deviceType phone"
    }

    fn remove_catalog_command() -> &'static str {
        "-imageList -deviceType phone -downloaded true"
    }

    fn install_command() -> &'static str {
        "-install -deviceType phone -osVersion HarmonyOS 6.1.1(24) -force"
    }

    fn uninstall_command() -> &'static str {
        "-uninstall -deviceType phone -osVersion HarmonyOS 6.1.1(24) -force"
    }

    fn download_args(accept_agreements: bool) -> ImageVersionArgs {
        ImageVersionArgs {
            device_type: DeviceType::Phone,
            os_version: "6.1.0.126".to_owned(),
            force: false,
            accept_agreements,
        }
    }

    fn remove_args() -> ImageRemoveArgs {
        ImageRemoveArgs {
            device_type: DeviceType::Phone,
            os_version: "6.1.0.126".to_owned(),
        }
    }

    /// Serializes the cases that replace the test process's `DEVECO_SDK_HOME`.
    fn env_lock() -> MutexGuard<'static, ()> {
        static PARENT_SDK_ENV: Mutex<()> = Mutex::new(());
        PARENT_SDK_ENV
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Replaces the test process's `DEVECO_SDK_HOME` for one case and restores
    /// the previous value on drop, so a mutated parent environment can never
    /// leak into another test.
    struct ParentSdkEnv {
        previous: Option<OsString>,
    }

    impl ParentSdkEnv {
        fn replace(value: Option<&OsStr>) -> Self {
            let previous = std::env::var_os("DEVECO_SDK_HOME");
            // SAFETY: every case that mutates `DEVECO_SDK_HOME` holds `env_lock`
            // for its whole run, and no other test in this binary reads the
            // variable, so the replacement cannot race with another thread's
            // environment access.
            unsafe {
                match value {
                    Some(value) => std::env::set_var("DEVECO_SDK_HOME", value),
                    None => std::env::remove_var("DEVECO_SDK_HOME"),
                }
            }
            Self { previous }
        }
    }

    impl Drop for ParentSdkEnv {
        fn drop(&mut self) {
            // SAFETY: the owner of `env_lock` restores the variable before any
            // other case acquires the lock, as documented on `replace`.
            unsafe {
                match &self.previous {
                    Some(value) => std::env::set_var("DEVECO_SDK_HOME", value),
                    None => std::env::remove_var("DEVECO_SDK_HOME"),
                }
            }
        }
    }

    #[test]
    fn download_acceptance_and_installation_observe_the_selected_sdk_when_the_parent_has_none() {
        let _guard = env_lock();
        let parent = ParentSdkEnv::replace(None);
        let fake = FakeEmulator::new(AVAILABLE, &download_body(), &accept_body());
        download_image(&context(), &fake.binary(), &sdk(), &download_args(true))
            .expect("the fake tool accepts the agreement and downloads");
        drop(parent);

        assert_eq!(
            fake.commands(),
            [
                download_catalog_command(),
                "-license accept",
                install_command()
            ]
        );
        // A missing parent variable can only be overcome by the plan setting
        // the selected SDK explicitly on every invocation.
        assert_eq!(fake.sdk_envs(), ["/toolchain/sdk"; 3]);
        assert_eq!(fake.stdin_reads(), ["stdin:EOF", "stdin:EOF"]);
    }

    #[test]
    fn a_conflicting_parent_sdk_never_displaces_the_selected_sdk() {
        let _guard = env_lock();
        let parent = ParentSdkEnv::replace(Some(OsStr::new("/parent/other/sdk")));
        let fake = FakeEmulator::new(AVAILABLE, &download_body(), &accept_body());
        download_image(&context(), &fake.binary(), &sdk(), &download_args(true))
            .expect("the explicit acceptance downloads through the selected SDK");
        remove_image(&context(), &fake.binary(), &sdk(), &remove_args())
            .expect("the fake tool reports a completed uninstall");
        drop(parent);

        assert_eq!(
            fake.commands(),
            [
                download_catalog_command(),
                "-license accept",
                install_command(),
                remove_catalog_command(),
                uninstall_command(),
            ]
        );
        // Every invocation, including the streamed removal, observes the SDK the
        // toolchain resolution selected, not the parent's different path.
        assert_eq!(fake.sdk_envs(), ["/toolchain/sdk"; 5]);
    }

    #[test]
    fn removal_streams_the_uninstall_with_the_selected_sdk() {
        let _guard = env_lock();
        let parent = ParentSdkEnv::replace(None);
        let fake = FakeEmulator::new(INSTALLED, UNINSTALL_OK, &accept_body());
        remove_image(&context(), &fake.binary(), &sdk(), &remove_args())
            .expect("the fake tool reports a completed uninstall");
        drop(parent);

        assert_eq!(
            fake.commands(),
            [remove_catalog_command(), uninstall_command()]
        );
        assert_eq!(fake.sdk_envs(), ["/toolchain/sdk"; 2]);
    }

    #[test]
    fn a_failing_remove_catalog_never_reaches_the_uninstall() {
        let _guard = env_lock();
        let parent = ParentSdkEnv::replace(Some(OsStr::new("/parent/other/sdk")));
        let fake = FakeEmulator::with_image_list_status(INSTALLED, 1, UNINSTALL_OK, &accept_body());
        let error = remove_image(&context(), &fake.binary(), &sdk(), &remove_args())
            .expect_err("a non-zero catalog query must fail the removal");

        assert!(
            format!("{error:#}").contains("image list query failed"),
            "{error:#}"
        );
        assert_eq!(fake.commands(), [remove_catalog_command()]);
        assert_eq!(fake.sdk_envs(), ["/toolchain/sdk"]);
        drop(parent);
    }

    #[test]
    fn an_absent_remove_version_stops_before_any_uninstall() {
        let _guard = env_lock();
        let parent = ParentSdkEnv::replace(Some(OsStr::new("/parent/other/sdk")));
        let fake = FakeEmulator::new(INSTALLED, UNINSTALL_OK, &accept_body());
        let error = remove_image(
            &context(),
            &fake.binary(),
            &sdk(),
            &remove_args_with("6.1.0.130"),
        )
        .expect_err("an unknown version must fail before the uninstaller runs");

        assert!(format!("{error:#}").contains("6.1.0.130"), "{error:#}");
        assert_eq!(fake.commands(), [remove_catalog_command()]);
        assert_eq!(fake.sdk_envs(), ["/toolchain/sdk"]);
        drop(parent);
    }

    fn remove_args_with(os_version: &str) -> ImageRemoveArgs {
        ImageRemoveArgs {
            device_type: DeviceType::Phone,
            os_version: os_version.to_owned(),
        }
    }
}
