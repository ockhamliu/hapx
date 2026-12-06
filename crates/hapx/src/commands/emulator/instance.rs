use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result, bail};
use clap_complete::CompletionCandidate;
use serde::Serialize;

use crate::{cli::JsonArgs, completion::complete, context::Context, output, process};

use super::catalog::{discover_image_catalog, select_image};
use super::runtime::{emulator_details_with_executor, running_emulators};
use super::{EmulatorCreateArgs, device_type};

pub(super) fn ensure_name_available(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    name: &str,
) -> Result<()> {
    ensure_name_available_with_executor(context, binary, sdk, name, &process::SystemCommandExecutor)
}

fn ensure_name_available_with_executor(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    name: &str,
    executor: &impl process::CommandExecutor,
) -> Result<()> {
    if emulator_exists_with_executor(context, binary, sdk, name, executor)? {
        bail!(
            "emulator '{name}' already exists; start it with `hapx emulator start {name}` \
             or pick a different name"
        );
    }
    Ok(())
}

fn create_args(args: &EmulatorCreateArgs, os_version: &str) -> Vec<String> {
    // The Emulator tool takes the instance name directly after `-create`:
    // there is no `-name` flag (unlike `-delete`, the parser rejects it).
    let mut values = vec![
        "-create".into(),
        args.name.clone(),
        "-deviceType".into(),
        device_type(args.device_type).into(),
        "-osVersion".into(),
        os_version.into(),
    ];
    if let Some(enabled) = args.enable_snapshot {
        values.extend([
            "-hotBoot".into(),
            if enabled { "true" } else { "false" }.into(),
        ]);
    }
    if args.force {
        values.push("-force".into());
    }
    values
}

/// Creates an emulator instance and reports a single status line instead of
/// streaming the tool's raw output to the terminal.
pub(super) fn create_emulator(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    args: &EmulatorCreateArgs,
) -> Result<()> {
    create_emulator_with_executor(context, binary, sdk, args, &process::SystemCommandExecutor)
}

fn create_emulator_with_executor(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    args: &EmulatorCreateArgs,
    executor: &impl process::CommandExecutor,
) -> Result<()> {
    let os_version = resolve_create_os_version_with_executor(context, binary, sdk, args, executor)?;
    let mut spec = process::CommandSpec::new(binary)
        .args(create_args(args, &os_version))
        .env("DEVECO_SDK_HOME", sdk);
    // `-create` has no documented proxy option. The environment is still the
    // unified plan; whether this tool version reads it is recorded in the
    // compatibility matrix rather than assumed.
    context.proxy.apply_to(&mut spec);
    let output = executor.capture(context, &spec)?;
    let detail = output.trim();
    if output_reports_failure(detail, &["failed"]) {
        bail!("failed to create emulator '{}': {detail}", args.name);
    }
    if !emulator_exists_with_executor(context, binary, sdk, &args.name, executor)? {
        if detail.is_empty() {
            bail!("failed to create emulator '{}'", args.name);
        }
        bail!("failed to create emulator '{}': {detail}", args.name);
    }
    show_emulator_output(context, detail);
    output::status(
        context,
        output::Status::Created,
        format_args!("emulator '{}'", args.name),
    );
    Ok(())
}

/// The image catalog exposes a short software version for user selection, but
/// `-create` requires the corresponding full HarmonyOS version label. The same
/// catalog lookup backs `image download` and `image remove`, so every command
/// resolves both identifiers identically.
fn resolve_create_os_version_with_executor(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    args: &EmulatorCreateArgs,
    executor: &impl process::CommandExecutor,
) -> Result<String> {
    let device = device_type(args.device_type);
    // Creating an instance only accepts an already downloaded image, which the
    // tool's own `-downloaded true` filter expresses.
    let catalog = discover_image_catalog(context, binary, sdk, Some(device), true, executor)?;
    let image = select_image(&catalog, device, &args.os_version)?;
    Ok(image.os_version.clone())
}

/// The emulator tool sometimes reports failures as plain text while still
/// exiting successfully, so treat failure markers in captured output as errors.
fn output_reports_failure(output: &str, markers: &[&str]) -> bool {
    let normalized = output.to_ascii_lowercase();
    markers.iter().any(|marker| normalized.contains(marker))
}

/// Shows the emulator tool's captured output only under `--verbose`; the
/// default output is the unified status message.
fn show_emulator_output(context: &Context, detail: &str) {
    if context.verbose && !detail.is_empty() {
        output::detail(context, format_args!("emulator output:\n{detail}"));
    }
}

/// Removes an emulator instance and reports a single status line instead of
/// the tool's verbose stderr chatter. `-force` skips the tool's interactive
/// confirmation; the tool exits 0 whether removal worked or not, so success
/// is verified against its own instance list before and after.
pub(super) fn remove_emulator(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    name: &str,
) -> Result<()> {
    remove_emulator_with_executor(context, binary, sdk, name, &process::SystemCommandExecutor)
}

fn remove_emulator_with_executor(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    name: &str,
    executor: &impl process::CommandExecutor,
) -> Result<()> {
    if !emulator_exists_with_executor(context, binary, sdk, name, executor)? {
        bail!("emulator '{name}' does not exist");
    }
    let spec = process::CommandSpec::new(binary).args(["-delete", name, "-force"]);
    executor.capture(context, &spec)?;
    if emulator_exists_with_executor(context, binary, sdk, name, executor)? {
        bail!("failed to remove emulator '{name}'");
    }
    output::status(
        context,
        output::Status::Removed,
        format_args!("emulator '{name}'"),
    );
    Ok(())
}

/// Whether the emulator tool's instance list contains the given name. Querying
/// the tool itself keeps checks honest when deployed folders are stale or
/// instances are stored elsewhere.
fn emulator_exists_with_executor(
    context: &Context,
    binary: &Path,
    sdk: &Path,
    name: &str,
    executor: &impl process::CommandExecutor,
) -> Result<bool> {
    Ok(
        emulator_details_with_executor(context, binary, sdk, executor)?
            .iter()
            .any(|instance| instance.get("name").and_then(serde_json::Value::as_str) == Some(name)),
    )
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct EmulatorSummary {
    name: String,
    version: String,
    is_running: bool,
    serial: String,
    os_version: String,
}

pub(super) fn list(context: &Context, hdc: &Path, args: JsonArgs) -> Result<()> {
    let structured = output::JsonOutput::new(EMULATOR_FIELDS, args.json, args.jq, "emulator list")?;
    let running = running_emulators(context, hdc)?;
    let instances = emulator_summaries(instances()?, &running);
    let value = serde_json::to_value(&instances)?;
    match structured {
        Some(output) => output::result(output.format(&value)?),
        None => {
            if instances.is_empty() {
                output::result("No emulator instances found.\n");
            } else {
                output::result(format_emulators(&instances)?);
            }
        }
    }
    Ok(())
}

fn emulator_summaries(
    instances: Vec<BTreeMap<String, String>>,
    running: &BTreeMap<String, String>,
) -> Vec<EmulatorSummary> {
    let mut instances = instances
        .into_iter()
        .map(|mut instance| {
            let name = instance.remove("name").unwrap_or_default();
            let serial = running.get(&name).cloned().unwrap_or_default();
            EmulatorSummary {
                name,
                version: crate::device::normalize_os_version(
                    &instance.remove("os.softwareVersion").unwrap_or_default(),
                ),
                is_running: !serial.is_empty(),
                serial,
                os_version: crate::device::normalize_os_version(
                    &instance.remove("os.osVersion").unwrap_or_default(),
                ),
            }
        })
        .collect::<Vec<_>>();
    instances.sort_by(|a, b| a.name.cmp(&b.name));
    instances
}

const EMULATOR_FIELDS: &[output::Field] = &[
    output::field("name", "string", "Emulator instance name"),
    output::field("version", "string", "Software version"),
    output::field("isRunning", "boolean", "Whether the instance is running"),
    output::field("serial", "string", "hdc target serial when running"),
    output::field("osVersion", "string", "OS version"),
];

fn format_emulators(instances: &[EmulatorSummary]) -> Result<String> {
    if instances.is_empty() {
        return Ok("No emulator instances found.\n".to_owned());
    }
    let rows = instances
        .iter()
        .map(|instance| {
            vec![
                instance.name.clone(),
                instance.version.clone(),
                if instance.is_running {
                    "running".to_owned()
                } else {
                    "stopped".to_owned()
                },
                instance.serial.clone(),
                instance.os_version.clone(),
            ]
        })
        .collect::<Vec<_>>();
    Ok(format!(
        "{}\n",
        output::table(
            &["NAME", "VERSION", "STATUS", "SERIAL", "OS VERSION"],
            &rows,
        )
    ))
}

fn instances() -> Result<Vec<BTreeMap<String, String>>> {
    instances_from(&deployed_root()?, &image_root()?)
}

fn instances_from(root: &Path, images: &Path) -> Result<Vec<BTreeMap<String, String>>> {
    let mut result = Vec::new();
    if !root.exists() {
        return Ok(result);
    }
    for entry in fs::read_dir(root)? {
        let path = entry?.path().join("config.ini");
        if !path.is_file() {
            continue;
        }
        let mut values = BTreeMap::new();
        for line in fs::read_to_string(path)?.lines() {
            if let Some((key, value)) = line.split_once('=') {
                values.insert(key.trim().into(), value.trim().into());
            }
        }
        values.insert("imageRoot".into(), images.display().to_string());
        values.insert("isRunning".into(), "false".into());
        result.push(values);
    }
    Ok(result)
}

fn instance_names_for_completion() -> Result<Vec<String>> {
    Ok(instances()?
        .into_iter()
        .filter_map(|mut instance| instance.remove("name"))
        .collect())
}

pub(super) fn complete_emulators(current: &OsStr) -> Vec<CompletionCandidate> {
    let values = instance_names_for_completion().unwrap_or_default();
    complete(current, values)
}

pub(super) fn default_names(names: Vec<String>) -> Result<Vec<String>> {
    let configured = instances()?
        .into_iter()
        .filter_map(|mut i| i.remove("name"))
        .collect::<Vec<_>>();
    default_names_from(&configured, names)
}

fn default_names_from(configured: &[String], names: Vec<String>) -> Result<Vec<String>> {
    if configured.is_empty() {
        bail!("no emulator instances found");
    }
    if names.is_empty() {
        return Ok(configured.to_vec());
    }
    names
        .into_iter()
        .map(|requested| {
            configured
                .iter()
                .find(|name| **name == requested)
                .or_else(|| {
                    let unescaped = requested.replace('\\', "");
                    configured.iter().find(|name| **name == unescaped)
                })
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("emulator '{requested}' was not found"))
        })
        .collect()
}

pub(super) fn deployed_root() -> Result<PathBuf> {
    Ok(crate::paths::home_dir()
        .context("unable to determine the user home directory")?
        .join(".Huawei/Emulator/deployed"))
}
pub(super) fn image_root() -> Result<PathBuf> {
    Ok(crate::paths::home_dir()
        .context("unable to determine the user home directory")?
        .join("Library/Huawei/Sdk"))
}

#[cfg(test)]
mod tests {
    use super::super::DeviceType;
    use super::super::testing::{CaptureExecutor, context};
    use super::*;

    #[test]
    fn create_arguments_include_only_requested_options() {
        let basic = EmulatorCreateArgs {
            name: "Phone A".to_owned(),
            device_type: DeviceType::Phone,
            os_version: "6.0.0.47".to_owned(),
            enable_snapshot: None,
            force: false,
        };
        assert_eq!(
            create_args(&basic, "HarmonyOS 6.0.0(20)"),
            [
                "-create",
                "Phone A",
                "-deviceType",
                "phone",
                "-osVersion",
                "HarmonyOS 6.0.0(20)"
            ]
        );

        let configured = EmulatorCreateArgs {
            enable_snapshot: Some(false),
            force: true,
            ..basic
        };
        assert_eq!(
            &create_args(&configured, "HarmonyOS 6.0.0(20)")[6..],
            ["-hotBoot", "false", "-force"]
        );
    }

    #[test]
    fn create_captures_output_and_reports_unified_status() {
        let executor = CaptureExecutor::with_results([
            Ok(
                r#"[{"SoftWareVersion":"6.0.0.47","deviceType":"phone","osVersion":"HarmonyOS 6.0.0(20)"}]"#
                    .to_owned(),
            ),
            Ok("Device create success. You can use the '-start' command to start it.".to_owned()),
            Ok(r#"[{"name":"Phone A"}]"#.to_owned()),
        ]);
        create_emulator_with_executor(
            &context(),
            Path::new("/tools/Emulator"),
            Path::new("/toolchain/sdk"),
            &EmulatorCreateArgs {
                name: "Phone A".to_owned(),
                device_type: DeviceType::Phone,
                os_version: "6.0.0.47".to_owned(),
                enable_snapshot: None,
                force: false,
            },
            &executor,
        )
        .unwrap();

        let commands = executor.commands.borrow();
        assert_eq!(commands.len(), 3);
        assert_eq!(
            commands[0].args,
            ["-imageList", "-deviceType", "phone", "-downloaded", "true"]
        );
        assert_eq!(commands[1].args[0], "-create");
        assert_eq!(commands[1].args[5], "HarmonyOS 6.0.0(20)");
        assert_eq!(commands[2].args, ["-list", "-details"]);
        assert!(commands.iter().all(|command| command.env
            == [("DEVECO_SDK_HOME".into(), "/toolchain/sdk".into())]));
    }

    #[test]
    fn create_resolves_both_identifiers_and_rejects_unknown_versions() {
        let catalog = r#"[{"softwareVersion":"6.1.0.126","deviceType":"phone","osVersion":"HarmonyOS 6.1.1(24)","downloaded":true}]"#;
        for requested in ["6.1.0.126", "HarmonyOS 6.1.1(24)"] {
            let executor = CaptureExecutor::with_results([
                Ok(catalog.to_owned()),
                Ok("Device create success.".to_owned()),
                Ok(r#"[{"name":"Phone A"}]"#.to_owned()),
            ]);
            create_emulator_with_executor(
                &context(),
                Path::new("/tools/Emulator"),
                Path::new("/toolchain/sdk"),
                &EmulatorCreateArgs {
                    name: "Phone A".to_owned(),
                    device_type: DeviceType::Phone,
                    os_version: requested.to_owned(),
                    enable_snapshot: None,
                    force: false,
                },
                &executor,
            )
            .unwrap();

            let commands = executor.commands.borrow();
            assert_eq!(commands[1].args[5], "HarmonyOS 6.1.1(24)", "{requested}");
        }

        // An unknown version fails before the create command runs at all.
        let executor = CaptureExecutor::with_results([Ok(catalog.to_owned())]);
        let error = create_emulator_with_executor(
            &context(),
            Path::new("/tools/Emulator"),
            Path::new("/toolchain/sdk"),
            &EmulatorCreateArgs {
                name: "Phone A".to_owned(),
                device_type: DeviceType::Phone,
                os_version: "6.1.0.130".to_owned(),
                enable_snapshot: None,
                force: false,
            },
            &executor,
        )
        .unwrap_err();

        let message = format!("{error:#}");
        assert!(message.contains("6.1.0.130"), "{message}");
        assert!(
            message.contains("hapx emulator image list --all --device-type phone"),
            "{message}"
        );
        assert_eq!(executor.commands.borrow().len(), 1);
    }

    #[test]
    fn create_detects_failure_markers_in_captured_output() {
        let executor = CaptureExecutor::with_results([
            Ok(
                r#"[{"SoftWareVersion":"6.0.0.47","deviceType":"phone","osVersion":"HarmonyOS 6.0.0(20)"}]"#
                    .to_owned(),
            ),
            Ok("Create device failed: no free disk space".to_owned()),
        ]);
        let error = create_emulator_with_executor(
            &context(),
            Path::new("/tools/Emulator"),
            Path::new("/toolchain/sdk"),
            &EmulatorCreateArgs {
                name: "Phone A".to_owned(),
                device_type: DeviceType::Phone,
                os_version: "6.0.0.47".to_owned(),
                enable_snapshot: None,
                force: false,
            },
            &executor,
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("failed to create emulator 'Phone A'")
        );
        assert!(error.to_string().contains("no free disk space"));
    }

    #[test]
    fn create_rejects_silent_vendor_failure_when_instance_is_absent() {
        let executor = CaptureExecutor::with_results([
            Ok(
                r#"[{"SoftWareVersion":"7.0.0.106","deviceType":"widefold","osVersion":"HarmonyOS 7.0.0(26.0.0)"}]"#
                    .to_owned(),
            ),
            Ok(String::new()),
            Ok(r#"[]"#.to_owned()),
        ]);
        let error = create_emulator_with_executor(
            &context(),
            Path::new("/tools/Emulator"),
            Path::new("/toolchain/sdk"),
            &EmulatorCreateArgs {
                name: "ddd".to_owned(),
                device_type: DeviceType::Widefold,
                os_version: "7.0.0.106".to_owned(),
                enable_snapshot: None,
                force: false,
            },
            &executor,
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "failed to create emulator 'ddd'");
    }

    #[test]
    fn remove_verifies_existence_and_reports_a_single_status_line() {
        let executor = CaptureExecutor::with_results([
            Ok(r#"[{"name":"hapx_dev"}]"#.to_owned()),
            Ok(String::new()),
            Ok(r#"[]"#.to_owned()),
        ]);

        remove_emulator_with_executor(
            &context(),
            Path::new("/tools/Emulator"),
            Path::new("/toolchain/sdk"),
            "hapx_dev",
            &executor,
        )
        .unwrap();

        let commands = executor.commands.borrow();
        assert_eq!(commands.len(), 3);
        assert_eq!(commands[0].args, ["-list", "-details"]);
        assert_eq!(commands[1].args, ["-delete", "hapx_dev", "-force"]);
        assert_eq!(commands[2].args, ["-list", "-details"]);
    }

    #[test]
    fn remove_rejects_unknown_names_without_invoking_the_remove() {
        let executor = CaptureExecutor::with_results([Ok(r#"[]"#.to_owned())]);

        let error = remove_emulator_with_executor(
            &context(),
            Path::new("/tools/Emulator"),
            Path::new("/toolchain/sdk"),
            "missing",
            &executor,
        )
        .unwrap_err();
        assert!(error.to_string().contains("missing"));
        assert!(error.to_string().contains("does not exist"));
        assert_eq!(executor.commands.borrow().len(), 1);
    }

    #[test]
    fn remove_reports_failure_when_the_instance_survives() {
        let executor = CaptureExecutor::with_results([
            Ok(r#"[{"name":"hapx_dev"}]"#.to_owned()),
            Ok(String::new()),
            Ok(r#"[{"name":"hapx_dev"}]"#.to_owned()),
        ]);

        let error = remove_emulator_with_executor(
            &context(),
            Path::new("/tools/Emulator"),
            Path::new("/toolchain/sdk"),
            "hapx_dev",
            &executor,
        )
        .unwrap_err();
        assert!(error.to_string().contains("failed to remove"));
    }

    #[test]
    fn instance_files_are_parsed_without_reading_the_real_emulator_home() {
        let directory = tempfile::tempdir().unwrap();
        let deployed = directory.path().join("deployed");
        let images = directory.path().join("images");
        let phone = deployed.join("phone/config.ini");
        fs::create_dir_all(phone.parent().unwrap()).unwrap();
        fs::write(
            &phone,
            "name = Phone A\nos.osVersion=HarmonyOS 6.0\ninvalid line\n",
        )
        .unwrap();
        fs::create_dir_all(deployed.join("without-config")).unwrap();

        let instances = instances_from(&deployed, &images).unwrap();

        assert_eq!(instances.len(), 1);
        assert_eq!(
            instances[0].get("name").map(String::as_str),
            Some("Phone A")
        );
        assert_eq!(
            instances[0].get("imageRoot").map(String::as_str),
            Some(images.to_string_lossy().as_ref())
        );
        assert_eq!(
            instances[0].get("isRunning").map(String::as_str),
            Some("false")
        );
        assert!(
            instances_from(&directory.path().join("missing"), &images)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn create_rejects_names_the_emulator_tool_already_lists() {
        let executor = CaptureExecutor::with_results([
            Ok(r#"[{"name":"hapx_dev"},{"name":"Phone A"}]"#.to_owned()),
            Ok(r#"[{"name":"hapx_dev"},{"name":"Phone A"}]"#.to_owned()),
        ]);

        let error = ensure_name_available_with_executor(
            &context(),
            Path::new("/tools/Emulator"),
            Path::new("/toolchain/sdk"),
            "hapx_dev",
            &executor,
        )
        .unwrap_err();
        assert!(error.to_string().contains("hapx_dev"));
        assert!(error.to_string().contains("already exists"));

        // Names absent from the tool's list stay available.
        ensure_name_available_with_executor(
            &context(),
            Path::new("/tools/Emulator"),
            Path::new("/toolchain/sdk"),
            "free-name",
            &executor,
        )
        .unwrap();

        // The check is backed by the tool's own instance list query.
        let commands = executor.commands.borrow();
        assert_eq!(commands[0].args, ["-list", "-details"]);
        assert_eq!(
            commands[0].env,
            [("DEVECO_SDK_HOME".into(), "/toolchain/sdk".into())]
        );
    }

    #[test]
    fn default_names_support_all_exact_escaped_and_missing_requests() {
        let configured = ["Phone A".to_owned(), "Tablet".to_owned()];

        assert_eq!(
            default_names_from(&configured, Vec::new()).unwrap(),
            configured
        );
        assert_eq!(
            default_names_from(&configured, vec!["Phone\\ A".to_owned()]).unwrap(),
            ["Phone A"]
        );
        assert!(
            default_names_from(&configured, vec!["Missing".to_owned()])
                .unwrap_err()
                .to_string()
                .contains("was not found")
        );
        assert!(
            default_names_from(&[], Vec::new())
                .unwrap_err()
                .to_string()
                .contains("no emulator instances")
        );
    }

    #[test]
    fn emulator_summaries_sort_instances_and_join_running_serials() {
        let instances = [
            BTreeMap::from([
                ("name".to_owned(), "Tablet".to_owned()),
                (
                    "os.softwareVersion".to_owned(),
                    "HarmonyOS 6.0.2.22".to_owned(),
                ),
                ("os.osVersion".to_owned(), "HarmonyOS 6.0.2(22)".to_owned()),
            ]),
            BTreeMap::from([("name".to_owned(), "Phone".to_owned())]),
        ];
        let running = BTreeMap::from([("Tablet".to_owned(), "127.0.0.1:5555".to_owned())]);

        let summaries = emulator_summaries(instances.into(), &running);

        assert_eq!(summaries[0].name, "Phone");
        assert!(!summaries[0].is_running);
        assert_eq!(summaries[1].name, "Tablet");
        assert!(summaries[1].is_running);
        assert_eq!(summaries[1].serial, "127.0.0.1:5555");
        assert!(!summaries[1].version.contains("HarmonyOS"));
        assert!(!summaries[1].os_version.contains("HarmonyOS"));
    }

    #[test]
    fn emulator_list_formats_empty_json_and_running_text_rows() {
        let structured = output::JsonOutput::new(EMULATOR_FIELDS, true, None, "emulator list")
            .unwrap()
            .expect("--json requests structured output");
        let empty = serde_json::to_value::<Vec<EmulatorSummary>>(vec![]).unwrap();
        assert_eq!(structured.format(&empty).unwrap(), "[]\n");

        let instances = [EmulatorSummary {
            name: "Phone".to_owned(),
            version: "6.0.2.22".to_owned(),
            is_running: true,
            serial: "127.0.0.1:5555".to_owned(),
            os_version: "6.0.2(22)".to_owned(),
        }];

        let json = structured
            .format(&serde_json::to_value(&instances).unwrap())
            .unwrap();
        assert!(json.contains("\"isRunning\": true"));
        assert!(json.contains("127.0.0.1:5555"));

        assert_eq!(
            format_emulators(&[]).unwrap(),
            "No emulator instances found.\n"
        );
        let table = format_emulators(&instances).unwrap();
        assert!(table.contains("NAME"));
        assert!(table.contains("STATUS"));
        assert_eq!(table.lines().count(), 2);
        assert_eq!(
            table
                .lines()
                .nth(1)
                .unwrap()
                .split_whitespace()
                .collect::<Vec<_>>(),
            [
                "Phone",
                "6.0.2.22",
                "running",
                "127.0.0.1:5555",
                "6.0.2(22)"
            ]
        );
        assert!(table.ends_with('\n'));
    }
}
